//! Pure Rust domain model, configuration, and morphing state machine for **Kanso Notch**
//! (NotchPixel + MacBook Dynamic Island bar).
//!
//! Zero Win32/GPU FFI so all state transitions, sizing, and fullscreen auto-hide rules are
//! deterministically unit-testable.

/// Visual silhouette of the top-center notch overlay.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NotchStyle {
    /// Flush against the top screen bezel (`y = 0`) with deep rounded bottom corners.
    #[default]
    MacBookNotch,
    /// Detached floating pill below the top bezel (Dynamic Island / NotchPixel floating style).
    FloatingIsland,
}

impl NotchStyle {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::MacBookNotch => "MacBook Notch",
            Self::FloatingIsland => "Floating Island",
        }
    }
}

/// Surface material used for the notch body.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NotchSurface {
    /// Deep MacBook-style obsidian black pill with subtle crisp rim.
    #[default]
    Obsidian,
    /// Full HLSL Liquid Glass surface synced with the active Kanso theme & glass preset.
    LiquidGlass,
}

impl NotchSurface {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Obsidian => "Obsidian",
            Self::LiquidGlass => "Liquid Glass",
        }
    }
}

/// Active morphing state of the Dynamic Notch.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NotchMode {
    /// Completely collapsed/hidden (disabled, top-edge taskbar active, or fullscreen app active).
    Hidden,
    /// Razor-thin, faded, 100% click-through indicator flush with the top screen edge.
    /// Never interferes with browser tabs or window titlebars.
    #[default]
    MinimalIndicator,
    /// Subtle compact top pill showing time & live status indicator (when `auto_hide` is off).
    CompactIdle,
    /// Medium compact pill showing active media track / equalizer while playing (when `auto_hide` is off).
    MediaCompact,
    /// Full interactive NotchPixel hub with media controls & system telemetry.
    Expanded,
}

/// Target logical dimensions `(width, height, corner_radius)` for a notch mode.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NotchDimensions {
    pub width_pt: f32,
    pub height_pt: f32,
    pub radius_pt: f32,
}

/// Snapshot of the currently active Windows media session (WinRT GSMTC).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MediaTrackInfo {
    pub title: String,
    pub artist: String,
    pub app_name: String,
    pub is_playing: bool,
    pub has_session: bool,
}

impl MediaTrackInfo {
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.has_session && !self.title.trim().is_empty()
    }
}

/// User-facing configuration for **Kanso Notch** (editable live in Kanso Studio).
#[derive(Clone, Debug, PartialEq)]
pub struct NotchConfig {
    pub enabled: bool,
    /// When `true` (default), rests as a razor-thin faded, click-through top-edge indicator and
    /// pops open only when hovering the top-center screen bezel or pressing `Win + A`.
    pub auto_hide: bool,
    pub style: NotchStyle,
    pub surface: NotchSurface,
    pub show_media: bool,
    pub show_system_strip: bool,
    pub expand_on_hover: bool,
    pub enable_win_a_shortcut: bool,
    pub auto_hide_fullscreen: bool,
    pub width_scale: f32,
}

impl Default for NotchConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            auto_hide: true,
            style: NotchStyle::MacBookNotch,
            surface: NotchSurface::Obsidian,
            show_media: true,
            show_system_strip: true,
            expand_on_hover: true,
            enable_win_a_shortcut: true,
            auto_hide_fullscreen: true,
            width_scale: 1.0,
        }
    }
}

impl NotchConfig {
    /// Vertical offset in logical pixels from the top monitor edge.
    #[must_use]
    pub const fn top_offset_pt(&self) -> f32 {
        match self.style {
            NotchStyle::MacBookNotch => 0.0,
            NotchStyle::FloatingIsland => 8.0,
        }
    }

    /// Fixed maximum overlay canvas size `(width_pt, height_pt)` so spring morphing never
    /// requires recreating the Win32 HWND or D3D11 swapchain.
    #[must_use]
    pub fn canvas_size_pt(&self) -> (f32, f32) {
        let scale = self.width_scale.clamp(0.85, 1.25);
        ((472.0 * scale + 44.0).ceil(), 204.0)
    }

    /// Target pill dimensions for a given [`NotchMode`].
    #[must_use]
    pub fn dimensions_for(&self, mode: NotchMode) -> NotchDimensions {
        let scale = self.width_scale.clamp(0.85, 1.25);
        match mode {
            NotchMode::Hidden => NotchDimensions {
                width_pt: 88.0 * scale,
                height_pt: 0.0,
                radius_pt: 0.0,
            },
            NotchMode::MinimalIndicator => NotchDimensions {
                width_pt: 98.0 * scale,
                height_pt: 4.5,
                radius_pt: 2.25,
            },
            NotchMode::CompactIdle => NotchDimensions {
                width_pt: 192.0 * scale,
                height_pt: 32.0,
                radius_pt: 16.0,
            },
            NotchMode::MediaCompact => NotchDimensions {
                width_pt: 288.0 * scale,
                height_pt: 36.0,
                radius_pt: 18.0,
            },
            NotchMode::Expanded => NotchDimensions {
                width_pt: 456.0 * scale,
                height_pt: if self.show_system_strip { 164.0 } else { 126.0 },
                radius_pt: 24.0,
            },
        }
    }
}

/// Returns `true` when the physical cursor `(cx, cy)` is resting on the top-center screen bezel
/// (`y <= monitor_top + 3 px`, horizontally within `±92 pt` of center) — high enough that
/// normal Chrome tab switching and window controls never accidentally trigger the notch.
#[must_use]
pub fn cursor_in_notch_trigger_zone(
    cursor_px: Option<(i32, i32)>,
    monitor_left_px: i32,
    monitor_top_px: i32,
    monitor_width_px: i32,
    scale: f32,
    width_scale: f32,
) -> bool {
    let Some((cx, cy)) = cursor_px else {
        return false;
    };
    let s = scale.max(1.0);
    let half_w_px = (92.0 * width_scale.clamp(0.85, 1.25) * s).round() as i32;
    let center_x = monitor_left_px + monitor_width_px / 2;
    let in_top_bezel = cy >= monitor_top_px && cy <= monitor_top_px + 3;
    let in_center_band = cx >= center_x - half_w_px && cx <= center_x + half_w_px;
    in_top_bezel && in_center_band
}

/// Returns `true` when the physical cursor `(cx, cy)` is inside the expanded notch card
/// (plus a small 12 pt grace margin so moving to buttons never prematurely collapses it).
#[must_use]
pub fn cursor_in_expanded_notch(
    cursor_px: Option<(i32, i32)>,
    monitor_left_px: i32,
    monitor_top_px: i32,
    monitor_width_px: i32,
    scale: f32,
    cfg: &NotchConfig,
) -> bool {
    let Some((cx, cy)) = cursor_px else {
        return false;
    };
    let s = scale.max(1.0);
    let exp = cfg.dimensions_for(NotchMode::Expanded);
    let pad_px = (12.0 * s).round() as i32;
    let half_w_px = ((exp.width_pt * 0.5) * s).round() as i32 + pad_px;
    let bottom_px =
        monitor_top_px + ((cfg.top_offset_pt() + exp.height_pt) * s).round() as i32 + pad_px;
    let center_x = monitor_left_px + monitor_width_px / 2;
    cx >= center_x - half_w_px
        && cx <= center_x + half_w_px
        && cy >= monitor_top_px
        && cy <= bottom_px
}

/// Deterministic hover-debounce and state-transition controller for the Dynamic Notch.
#[derive(Clone, Debug)]
pub struct NotchController {
    mode: NotchMode,
    pinned_expanded: bool,
    hover_since_ms: Option<u64>,
    leave_since_ms: Option<u64>,
}

impl Default for NotchController {
    fn default() -> Self {
        Self::new()
    }
}

impl NotchController {
    const HOVER_EXPAND_DELAY_MS: u64 = 115;
    const LEAVE_COLLAPSE_DELAY_MS: u64 = 260;

    #[must_use]
    pub const fn new() -> Self {
        Self {
            mode: NotchMode::MinimalIndicator,
            pinned_expanded: false,
            hover_since_ms: None,
            leave_since_ms: None,
        }
    }

    #[must_use]
    pub const fn mode(&self) -> NotchMode {
        self.mode
    }

    #[must_use]
    pub const fn is_pinned_expanded(&self) -> bool {
        self.pinned_expanded
    }

    /// Toggles click-pinned expansion (or `Win + A` summon/dismiss).
    pub fn toggle_pinned(&mut self) {
        self.pinned_expanded = !self.pinned_expanded;
        self.hover_since_ms = None;
        self.leave_since_ms = None;
    }

    /// Collapses any pinned expansion (e.g., when disabling notch or switching taskbar to Top).
    pub fn collapse(&mut self) {
        self.pinned_expanded = false;
        self.hover_since_ms = None;
        self.leave_since_ms = None;
    }

    /// Advances the notch state machine and returns `true` if the active [`NotchMode`] changed.
    ///
    /// When `top_edge_occupied` is `true` (replacement taskbar anchored to `BarPosition::Top`),
    /// the notch yields cleanly into [`NotchMode::Hidden`] so the two `WS_EX_TOPMOST` overlays
    /// never overlap at `y = 0`.
    pub fn step(
        &mut self,
        cfg: &NotchConfig,
        hovered: bool,
        media_active: bool,
        fullscreen_active: bool,
        top_edge_occupied: bool,
        now_ms: u64,
    ) -> bool {
        let prev = self.mode;

        if !cfg.enabled || top_edge_occupied {
            self.mode = NotchMode::Hidden;
            self.pinned_expanded = false;
            self.hover_since_ms = None;
            self.leave_since_ms = None;
            return self.mode != prev;
        }

        if self.pinned_expanded {
            self.mode = NotchMode::Expanded;
            self.hover_since_ms = None;
            self.leave_since_ms = None;
            return self.mode != prev;
        }

        if cfg.auto_hide_fullscreen && fullscreen_active {
            self.mode = NotchMode::Hidden;
            self.hover_since_ms = None;
            self.leave_since_ms = None;
            return self.mode != prev;
        }

        let resting_mode = if cfg.auto_hide {
            NotchMode::MinimalIndicator
        } else if cfg.show_media && media_active {
            NotchMode::MediaCompact
        } else {
            NotchMode::CompactIdle
        };

        if cfg.expand_on_hover {
            if hovered {
                self.leave_since_ms = None;
                let since = *self.hover_since_ms.get_or_insert(now_ms);
                if self.mode == NotchMode::Expanded
                    || now_ms.saturating_sub(since) >= Self::HOVER_EXPAND_DELAY_MS
                {
                    self.mode = NotchMode::Expanded;
                } else {
                    self.mode = resting_mode;
                }
            } else {
                self.hover_since_ms = None;
                if self.mode == NotchMode::Expanded {
                    let since = *self.leave_since_ms.get_or_insert(now_ms);
                    if now_ms.saturating_sub(since) >= Self::LEAVE_COLLAPSE_DELAY_MS {
                        self.mode = resting_mode;
                        self.leave_since_ms = None;
                    }
                } else {
                    self.mode = resting_mode;
                    self.leave_since_ms = None;
                }
            }
        } else {
            self.hover_since_ms = None;
            self.leave_since_ms = None;
            self.mode = resting_mode;
        }

        self.mode != prev
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notch_expands_on_hover_with_debounce_and_hysteresis() {
        let cfg = NotchConfig::default();
        let mut ctrl = NotchController::new();

        // Auto-hide default rests as MinimalIndicator
        assert!(!ctrl.step(&cfg, false, false, false, false, 0));
        assert_eq!(ctrl.mode(), NotchMode::MinimalIndicator);

        // Hover starts: stays minimal during brief dwell so stray sweeps don't trigger
        assert!(!ctrl.step(&cfg, true, false, false, false, 100));
        assert_eq!(ctrl.mode(), NotchMode::MinimalIndicator);

        // After 115 ms dwell at top edge: expands
        assert!(ctrl.step(&cfg, true, false, false, false, 230));
        assert_eq!(ctrl.mode(), NotchMode::Expanded);

        // Pointer leaves: stays expanded during grace period
        assert!(!ctrl.step(&cfg, false, false, false, false, 350));
        assert_eq!(ctrl.mode(), NotchMode::Expanded);

        // After 260 ms leave grace: collapses back to MinimalIndicator
        assert!(ctrl.step(&cfg, false, true, false, false, 650));
        assert_eq!(ctrl.mode(), NotchMode::MinimalIndicator);
    }

    #[test]
    fn trigger_zone_ignores_chrome_tab_strip_and_side_edges() {
        assert!(cursor_in_notch_trigger_zone(Some((960, 1)), 0, 0, 1920, 1.0, 1.0));
        assert!(!cursor_in_notch_trigger_zone(Some((960, 14)), 0, 0, 1920, 1.0, 1.0));
        assert!(!cursor_in_notch_trigger_zone(Some((250, 0)), 0, 0, 1920, 1.0, 1.0));
        assert!(!cursor_in_notch_trigger_zone(Some((1900, 0)), 0, 0, 1920, 1.0, 1.0));
    }

    #[test]
    fn notch_hides_during_fullscreen_and_yields_to_top_taskbar() {
        let cfg = NotchConfig {
            auto_hide: false,
            ..NotchConfig::default()
        };
        let mut ctrl = NotchController::new();
        assert!(ctrl.step(&cfg, false, true, false, false, 10));
        assert_eq!(ctrl.mode(), NotchMode::MediaCompact);

        // Fullscreen game/video hides notch when not explicitly pinned
        assert!(ctrl.step(&cfg, false, true, true, false, 50));
        assert_eq!(ctrl.mode(), NotchMode::Hidden);

        // Explicit Win+A toggle overrides fullscreen hide so the user can summon the notch
        ctrl.toggle_pinned();
        assert!(ctrl.step(&cfg, false, true, true, false, 75));
        assert_eq!(ctrl.mode(), NotchMode::Expanded);

        // Top-edge taskbar yields cleanly even if pinned
        assert!(ctrl.step(&cfg, false, true, false, true, 90));
        assert_eq!(ctrl.mode(), NotchMode::Hidden);
        assert!(!ctrl.is_pinned_expanded());

        // Returning taskbar to bottom restores MediaCompact
        assert!(ctrl.step(&cfg, false, true, false, false, 120));
        assert_eq!(ctrl.mode(), NotchMode::MediaCompact);
    }

    #[test]
    fn canvas_always_accommodates_expanded_dimensions_with_margin() {
        for style in [NotchStyle::MacBookNotch, NotchStyle::FloatingIsland] {
            for width_scale in [0.85, 1.0, 1.25] {
                let cfg = NotchConfig {
                    style,
                    width_scale,
                    ..NotchConfig::default()
                };
                let (cw, ch) = cfg.canvas_size_pt();
                let exp = cfg.dimensions_for(NotchMode::Expanded);
                assert!(cw > exp.width_pt + 20.0);
                assert!(ch > exp.height_pt + cfg.top_offset_pt() + 16.0);
            }
        }
    }
}
