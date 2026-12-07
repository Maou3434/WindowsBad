//! Windows 10/11 Now Playing media session adapter via WinRT
//! `GlobalSystemMediaTransportControlsSessionManager` (GSMTC), with `SendInput` fallback.
//!
//! Designed to live on its own dedicated background worker thread so cross-process COM IPC
//! (`TryGetMediaPropertiesAsync().join()`) can never stall taskbar window enumeration or UI rendering.

use crate::actions;

/// Transport command dispatched to the active Windows media session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaCommand {
    TogglePlayPause,
    Next,
    Prev,
}

/// Snapshot of the currently active system media session.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MediaSnapshot {
    pub title: String,
    pub artist: String,
    pub app_name: String,
    pub is_playing: bool,
    pub has_session: bool,
}

/// Formats common Windows AppUserModelIDs (Spotify, Chrome, Edge, Apple Music, VLC, Media Player)
/// into concise user-facing labels.
#[must_use]
pub fn friendly_media_app_name(aumid: &str) -> String {
    let lower = aumid.to_ascii_lowercase();
    if lower.contains("spotify") {
        return "Spotify".to_owned();
    }
    if lower.contains("chrome") {
        return "Chrome".to_owned();
    }
    if lower.contains("msedge") || lower.contains("edge") {
        return "Edge".to_owned();
    }
    if lower.contains("firefox") || lower.contains("zen") {
        return "Browser".to_owned();
    }
    if lower.contains("apple") || lower.contains("itunes") {
        return "Apple Music".to_owned();
    }
    if lower.contains("vlc") {
        return "VLC".to_owned();
    }
    if lower.contains("zune") || lower.contains("mediaplayer") {
        return "Media Player".to_owned();
    }
    let stem = aumid
        .rsplit(['\\', '/', '!', '.'])
        .find(|part| {
            !part.is_empty()
                && !part.eq_ignore_ascii_case("exe")
                && !part.eq_ignore_ascii_case("app")
        })
        .unwrap_or("Media");
    stem.chars().take(16).collect()
}

/// Stateful GSMTC session poller and command executor (run exclusively on its own worker thread).
pub struct MediaSessionPoller {
    #[cfg(target_os = "windows")]
    manager: Option<windows::Media::Control::GlobalSystemMediaTransportControlsSessionManager>,
}

impl Default for MediaSessionPoller {
    fn default() -> Self {
        Self::new()
    }
}

impl MediaSessionPoller {
    #[must_use]
    pub fn new() -> Self {
        Self {
            #[cfg(target_os = "windows")]
            manager: None,
        }
    }

    #[cfg(target_os = "windows")]
    fn ensure_manager(
        &mut self,
    ) -> Option<&windows::Media::Control::GlobalSystemMediaTransportControlsSessionManager> {
        use windows::Media::Control::GlobalSystemMediaTransportControlsSessionManager;
        if self.manager.is_none() {
            self.manager = GlobalSystemMediaTransportControlsSessionManager::RequestAsync()
                .ok()
                .and_then(|op| op.join().ok());
        }
        self.manager.as_ref()
    }

    /// Queries the current active media session metadata and playback state.
    #[must_use]
    pub fn poll(&mut self) -> MediaSnapshot {
        #[cfg(target_os = "windows")]
        {
            use windows::Media::Control::GlobalSystemMediaTransportControlsSessionPlaybackStatus;
            let Some(mgr) = self.ensure_manager() else {
                return MediaSnapshot::default();
            };
            let Ok(session) = mgr.GetCurrentSession() else {
                return MediaSnapshot::default();
            };

            let is_playing = session
                .GetPlaybackInfo()
                .ok()
                .and_then(|info| info.PlaybackStatus().ok())
                .is_some_and(|st| {
                    st == GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing
                });

            let app_name = session
                .SourceAppUserModelId()
                .ok()
                .map(|s| friendly_media_app_name(&s.to_string()))
                .unwrap_or_else(|| "Media".to_owned());

            let (title, artist) = session
                .TryGetMediaPropertiesAsync()
                .ok()
                .and_then(|op| op.join().ok())
                .map(|props| {
                    let t = props.Title().map(|s| s.to_string()).unwrap_or_default();
                    let a = props.Artist().map(|s| s.to_string()).unwrap_or_default();
                    (t.trim().to_owned(), a.trim().to_owned())
                })
                .unwrap_or_default();

            MediaSnapshot {
                title,
                artist,
                app_name,
                is_playing,
                has_session: true,
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            MediaSnapshot::default()
        }
    }

    /// Executes a transport command against the active GSMTC session, falling back to media keys.
    pub fn execute_command(&mut self, cmd: MediaCommand) {
        #[cfg(target_os = "windows")]
        let handled = self
            .ensure_manager()
            .and_then(|mgr| mgr.GetCurrentSession().ok())
            .and_then(|session| match cmd {
                MediaCommand::TogglePlayPause => {
                    session.TryTogglePlayPauseAsync().ok()?.join().ok()
                }
                MediaCommand::Next => session.TrySkipNextAsync().ok()?.join().ok(),
                MediaCommand::Prev => session.TrySkipPreviousAsync().ok()?.join().ok(),
            })
            .unwrap_or(false);
        #[cfg(not(target_os = "windows"))]
        let handled = false;

        if !handled {
            match cmd {
                MediaCommand::TogglePlayPause => actions::media_play_pause(),
                MediaCommand::Next => actions::media_next(),
                MediaCommand::Prev => actions::media_prev(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_common_aumids_cleanly() {
        assert_eq!(
            friendly_media_app_name("SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify"),
            "Spotify"
        );
        assert_eq!(friendly_media_app_name("chrome.exe"), "Chrome");
        assert_eq!(
            friendly_media_app_name("Microsoft.ZuneMusic_8wekyb3d8bbwe!Microsoft.ZuneMusic"),
            "Media Player"
        );
    }
}
