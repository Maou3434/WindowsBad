//! Pure-Rust pointer, click, drag-reorder, and Studio interaction state machines.
//!
//! Kept free of Win32/GPU FFI so every button, taskbar icon, slider, drag threshold,
//! and cancellation path can be verified exhaustively in headless `cargo test` runs.

use kanso_notch::NotchConfig;
use kanso_taskbar::{
    EntryAction, ReplacementTaskbarConfig, TaskbarEntry, reorder_entry, resolve_entry_activation,
};
use kanso_ui::Rect;
use kanso_ui::layout::LayoutResult;

use crate::studio_view::{StudioAction, StudioTab, apply_studio_interaction};

/// Active horizontal icon-reorder drag state on the taskbar.
#[derive(Clone, Debug, PartialEq)]
pub struct DragState {
    pub entry_id: String,
    pub start_x: f32,
    pub original_idx: usize,
    pub current_idx: usize,
    pub moved: bool,
}

/// Side-effect commands emitted by [`TaskbarInteractionState`] for `main.rs` to execute.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TaskbarCommand {
    HoldOpenInc,
    HoldOpenDec,
    MarkDirty,
    SyncSharedEntries,
    SaveCustomOrder,
    ActivateEntry(EntryAction),
    OpenStartMenu,
    OpenSearch,
    OpenTaskView,
    OpenQuickSettings,
    OpenNotifications,
    OpenOrFocusStudio,
    ShowDesktop,
}

/// Pure-Rust pointer interaction state for the replacement taskbar overlay.
#[derive(Clone, Debug, Default)]
pub struct TaskbarInteractionState {
    pub hovered_id: Option<String>,
    pub pressed_button: Option<String>,
    pub dragging: Option<DragState>,
}

impl TaskbarInteractionState {
    #[must_use]
    pub fn is_dragging(&self) -> bool {
        self.dragging.is_some()
    }

    #[must_use]
    pub fn active_drag_entry_id(&self) -> Option<&str> {
        self.dragging
            .as_ref()
            .filter(|d| d.moved)
            .map(|d| d.entry_id.as_str())
    }

    pub fn handle_mouse_move(
        &mut self,
        x_pt: f32,
        y_pt: f32,
        cfg: &ReplacementTaskbarConfig,
        layout: &LayoutResult,
        entries: &mut Vec<TaskbarEntry>,
        custom_order: &mut Vec<String>,
    ) -> Vec<TaskbarCommand> {
        let mut cmds = Vec::new();
        if let Some(ref mut drag) = self.dragging {
            let dx = x_pt - drag.start_x;
            if dx.abs() >= 6.0 {
                drag.moved = true;
            }
            if drag.moved {
                let tile_stride =
                    (cfg.bar_height.clamp(42.0, 64.0) - 10.0).clamp(36.0, 46.0) + 6.0;
                let max_idx = entries.len().min(15).saturating_sub(1);
                let delta_slots = (dx / tile_stride).round() as isize;
                let target =
                    (drag.original_idx as isize + delta_slots).clamp(0, max_idx as isize) as usize;
                if target != drag.current_idx
                    && reorder_entry(entries, custom_order, drag.current_idx, target)
                {
                    drag.current_idx = target;
                    cmds.push(TaskbarCommand::SyncSharedEntries);
                    cmds.push(TaskbarCommand::MarkDirty);
                }
            }
        } else {
            let next_hover = layout.hit_test(x_pt, y_pt).map(|h| h.id.clone());
            if next_hover != self.hovered_id {
                self.hovered_id = next_hover;
                cmds.push(TaskbarCommand::MarkDirty);
            }
        }
        cmds
    }

    pub fn handle_mouse_leave(&mut self) -> Vec<TaskbarCommand> {
        if self.hovered_id.take().is_some() {
            vec![TaskbarCommand::MarkDirty]
        } else {
            Vec::new()
        }
    }

    pub fn handle_left_down(
        &mut self,
        x_pt: f32,
        y_pt: f32,
        layout: &LayoutResult,
        entries: &[TaskbarEntry],
    ) -> Vec<TaskbarCommand> {
        let Some(hit) = layout.hit_test(x_pt, y_pt) else {
            self.pressed_button = None;
            return Vec::new();
        };

        if let Some(entry_id) = hit.id.strip_prefix("entry:") {
            if let Some(orig_idx) = entries.iter().position(|e| e.id == entry_id) {
                self.pressed_button = None;
                self.dragging = Some(DragState {
                    entry_id: entry_id.to_owned(),
                    start_x: x_pt,
                    original_idx: orig_idx,
                    current_idx: orig_idx,
                    moved: false,
                });
                return vec![TaskbarCommand::HoldOpenInc, TaskbarCommand::MarkDirty];
            }
            self.pressed_button = None;
            return Vec::new();
        }

        if hit.id.starts_with("btn-") {
            self.pressed_button = Some(hit.id.clone());
        } else {
            self.pressed_button = None;
        }
        Vec::new()
    }

    pub fn handle_left_up(
        &mut self,
        x_pt: f32,
        y_pt: f32,
        layout: &LayoutResult,
        entries: &[TaskbarEntry],
    ) -> Vec<TaskbarCommand> {
        let mut cmds = Vec::new();
        if let Some(drag) = self.dragging.take() {
            self.pressed_button = None;
            cmds.push(TaskbarCommand::HoldOpenDec);
            if drag.moved {
                cmds.push(TaskbarCommand::SaveCustomOrder);
            } else if layout
                .hit_test(x_pt, y_pt)
                .is_some_and(|h| h.id.strip_prefix("entry:") == Some(drag.entry_id.as_str()))
                && let Some(entry) = entries.iter().find(|e| e.id == drag.entry_id)
            {
                cmds.push(TaskbarCommand::ActivateEntry(resolve_entry_activation(
                    entry, false,
                )));
            }
            cmds.push(TaskbarCommand::MarkDirty);
        } else if let Some(pressed) = self.pressed_button.take()
            && let Some(hit) = layout.hit_test(x_pt, y_pt)
            && hit.id == pressed
        {
            match hit.id.as_str() {
                "btn-win-start" => cmds.push(TaskbarCommand::OpenStartMenu),
                "btn-win-search" => cmds.push(TaskbarCommand::OpenSearch),
                "btn-win-taskview" => cmds.push(TaskbarCommand::OpenTaskView),
                "btn-quick-settings" => cmds.push(TaskbarCommand::OpenQuickSettings),
                "btn-clock-notify" => cmds.push(TaskbarCommand::OpenNotifications),
                "btn-open-settings" => cmds.push(TaskbarCommand::OpenOrFocusStudio),
                "btn-show-desktop" => cmds.push(TaskbarCommand::ShowDesktop),
                _ => {}
            }
        }
        cmds
    }

    pub fn handle_capture_lost(&mut self) -> Vec<TaskbarCommand> {
        self.pressed_button = None;
        if let Some(drag) = self.dragging.take() {
            let mut cmds = vec![TaskbarCommand::HoldOpenDec];
            if drag.moved {
                cmds.push(TaskbarCommand::SaveCustomOrder);
            }
            cmds.push(TaskbarCommand::MarkDirty);
            cmds
        } else {
            Vec::new()
        }
    }
}

/// Side-effect commands emitted by [`NotchInteractionState`] for `main.rs` to execute.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotchCommand {
    MediaTogglePlayPause,
    MediaNext,
    MediaPrev,
    ToggleMute,
    OpenStudioNotchTab,
    TogglePinned,
}

/// Pure-Rust pointer interaction state for the top-center **Kanso Notch** overlay.
///
/// Tracks `pressed_id` across `LeftDown` -> `LeftUp` and resets on `CaptureLost` so pressing on
/// one control and releasing on another never fires the wrong action.
#[derive(Clone, Debug, Default)]
pub struct NotchInteractionState {
    pub hovered_surface: bool,
    pub hovered_id: Option<String>,
    pub pressed_id: Option<String>,
}

impl NotchInteractionState {
    pub fn handle_mouse_move(&mut self, x_pt: f32, y_pt: f32, layout: &LayoutResult) -> bool {
        self.hovered_surface = true;
        let next_hover = layout.hit_test(x_pt, y_pt).map(|h| h.id.clone());
        if next_hover != self.hovered_id {
            self.hovered_id = next_hover;
            true
        } else {
            false
        }
    }

    pub fn handle_mouse_leave(&mut self) -> bool {
        self.hovered_surface = false;
        self.hovered_id.take().is_some()
    }

    pub fn handle_left_down(&mut self, x_pt: f32, y_pt: f32, layout: &LayoutResult) {
        self.pressed_id = layout.hit_test(x_pt, y_pt).map(|h| h.id.clone());
    }

    pub fn handle_left_up(
        &mut self,
        x_pt: f32,
        y_pt: f32,
        layout: &LayoutResult,
    ) -> Option<NotchCommand> {
        let pressed = self.pressed_id.take()?;
        let hit = layout.hit_test(x_pt, y_pt)?;
        if hit.id != pressed {
            return None;
        }
        match hit.id.as_str() {
            "notch-play-pause" => Some(NotchCommand::MediaTogglePlayPause),
            "notch-next" => Some(NotchCommand::MediaNext),
            "notch-prev" => Some(NotchCommand::MediaPrev),
            "notch-mute" => Some(NotchCommand::ToggleMute),
            "notch-studio" => Some(NotchCommand::OpenStudioNotchTab),
            "notch-surface" => Some(NotchCommand::TogglePinned),
            _ => None,
        }
    }

    pub fn handle_capture_lost(&mut self) -> bool {
        self.pressed_id.take().is_some()
    }
}

/// Pure-Rust pointer interaction state for the on-demand **Kanso Studio** window.
#[derive(Clone, Debug)]
pub struct StudioInteractionState {
    pub active_tab: StudioTab,
    pub hovered_id: Option<String>,
    pub pressed_id: Option<String>,
    pub dragging_slider: Option<(String, Rect)>,
    pub status_line: String,
}

impl Default for StudioInteractionState {
    fn default() -> Self {
        Self {
            active_tab: StudioTab::Appearance,
            hovered_id: None,
            pressed_id: None,
            dragging_slider: None,
            status_line: "Ready · Zero Registry / In-Memory".to_owned(),
        }
    }
}

impl StudioInteractionState {
    pub fn handle_mouse_move(
        &mut self,
        x_pt: f32,
        y_pt: f32,
        cfg: &mut ReplacementTaskbarConfig,
        notch: &mut NotchConfig,
        layout: &LayoutResult,
    ) -> (Option<StudioAction>, bool) {
        if let Some((ref slider_id, rect)) = self.dragging_slider.clone() {
            let frac = ((x_pt - rect.x) / rect.w.max(1.0)).clamp(0.0, 1.0);
            let act =
                apply_studio_interaction(slider_id, Some(frac), cfg, notch, &mut self.active_tab);
            (Some(act), true)
        } else {
            let next_hover = layout.hit_test(x_pt, y_pt).map(|h| h.id.clone());
            if next_hover != self.hovered_id {
                self.hovered_id = next_hover;
                (None, true)
            } else {
                (None, false)
            }
        }
    }

    pub fn handle_mouse_leave(&mut self) -> bool {
        self.hovered_id.take().is_some()
    }

    pub fn handle_left_down(
        &mut self,
        x_pt: f32,
        y_pt: f32,
        cfg: &mut ReplacementTaskbarConfig,
        notch: &mut NotchConfig,
        layout: &LayoutResult,
    ) -> (Option<StudioAction>, bool) {
        let hit = layout.hit_test(x_pt, y_pt).cloned();
        if let Some(hit) = hit {
            if hit.id.starts_with("slider-") {
                self.pressed_id = None;
                let frac = ((x_pt - hit.rect.x) / hit.rect.w.max(1.0)).clamp(0.0, 1.0);
                self.dragging_slider = Some((hit.id.clone(), hit.rect));
                let act =
                    apply_studio_interaction(&hit.id, Some(frac), cfg, notch, &mut self.active_tab);
                (Some(act), true)
            } else {
                self.pressed_id = Some(hit.id);
                (None, false)
            }
        } else {
            self.pressed_id = None;
            (None, false)
        }
    }

    pub fn handle_left_up(
        &mut self,
        x_pt: f32,
        y_pt: f32,
        cfg: &mut ReplacementTaskbarConfig,
        notch: &mut NotchConfig,
        layout: &LayoutResult,
    ) -> (Option<StudioAction>, bool) {
        if self.dragging_slider.take().is_some() {
            self.pressed_id = None;
            (None, true)
        } else {
            let pressed = self.pressed_id.take();
            if let Some(hit) = layout.hit_test(x_pt, y_pt).cloned()
                && pressed.as_deref() == Some(hit.id.as_str())
            {
                let act = apply_studio_interaction(&hit.id, None, cfg, notch, &mut self.active_tab);
                (Some(act), true)
            } else {
                (None, false)
            }
        }
    }

    pub fn handle_capture_lost(&mut self) -> bool {
        let had_slider = self.dragging_slider.take().is_some();
        let had_press = self.pressed_id.take().is_some();
        had_slider || had_press
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bar_view::{build_taskbar_tree, compute_window_region_rects};
    use crate::notch_view::build_notch_tree;
    use crate::studio_view::build_studio_tree;
    use kanso_notch::{MediaTrackInfo, NotchMode};
    use kanso_taskbar::{BarLayout, BarPosition, BarTheme, GlassStyle, merge_taskbar_entries, sample_taskbar_entries};
    use kanso_ui::layout::compute_layout;
    use kanso_win32::{DesktopWindow, SystemMetricsSnapshot};

    fn sample_telemetry() -> SystemMetricsSnapshot {
        SystemMetricsSnapshot {
            cpu_usage_pct: 12.0,
            memory_load_pct: 48,
            memory_used_gb: 7.7,
            memory_total_gb: 16.0,
            clock_hm: "14:20".to_owned(),
            date_short: "Mon, Dec 7".to_owned(),
            battery_pct: Some(92),
            battery_charging: true,
        }
    }

    fn studio_layout(
        state: &StudioInteractionState,
        cfg: &ReplacementTaskbarConfig,
        notch: &NotchConfig,
    ) -> LayoutResult {
        let tree = build_studio_tree(
            state.active_tab,
            cfg,
            notch,
            state.hovered_id.as_deref(),
            &state.status_line,
            "2560 × 1440 @ 150%",
            940.0,
            640.0,
        );
        compute_layout(&tree, 940.0, 640.0)
    }

    #[test]
    fn studio_every_tab_every_control_is_clickable_and_responsive() {
        let all_tabs = [
            StudioTab::Appearance,
            StudioTab::Dimensions,
            StudioTab::ShellPrivacy,
            StudioTab::Shortcuts,
            StudioTab::Notch,
            StudioTab::Modules,
            StudioTab::Diagnostics,
        ];

        for tab in all_tabs {
            let cfg_base = ReplacementTaskbarConfig::default();
            let notch_base = NotchConfig::default();
            let mut state_probe = StudioInteractionState {
                active_tab: tab,
                ..StudioInteractionState::default()
            };
            let layout = studio_layout(&state_probe, &cfg_base, &notch_base);
            assert!(
                !layout.hit_regions.is_empty(),
                "tab {tab:?} must expose hit regions"
            );

            for region in &layout.hit_regions {
                let cx = region.rect.x + region.rect.w * 0.5;
                let cy = region.rect.y + region.rect.h * 0.5;

                // Topmost hit_test at the control's center must resolve back to this exact control.
                let hit = layout
                    .hit_test(cx, cy)
                    .unwrap_or_else(|| panic!("no hit at center of {} on {tab:?}", region.id));
                assert_eq!(
                    hit.id, region.id,
                    "control {} on {tab:?} was occluded by {}",
                    region.id, hit.id
                );

                // Every interactive control must react to MouseMove -> LeftDown -> LeftUp.
                let mut cfg = ReplacementTaskbarConfig::default();
                let mut notch = NotchConfig::default();
                let mut st = StudioInteractionState {
                    active_tab: tab,
                    ..StudioInteractionState::default()
                };
                let _ = st.handle_mouse_move(cx, cy, &mut cfg, &mut notch, &layout);
                assert_eq!(st.hovered_id.as_deref(), Some(region.id.as_str()));

                let (down_act, _) = st.handle_left_down(cx, cy, &mut cfg, &mut notch, &layout);
                let (up_act, _) = st.handle_left_up(cx, cy, &mut cfg, &mut notch, &layout);

                let resolved = down_act.or(up_act).unwrap_or_else(|| {
                    panic!(
                        "clicking {} on {tab:?} produced no StudioAction",
                        region.id
                    )
                });
                assert_ne!(
                    resolved,
                    StudioAction::default(),
                    "clicking {} on {tab:?} produced a no-op StudioAction",
                    region.id
                );
            }
            state_probe.hovered_id = None;
        }
    }

    #[test]
    fn studio_full_navigation_and_slider_drag_flow() {
        let mut cfg = ReplacementTaskbarConfig::default();
        let mut notch = NotchConfig::default();
        let mut st = StudioInteractionState::default();

        let click_id = |st: &mut StudioInteractionState,
                        cfg: &mut ReplacementTaskbarConfig,
                        notch: &mut NotchConfig,
                        id: &str| {
            let layout = studio_layout(st, cfg, notch);
            let region = layout
                .hit_regions
                .iter()
                .find(|r| r.id == id)
                .unwrap_or_else(|| panic!("missing Studio hit_id {id}"))
                .clone();
            let cx = region.rect.x + region.rect.w * 0.5;
            let cy = region.rect.y + region.rect.h * 0.5;
            let (down, _) = st.handle_left_down(cx, cy, cfg, notch, &layout);
            let (up, _) = st.handle_left_up(cx, cy, cfg, notch, &layout);
            down.or(up).expect("action from click")
        };

        // Switch Appearance controls
        let act = click_id(&mut st, &mut cfg, &mut notch, "layout-dock");
        assert_eq!(cfg.layout, BarLayout::FloatingDock);
        assert!(act.reposition && act.sync_shell);

        let act = click_id(&mut st, &mut cfg, &mut notch, "glass-prism");
        assert_eq!(cfg.glass_style, GlassStyle::CrystalPrism);
        assert!(act.config_changed);

        let act = click_id(&mut st, &mut cfg, &mut notch, "theme-daylight");
        assert_eq!(cfg.theme, BarTheme::DaylightGlass);
        assert!(act.theme_changed);

        // Navigate to Dimensions & drag height slider to 100%
        let nav_dim = click_id(&mut st, &mut cfg, &mut notch, "nav-dimensions");
        assert!(nav_dim.tab_changed);
        assert_eq!(st.active_tab, StudioTab::Dimensions);

        let dim_layout = studio_layout(&st, &cfg, &notch);
        let slider = dim_layout
            .hit_regions
            .iter()
            .find(|r| r.id == "slider-height")
            .expect("slider-height")
            .clone();
        let sy = slider.rect.y + slider.rect.h * 0.5;
        let (down_act, _) = st.handle_left_down(
            slider.rect.x + slider.rect.w * 0.25,
            sy,
            &mut cfg,
            &mut notch,
            &dim_layout,
        );
        assert!(down_act.is_some());
        let (drag_act, _) = st.handle_mouse_move(
            slider.rect.x + slider.rect.w,
            sy,
            &mut cfg,
            &mut notch,
            &dim_layout,
        );
        assert!(drag_act.is_some());
        assert!((cfg.bar_height - 64.0).abs() < 0.01);
        let (_, dirty_up) = st.handle_left_up(
            slider.rect.x + slider.rect.w,
            sy,
            &mut cfg,
            &mut notch,
            &dim_layout,
        );
        assert!(dirty_up);
        assert!(st.dragging_slider.is_none());

        // Navigate to Shell & Privacy and toggle auto-hide
        let _ = click_id(&mut st, &mut cfg, &mut notch, "nav-shell");
        assert_eq!(st.active_tab, StudioTab::ShellPrivacy);
        let toggle_act = click_id(&mut st, &mut cfg, &mut notch, "toggle-auto-hide");
        assert!(cfg.auto_hide && toggle_act.sync_shell);

        // Navigate to Dynamic Notch and switch to Floating Island
        let _ = click_id(&mut st, &mut cfg, &mut notch, "nav-notch");
        assert_eq!(st.active_tab, StudioTab::Notch);
        let notch_act = click_id(&mut st, &mut cfg, &mut notch, "notch-style-island");
        assert!(notch_act.notch_changed);

        // Navigate to Diagnostics and reset defaults, then close Studio
        let _ = click_id(&mut st, &mut cfg, &mut notch, "nav-diagnostics");
        assert_eq!(st.active_tab, StudioTab::Diagnostics);
        let reset_act = click_id(&mut st, &mut cfg, &mut notch, "btn-reset-defaults");
        assert_eq!(cfg, ReplacementTaskbarConfig::default());
        assert_eq!(notch, NotchConfig::default());
        assert!(reset_act.theme_changed && reset_act.reposition && reset_act.sync_shell);

        let close_act = click_id(&mut st, &mut cfg, &mut notch, "btn-close-studio");
        assert!(close_act.close_studio);
    }

    #[test]
    fn studio_drag_off_and_capture_lost_cancel_interactions() {
        let mut cfg = ReplacementTaskbarConfig::default();
        let mut notch = NotchConfig::default();
        let mut st = StudioInteractionState::default();
        let layout = studio_layout(&st, &cfg, &notch);
        let region = layout
            .hit_regions
            .iter()
            .find(|r| r.id == "layout-full")
            .expect("layout-full")
            .clone();

        // Press inside button, release far outside -> must NOT switch layout.
        let _ = st.handle_left_down(
            region.rect.x + region.rect.w * 0.5,
            region.rect.y + region.rect.h * 0.5,
            &mut cfg,
            &mut notch,
            &layout,
        );
        assert_eq!(st.pressed_id.as_deref(), Some("layout-full"));
        let (up_act, _) = st.handle_left_up(5.0, 5.0, &mut cfg, &mut notch, &layout);
        assert!(up_act.is_none());
        assert_eq!(cfg.layout, BarLayout::SplitIslands);

        // Genuine CaptureLost clears pressed_id and dragging_slider cleanly, then next click succeeds.
        let _ = st.handle_left_down(
            region.rect.x + region.rect.w * 0.5,
            region.rect.y + region.rect.h * 0.5,
            &mut cfg,
            &mut notch,
            &layout,
        );
        assert!(st.handle_capture_lost());
        assert!(st.pressed_id.is_none());

        st.dragging_slider = Some(("slider-frost".to_owned(), Rect::new(0.0, 0.0, 100.0, 22.0)));
        assert!(st.handle_capture_lost());
        assert!(st.dragging_slider.is_none());

        let (up_after_lost, _) = st.handle_left_up(
            region.rect.x + region.rect.w * 0.5,
            region.rect.y + region.rect.h * 0.5,
            &mut cfg,
            &mut notch,
            &layout,
        );
        assert!(up_after_lost.is_none());
        assert_eq!(cfg.layout, BarLayout::SplitIslands);

        // Subsequent normal click works.
        let _ = st.handle_left_down(
            region.rect.x + region.rect.w * 0.5,
            region.rect.y + region.rect.h * 0.5,
            &mut cfg,
            &mut notch,
            &layout,
        );
        let (ok_act, _) = st.handle_left_up(
            region.rect.x + region.rect.w * 0.5,
            region.rect.y + region.rect.h * 0.5,
            &mut cfg,
            &mut notch,
            &layout,
        );
        assert!(ok_act.is_some());
        assert_eq!(cfg.layout, BarLayout::FullBar);
    }

    #[test]
    fn notch_interaction_tracks_press_release_and_capture_lost() {
        let notch_cfg = NotchConfig::default();
        let bar_cfg = ReplacementTaskbarConfig::default();
        let telemetry = sample_telemetry();
        let media = MediaTrackInfo {
            title: "Resonance".to_owned(),
            artist: "HOME".to_owned(),
            app_name: "Spotify".to_owned(),
            is_playing: true,
            has_session: true,
        };
        let (cw, ch) = notch_cfg.canvas_size_pt();
        let exp = notch_cfg.dimensions_for(NotchMode::Expanded);
        let tree = build_notch_tree(
            &notch_cfg,
            &bar_cfg,
            &media,
            &telemetry,
            None,
            exp.width_pt,
            exp.height_pt,
            exp.radius_pt,
            1.0,
            0.0,
            cw,
            ch,
        );
        let layout = compute_layout(&tree, cw, ch);

        let center_of = |id: &str| {
            let hr = layout
                .hit_regions
                .iter()
                .find(|h| h.id == id)
                .unwrap_or_else(|| panic!("missing {id}"));
            (hr.rect.x + hr.rect.w * 0.5, hr.rect.y + hr.rect.h * 0.5)
        };

        let (px, py) = center_of("notch-prev");
        let (nx, ny) = center_of("notch-next");
        let (mx, my) = center_of("notch-mute");

        let mut st = NotchInteractionState::default();

        // Press on prev, release on next -> must NOT fire either command.
        st.handle_left_down(px, py, &layout);
        assert_eq!(st.pressed_id.as_deref(), Some("notch-prev"));
        assert_eq!(st.handle_left_up(nx, ny, &layout), None);

        // Press on mute, CaptureLost -> clears pressed_id and suppresses subsequent LeftUp.
        st.handle_left_down(mx, my, &layout);
        assert!(st.handle_capture_lost());
        assert_eq!(st.handle_left_up(mx, my, &layout), None);

        // Normal press + release on mute fires ToggleMute.
        st.handle_left_down(mx, my, &layout);
        assert_eq!(st.handle_left_up(mx, my, &layout), Some(NotchCommand::ToggleMute));
    }

    #[test]
    fn taskbar_clicking_every_app_icon_and_shell_button_works_across_all_layouts_and_edges() {
        let telemetry = sample_telemetry();
        let studio_hwnd = 0x9999_isize;
        let mut entries = sample_taskbar_entries();
        entries.extend(merge_taskbar_entries(
            &[],
            &[DesktopWindow {
                hwnd: studio_hwnd,
                pid: 4242,
                title: "Kanso Studio".into(),
                exe_path: "C:\\Program Files\\Kanso\\kanso-daemon.exe".into(),
                exe_stem: "kanso-daemon".into(),
                is_focused: false,
                is_minimized: false,
            }],
            false,
        ));

        let expected_buttons = [
            ("btn-win-start", TaskbarCommand::OpenStartMenu),
            ("btn-win-search", TaskbarCommand::OpenSearch),
            ("btn-win-taskview", TaskbarCommand::OpenTaskView),
            ("btn-quick-settings", TaskbarCommand::OpenQuickSettings),
            ("btn-clock-notify", TaskbarCommand::OpenNotifications),
            ("btn-open-settings", TaskbarCommand::OpenOrFocusStudio),
            ("btn-show-desktop", TaskbarCommand::ShowDesktop),
        ];

        for position in BarPosition::ALL {
            for layout_mode in BarLayout::ALL {
                let cfg = ReplacementTaskbarConfig {
                    position,
                    layout: layout_mode,
                    ..ReplacementTaskbarConfig::default()
                };
                let canvas_h = cfg.canvas_height_pt();
                let tree = build_taskbar_tree(
                    &cfg,
                    &entries,
                    &telemetry,
                    None,
                    None,
                    true,
                    1707.0,
                    canvas_h,
                );
                let layout = compute_layout(&tree, 1707.0, canvas_h);
                let regions = compute_window_region_rects(&layout, 0.0, 1707.0, canvas_h);

                // Every taskbar app icon (including Kanso Studio!) must be hit-testable, interactive,
                // inside SetWindowRgn, and resolve to ActivateEntry even with 2 pt micro-jitter.
                for entry in &entries {
                    let hit_id = format!("entry:{}", entry.id);
                    let region = layout
                        .hit_regions
                        .iter()
                        .find(|r| r.id == hit_id)
                        .unwrap_or_else(|| {
                            panic!("missing {hit_id} in {layout_mode:?}/{position:?}")
                        });
                    let cx = region.rect.x + region.rect.w * 0.5;
                    let cy = region.rect.y + region.rect.h * 0.5;

                    assert!(
                        layout.is_interactive_point(cx, cy),
                        "{hit_id} must be inside interactive_rects"
                    );
                    assert!(
                        regions.iter().any(|r| r.contains(cx, cy)),
                        "{hit_id} must be enclosed by SetWindowRgn"
                    );
                    assert_eq!(layout.hit_test(cx, cy).map(|h| h.id.as_str()), Some(hit_id.as_str()));

                    let mut st = TaskbarInteractionState::default();
                    let mut entries_copy = entries.clone();
                    let mut order = Vec::new();

                    let down = st.handle_left_down(cx, cy, &layout, &entries_copy);
                    assert_eq!(
                        down,
                        vec![TaskbarCommand::HoldOpenInc, TaskbarCommand::MarkDirty]
                    );

                    // Simulate realistic 2 pt pointer micro-jitter (< 6 pt drag threshold) before release.
                    let jitter = st.handle_mouse_move(
                        cx + 2.0,
                        cy,
                        &cfg,
                        &layout,
                        &mut entries_copy,
                        &mut order,
                    );
                    assert!(jitter.is_empty());

                    let up = st.handle_left_up(cx + 2.0, cy, &layout, &entries_copy);
                    let expected_action = resolve_entry_activation(entry, false);
                    assert_eq!(
                        up,
                        vec![
                            TaskbarCommand::HoldOpenDec,
                            TaskbarCommand::ActivateEntry(expected_action),
                            TaskbarCommand::MarkDirty,
                        ],
                        "clicking {hit_id} in {layout_mode:?}/{position:?} failed"
                    );
                }

                // Every shell button must also activate cleanly on click.
                for (btn_id, expected_cmd) in &expected_buttons {
                    let region = layout
                        .hit_regions
                        .iter()
                        .find(|r| r.id == *btn_id)
                        .unwrap_or_else(|| panic!("missing {btn_id}"));
                    let cx = region.rect.x + region.rect.w * 0.5;
                    let cy = region.rect.y + region.rect.h * 0.5;
                    assert!(layout.is_interactive_point(cx, cy));
                    assert!(regions.iter().any(|r| r.contains(cx, cy)));

                    let mut st = TaskbarInteractionState::default();
                    let down = st.handle_left_down(cx, cy, &layout, &entries);
                    assert!(down.is_empty());
                    let up = st.handle_left_up(cx, cy, &layout, &entries);
                    assert_eq!(up, vec![expected_cmd.clone()]);
                }
            }
        }
    }

    #[test]
    fn taskbar_drag_reorder_saves_order_without_activating_app() {
        let cfg = ReplacementTaskbarConfig::default();
        let telemetry = sample_telemetry();
        let mut entries = sample_taskbar_entries();
        let mut order = Vec::new();
        let canvas_h = cfg.canvas_height_pt();
        let tree = build_taskbar_tree(&cfg, &entries, &telemetry, None, None, true, 1707.0, canvas_h);
        let layout = compute_layout(&tree, 1707.0, canvas_h);

        let first = layout
            .hit_regions
            .iter()
            .find(|r| r.id == "entry:sample-explorer")
            .expect("sample-explorer")
            .clone();
        let cx = first.rect.x + first.rect.w * 0.5;
        let cy = first.rect.y + first.rect.h * 0.5;

        let mut st = TaskbarInteractionState::default();
        let down = st.handle_left_down(cx, cy, &layout, &entries);
        assert_eq!(
            down,
            vec![TaskbarCommand::HoldOpenInc, TaskbarCommand::MarkDirty]
        );

        let move_cmds = st.handle_mouse_move(cx + 52.0, cy, &cfg, &layout, &mut entries, &mut order);
        assert!(move_cmds.contains(&TaskbarCommand::SyncSharedEntries));
        assert_eq!(entries[1].id, "sample-explorer");
        assert_eq!(st.active_drag_entry_id(), Some("sample-explorer"));

        let up_cmds = st.handle_left_up(cx + 52.0, cy, &layout, &entries);
        assert_eq!(
            up_cmds,
            vec![
                TaskbarCommand::HoldOpenDec,
                TaskbarCommand::SaveCustomOrder,
                TaskbarCommand::MarkDirty,
            ]
        );
        assert!(!st.is_dragging());
    }

    #[test]
    fn taskbar_capture_lost_and_release_outside_cancel_click_and_release_hold_open() {
        let cfg = ReplacementTaskbarConfig::default();
        let telemetry = sample_telemetry();
        let entries = sample_taskbar_entries();
        let canvas_h = cfg.canvas_height_pt();
        let tree = build_taskbar_tree(&cfg, &entries, &telemetry, None, None, true, 1707.0, canvas_h);
        let layout = compute_layout(&tree, 1707.0, canvas_h);

        let icon = layout
            .hit_regions
            .iter()
            .find(|r| r.id == "entry:sample-zen")
            .expect("sample-zen")
            .clone();
        let cx = icon.rect.x + icon.rect.w * 0.5;
        let cy = icon.rect.y + icon.rect.h * 0.5;

        // 1. CaptureLost cancels pending drag/click and balances HoldOpenDec.
        let mut st = TaskbarInteractionState::default();
        assert_eq!(
            st.handle_left_down(cx, cy, &layout, &entries),
            vec![TaskbarCommand::HoldOpenInc, TaskbarCommand::MarkDirty]
        );
        assert_eq!(
            st.handle_capture_lost(),
            vec![TaskbarCommand::HoldOpenDec, TaskbarCommand::MarkDirty]
        );
        assert!(!st.is_dragging());
        assert!(st.handle_left_up(cx, cy, &layout, &entries).is_empty());

        // 2. Releasing outside the icon (< 6 pt or different hit region) does NOT activate the app.
        let mut st2 = TaskbarInteractionState::default();
        assert_eq!(
            st2.handle_left_down(cx, cy, &layout, &entries),
            vec![TaskbarCommand::HoldOpenInc, TaskbarCommand::MarkDirty]
        );
        assert_eq!(
            st2.handle_left_up(1.0, 1.0, &layout, &entries),
            vec![TaskbarCommand::HoldOpenDec, TaskbarCommand::MarkDirty]
        );
    }
}
