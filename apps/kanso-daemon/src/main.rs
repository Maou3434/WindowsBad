//! **Kanso Daemon** — Ultra-lightweight native Windows 10/11 desktop customization shell
//! powered by Direct3D 11 + Direct2D + DirectWrite + DirectComposition (`kanso-ui`)
//! and pure in-memory Win32 APIs (`kanso-win32`, zero Windows Registry writes).

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod bar_view;
mod interaction;
mod notch_view;
mod studio_view;

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

use interaction::{
    NotchCommand, NotchInteractionState, StudioInteractionState, TaskbarCommand,
    TaskbarInteractionState,
};
use kanso_notch::{
    MediaTrackInfo, NotchConfig, NotchController, NotchMode, NotchSurface,
    cursor_in_expanded_notch, cursor_in_notch_trigger_zone,
};
use kanso_taskbar::{
    AutoHideController, AutoHideTransition, BackdropPacer, BarLayout, BarPosition, BarTheme,
    EntryAction, GlassStyle, ReplacementTaskbarConfig, TaskbarEntry, apply_custom_order,
    load_custom_order, merge_taskbar_entries, reorder_entry, resolve_entry_activation,
    save_custom_order,
};
use kanso_ui::Spring;
use kanso_ui::layout::{LayoutResult, compute_layout_with_measure};
use kanso_ui::renderer::D2dOverlayRenderer;
use kanso_ui::window::{
    AppWindow, AppWindowEvent, MenuItem, OverlayEvent, OverlayWindow, SingleInstanceGuard,
};
use kanso_win32::{
    DesktopStripCapturer, ICON_EXPORT_SIZE, MediaCommand, MediaSessionPoller, MediaSnapshot,
    MonitorGeometry, SystemMetricsSnapshot, SystemTelemetrySampler, actions,
    discover_pinned_shortcuts, enumerate_taskbar_windows_excluding, extract_file_icon_rgba,
    extract_window_icon_rgba, hotkeys, init_com_apartment, init_com_mta, shell,
};
use studio_view::{StudioTab, build_studio_tree};

// Minimal tray escape menu command IDs (full settings live in Kanso Studio)
const CMD_TRAY_OPEN_STUDIO: u32 = 1001;
const CMD_TRAY_RESTORE_QUIT: u32 = 1099;

// Per-icon dock context menu command IDs
const CMD_ENTRY_FOCUS: u32 = 2001;
const CMD_ENTRY_MINIMIZE: u32 = 2002;
const CMD_ENTRY_LAUNCH: u32 = 2003;
const CMD_ENTRY_CLOSE: u32 = 2004;
const CMD_ENTRY_MOVE_LEFT: u32 = 2005;
const CMD_ENTRY_MOVE_RIGHT: u32 = 2006;

/// On-demand **Kanso Studio** window state; dropped completely (`0 MB` idle RAM) when closed.
struct StudioHost {
    window: AppWindow,
    renderer: D2dOverlayRenderer,
    state: StudioInteractionState,
    width_pt: f32,
    height_pt: f32,
    scale: f32,
    last_layout: LayoutResult,
    dirty: bool,
}

impl StudioHost {
    fn open(cfg: &ReplacementTaskbarConfig, monitor: MonitorGeometry) -> Option<Self> {
        let initial_scale = monitor.scale.max(1.0);
        let dark = cfg.theme != BarTheme::DaylightGlass;
        let window = AppWindow::new("Kanso Studio", 940.0, 640.0, initial_scale, dark).ok()?;
        let scale = window.scale();
        let (w_px, h_px) = window.client_size_px();
        let renderer = D2dOverlayRenderer::new(window.hwnd(), w_px, h_px, scale).ok()?;
        Some(Self {
            window,
            renderer,
            state: StudioInteractionState::default(),
            width_pt: (w_px as f32 / scale).max(640.0),
            height_pt: (h_px as f32 / scale).max(480.0),
            scale,
            last_layout: LayoutResult::default(),
            dirty: true,
        })
    }

    fn render_if_dirty(
        &mut self,
        cfg: &ReplacementTaskbarConfig,
        notch: &NotchConfig,
        monitor_info: &str,
    ) {
        if !self.dirty {
            return;
        }
        let tree = build_studio_tree(
            self.state.active_tab,
            cfg,
            notch,
            self.state.hovered_id.as_deref(),
            &self.state.status_line,
            monitor_info,
            self.width_pt,
            self.height_pt,
        );
        self.last_layout = compute_layout_with_measure(
            &tree,
            self.width_pt,
            self.height_pt,
            |s, st| self.renderer.measure_text(s, st),
        );
        let _ = self
            .renderer
            .render(&self.last_layout.commands, self.width_pt, self.height_pt);
        self.dirty = false;
    }
}

/// Top-center morphing **Kanso Notch** overlay host (NotchPixel + MacBook Island).
struct NotchHost {
    window: OverlayWindow,
    renderer: D2dOverlayRenderer,
    controller: NotchController,
    input: NotchInteractionState,
    spring_w: Spring,
    spring_h: Spring,
    spring_r: Spring,
    spring_expand: Spring,
    eq_phase: f32,
    canvas_w_pt: f32,
    canvas_h_pt: f32,
    last_bounds: (i32, i32, i32, i32, i32),
    last_layout: LayoutResult,
    dirty: bool,
}

impl NotchHost {
    fn compute_bounds_px(
        cfg: &NotchConfig,
        monitor: MonitorGeometry,
    ) -> (i32, i32, i32, i32, f32, f32) {
        let (cw, ch) = cfg.canvas_size_pt();
        let w_px = ((cw * monitor.scale).round() as i32).max(64);
        let h_px = ((ch * monitor.scale).round() as i32).max(32);
        let x_px = monitor.left_px + ((monitor.width_px - w_px) / 2);
        let y_px = monitor.top_px;
        (x_px, y_px, w_px, h_px, cw, ch)
    }

    fn new(
        cfg: &NotchConfig,
        bar_cfg: &ReplacementTaskbarConfig,
        monitor: MonitorGeometry,
    ) -> Option<Self> {
        let (x, y, w, h, cw, ch) = Self::compute_bounds_px(cfg, monitor);
        let window = OverlayWindow::new_secondary(
            "Kanso Notch",
            x,
            y,
            w,
            h,
            monitor.scale,
            bar_cfg.hide_in_screenshots,
        )
        .ok()?;
        let renderer =
            D2dOverlayRenderer::new(window.hwnd(), w as u32, h as u32, monitor.scale).ok()?;
        let init_mode = if !cfg.enabled || bar_cfg.position == BarPosition::Top {
            NotchMode::Hidden
        } else if cfg.auto_hide {
            NotchMode::MinimalIndicator
        } else {
            NotchMode::CompactIdle
        };
        let init_dims = cfg.dimensions_for(init_mode);
        let scale_i = (monitor.scale * 100.0).round() as i32;
        let mut host = Self {
            window,
            renderer,
            controller: NotchController::new(),
            input: NotchInteractionState::default(),
            spring_w: Spring::snappy(init_dims.width_pt),
            spring_h: Spring::snappy(init_dims.height_pt),
            spring_r: Spring::snappy(init_dims.radius_pt),
            spring_expand: Spring::snappy(0.0),
            eq_phase: 0.0,
            canvas_w_pt: cw,
            canvas_h_pt: ch,
            last_bounds: (x, y, w, h, scale_i),
            last_layout: LayoutResult::default(),
            dirty: true,
        };
        if init_mode == NotchMode::Hidden {
            host.window.set_visible(false);
        }
        if cfg.auto_hide || init_mode == NotchMode::Hidden {
            host.window.set_interactive_regions(Vec::new(), &[], false);
        }
        host.capture_backdrop_if_glass(cfg, bar_cfg, monitor);
        Some(host)
    }

    /// Captures a clean top-center backdrop strip for Liquid Glass mode while enforcing
    /// Invariant #3 (never captures the notch into its own backdrop when screenshot visibility is on).
    fn capture_backdrop_if_glass(
        &mut self,
        cfg: &NotchConfig,
        bar_cfg: &ReplacementTaskbarConfig,
        monitor: MonitorGeometry,
    ) {
        if !cfg.enabled
            || cfg.surface != NotchSurface::LiquidGlass
            || bar_cfg.position == BarPosition::Top
        {
            return;
        }
        let need_hide = !bar_cfg.hide_in_screenshots;
        if need_hide {
            self.window.set_visible(false);
            std::thread::sleep(Duration::from_millis(20));
        }
        let (x, y, w, h, _, _) = Self::compute_bounds_px(cfg, monitor);
        let dst_w = (w as u32 / 2).clamp(160, 512);
        let dst_h = (h as u32 / 2).clamp(64, 192);
        let mut cap = DesktopStripCapturer::new();
        let mut scratch = Vec::new();
        if cap.capture_bgra_into(x, y, w, h, dst_w, dst_h, &mut scratch) {
            self.renderer.upload_backdrop_bgra(dst_w, dst_h, &scratch);
            self.dirty = true;
        }
        if need_hide && self.controller.mode() != NotchMode::Hidden {
            self.window.set_visible(true);
        }
    }

    fn reposition(
        &mut self,
        cfg: &NotchConfig,
        bar_cfg: &ReplacementTaskbarConfig,
        monitor: MonitorGeometry,
    ) {
        let (x, y, w, h, cw, ch) = Self::compute_bounds_px(cfg, monitor);
        let scale_i = (monitor.scale * 100.0).round() as i32;
        let next = (x, y, w, h, scale_i);
        if next == self.last_bounds {
            return;
        }
        let (_, _, pw, ph, pscale) = self.last_bounds;
        let size_or_scale_changed = (w, h, scale_i) != (pw, ph, pscale);
        self.last_bounds = next;
        self.canvas_w_pt = cw;
        self.canvas_h_pt = ch;
        self.window.set_bounds(x, y, w, h, monitor.scale);
        if size_or_scale_changed {
            let _ = self.renderer.resize(w as u32, h as u32, monitor.scale);
        }
        self.capture_backdrop_if_glass(cfg, bar_cfg, monitor);
        self.dirty = true;
    }

    #[allow(clippy::too_many_arguments)]
    fn step_and_render(
        &mut self,
        cfg: &NotchConfig,
        bar_cfg: &ReplacementTaskbarConfig,
        media: &MediaTrackInfo,
        telemetry: &SystemMetricsSnapshot,
        fullscreen_active: bool,
        notch_glass_visible: &AtomicBool,
        dt_sec: f32,
        now_ms: u64,
    ) -> bool {
        let top_edge_occupied = bar_cfg.position == BarPosition::Top;
        let prev_mode = self.controller.mode();
        let effective_hover = if cfg.auto_hide {
            let cursor = shell::cursor_position_px();
            let mon = shell::primary_monitor_geometry();
            if prev_mode == NotchMode::Expanded {
                self.input.hovered_surface
                    || cursor_in_expanded_notch(
                        cursor,
                        mon.left_px,
                        mon.top_px,
                        mon.width_px,
                        mon.scale,
                        cfg,
                    )
            } else {
                cursor_in_notch_trigger_zone(
                    cursor,
                    mon.left_px,
                    mon.top_px,
                    mon.width_px,
                    mon.scale,
                    cfg.width_scale,
                )
            }
        } else {
            self.input.hovered_surface
        };

        let mode_changed = self.controller.step(
            cfg,
            effective_hover,
            media.is_active(),
            fullscreen_active,
            top_edge_occupied,
            now_ms,
        );
        let mode = self.controller.mode();
        let glass_now_visible = cfg.enabled
            && cfg.surface == NotchSurface::LiquidGlass
            && mode != NotchMode::Hidden
            && mode != NotchMode::MinimalIndicator;
        let was_glass_visible = notch_glass_visible.swap(glass_now_visible, Ordering::AcqRel);
        if glass_now_visible && !was_glass_visible {
            // Invariant #3: pre-capture a clean top-center desktop strip before revealing Liquid Glass.
            self.capture_backdrop_if_glass(cfg, bar_cfg, shell::primary_monitor_geometry());
        }

        let target = cfg.dimensions_for(mode);
        self.spring_w.set_target(target.width_pt);
        self.spring_h.set_target(target.height_pt);
        self.spring_r.set_target(target.radius_pt);
        self.spring_expand
            .set_target(if mode == NotchMode::Expanded { 1.0 } else { 0.0 });

        let anim_w = self.spring_w.step(dt_sec);
        let anim_h = self.spring_h.step(dt_sec);
        let anim_r = self.spring_r.step(dt_sec);
        let anim_e = self.spring_expand.step(dt_sec);
        let animating = anim_w || anim_h || anim_r || anim_e;

        let visible = mode != NotchMode::Hidden || self.spring_h.value >= 1.5;
        if visible
            && mode != NotchMode::MinimalIndicator
            && cfg.show_media
            && media.is_playing
        {
            self.eq_phase = (self.eq_phase + dt_sec * 6.5) % std::f32::consts::TAU;
            self.dirty = true;
        }
        if mode_changed || animating {
            self.dirty = true;
        }

        if self.dirty {
            if !visible {
                self.window.set_interactive_regions(Vec::new(), &[], false);
                self.window.set_visible(false);
                self.dirty = false;
                return false;
            }
            self.window.set_visible(true);
            let tree = notch_view::build_notch_tree(
                cfg,
                bar_cfg,
                media,
                telemetry,
                self.input.hovered_id.as_deref(),
                self.spring_w.value,
                self.spring_h.value,
                self.spring_r.value,
                self.spring_expand.value,
                self.eq_phase,
                self.canvas_w_pt,
                self.canvas_h_pt,
            );
            self.last_layout = compute_layout_with_measure(
                &tree,
                self.canvas_w_pt,
                self.canvas_h_pt,
                |s, st| self.renderer.measure_text(s, st),
            );

            // In MinimalIndicator mode (or while collapsing), stay 100% click-through via
            // WS_EX_TRANSPARENT so Chrome tabs and window titlebars are never blocked.
            let allow_input = mode != NotchMode::Hidden
                && mode != NotchMode::MinimalIndicator
                && (!cfg.auto_hide || self.spring_expand.value >= 0.35);

            if allow_input {
                const PAD: f32 = 10.0;
                let region_rects: Vec<kanso_ui::Rect> = self
                    .last_layout
                    .interactive_rects
                    .iter()
                    .map(|r| {
                        let x1 = (r.x - PAD).max(0.0);
                        let y1 = (r.y - PAD).max(0.0);
                        let x2 = (r.x + r.w + PAD).min(self.canvas_w_pt);
                        let y2 = (r.y + r.h + PAD).min(self.canvas_h_pt);
                        kanso_ui::Rect::new(x1, y1, (x2 - x1).max(0.0), (y2 - y1).max(0.0))
                    })
                    .collect();
                self.window.set_interactive_regions(
                    self.last_layout.interactive_rects.clone(),
                    &region_rects,
                    true,
                );
            } else {
                self.window.set_interactive_regions(Vec::new(), &[], false);
            }

            let _ = self
                .renderer
                .render(&self.last_layout.commands, self.canvas_w_pt, self.canvas_h_pt);
            self.dirty = false;
        }

        animating
    }
}

struct BackdropFrame {
    generation: u64,
    width: u32,
    height: u32,
    bgra: Vec<u8>,
}

enum WorkerMsg {
    EntriesUpdated(Vec<TaskbarEntry>),
    IconReady { key: String, rgba: Vec<u8> },
    TelemetryUpdated(SystemMetricsSnapshot),
    MediaUpdated(MediaTrackInfo),
    FullscreenChanged(bool),
    ToggleNotch,
    AutoHideChanged(bool),
}

fn snapshot_to_track_info(snap: MediaSnapshot) -> MediaTrackInfo {
    MediaTrackInfo {
        title: snap.title,
        artist: snap.artist,
        app_name: snap.app_name,
        is_playing: snap.is_playing,
        has_session: snap.has_session,
    }
}

fn execute_resolved_action(action: EntryAction) {
    match action {
        EntryAction::FocusOrToggle(hwnd) => actions::focus_or_toggle_window(hwnd),
        EntryAction::Focus(hwnd) => actions::focus_window(hwnd),
        EntryAction::Launch(path) => actions::launch_shortcut(&path),
        EntryAction::None => {}
    }
}

fn sync_shell_visibility_and_work_area(cfg: &ReplacementTaskbarConfig) {
    if cfg.hide_native_taskbar {
        shell::hide_native_taskbar(cfg.include_secondary_monitors);
    } else {
        shell::restore_native_taskbar_now();
    }

    if cfg.effective_reserve_work_area() {
        let _ = shell::reserve_work_area(
            cfg.position == BarPosition::Bottom,
            cfg.reserved_height_pt(),
        );
    } else if cfg.hide_native_taskbar {
        // Auto-hide or reserve_work_area=false while native taskbar is hidden:
        // expand work area to the full monitor instead of restoring the native taskbar's slot.
        let _ = shell::expand_work_area_to_full_monitor();
    }
}

/// Coalescing background worker that executes `SPI_SETWORKAREA` + `SPIF_SENDCHANGE` off the UI
/// thread so switching layouts, edges, or dragging sliders in Studio never stalls rendering.
struct ShellSyncWorker {
    pending: Arc<(Mutex<Option<(ReplacementTaskbarConfig, bool)>>, Condvar)>,
}

impl ShellSyncWorker {
    fn spawn(running: Arc<AtomicBool>) -> Self {
        let pending = Arc::new((Mutex::new(None::<(ReplacementTaskbarConfig, bool)>), Condvar::new()));
        let shared = pending.clone();
        let _ = std::thread::Builder::new()
            .name("kanso-shell-sync".to_owned())
            .spawn(move || {
                let (lock, cvar) = &*shared;
                loop {
                    let job = {
                        let Ok(mut guard) = lock.lock() else {
                            break;
                        };
                        while guard.is_none() && running.load(Ordering::Acquire) {
                            match cvar.wait(guard) {
                                Ok(g) => guard = g,
                                Err(_) => return,
                            }
                        }
                        if !running.load(Ordering::Acquire) {
                            break;
                        }
                        guard.take()
                    };
                    if let Some((cfg, invalidate_cache)) = job {
                        if invalidate_cache {
                            shell::invalidate_work_area_cache();
                        }
                        sync_shell_visibility_and_work_area(&cfg);
                    }
                }
            });
        Self { pending }
    }

    fn request(&self, cfg: &ReplacementTaskbarConfig, invalidate_cache: bool) {
        let (lock, cvar) = &*self.pending;
        if let Ok(mut guard) = lock.lock() {
            let prev_invalidate = guard.as_ref().is_some_and(|(_, inv)| *inv);
            *guard = Some((cfg.clone(), invalidate_cache || prev_invalidate));
            cvar.notify_one();
        }
    }

    fn wake_for_exit(&self) {
        let (lock, cvar) = &*self.pending;
        if let Ok(mut guard) = lock.lock() {
            *guard = None;
            cvar.notify_all();
        }
    }
}

fn compute_overlay_bounds_px(
    cfg: &ReplacementTaskbarConfig,
    monitor: MonitorGeometry,
) -> (i32, i32, i32, i32, f32, f32) {
    let canvas_h_pt = cfg.canvas_height_pt().ceil();
    let canvas_h_px = ((canvas_h_pt * monitor.scale).round() as i32).max(24);
    let y_px = match cfg.position {
        BarPosition::Bottom => monitor.top_px + monitor.height_px - canvas_h_px,
        BarPosition::Top => monitor.top_px,
    };
    (
        monitor.left_px,
        y_px,
        monitor.width_px.max(1),
        canvas_h_px,
        monitor.width_pt,
        canvas_h_pt,
    )
}

fn capture_strip_into(
    capturer: &mut DesktopStripCapturer,
    cfg: &ReplacementTaskbarConfig,
    monitor: MonitorGeometry,
    shared_backdrop: &Arc<Mutex<BackdropFrame>>,
    scratch: &mut Vec<u8>,
    gen_counter: &AtomicU64,
) -> bool {
    let (_, strip_y_px, width_px, height_px, _, _) = compute_overlay_bounds_px(cfg, monitor);
    let dst_w = (width_px as u32 / 2).clamp(384, 1024);
    let dst_h = (height_px as u32 / 2).clamp(32, 128);

    if capturer.capture_bgra_into(
        monitor.left_px,
        strip_y_px,
        width_px,
        height_px,
        dst_w,
        dst_h,
        scratch,
    ) {
        let next_gen = gen_counter.fetch_add(1, Ordering::AcqRel) + 1;
        if let Ok(mut guard) = shared_backdrop.lock() {
            guard.generation = next_gen;
            guard.width = dst_w;
            guard.height = dst_h;
            guard.bgra.clear();
            guard.bgra.extend_from_slice(scratch);
        }
        return true;
    }
    false
}

fn entry_signature(entries: &[TaskbarEntry]) -> Vec<(String, String, bool, bool, usize)> {
    entries
        .iter()
        .map(|e| {
            (
                e.id.clone(),
                e.tooltip.clone(),
                e.is_focused,
                e.is_minimized,
                e.windows.len(),
            )
        })
        .collect()
}

fn spawn_desktop_poller(
    hwnd_raw: isize,
    excluded_hwnds: Vec<isize>,
    tx: mpsc::Sender<WorkerMsg>,
    shared_config: Arc<Mutex<ReplacementTaskbarConfig>>,
    shared_order: Arc<Mutex<Vec<String>>>,
    shared_entries: Arc<Mutex<Vec<TaskbarEntry>>>,
    running: Arc<AtomicBool>,
) {
    let _ = std::thread::Builder::new()
        .name("kanso-desktop-poller".to_owned())
        .spawn(move || {
            init_com_apartment();
            let mut sampler = SystemTelemetrySampler::new();
            let mut pinned = discover_pinned_shortcuts();
            let mut extracted_icons: HashSet<String> = HashSet::new();
            let mut last_sig = Vec::new();
            let mut last_fullscreen = false;
            let mut tick: u32 = 0;

            while running.load(Ordering::Acquire) {
                let cfg = shared_config.lock().map(|g| g.clone()).unwrap_or_default();
                if cfg.hide_native_taskbar {
                    shell::keep_native_taskbar_hidden(cfg.include_secondary_monitors);
                }

                if tick.is_multiple_of(40) {
                    pinned = discover_pinned_shortcuts();
                }

                let windows = enumerate_taskbar_windows_excluding(&excluded_hwnds);
                let mut entries = merge_taskbar_entries(&pinned, &windows, cfg.show_pinned_apps);
                if let Ok(order) = shared_order.lock() {
                    apply_custom_order(&mut entries, &order);
                }

                let mut woke = false;
                for entry in &entries {
                    if entry.icon_key.is_empty() || extracted_icons.contains(&entry.icon_key) {
                        continue;
                    }
                    let rgba_opt = if let Some(win) = entry.windows.first() {
                        extract_window_icon_rgba(win.hwnd, &win.exe_path)
                    } else if let Some(ref lnk) = entry.launch_path {
                        extract_file_icon_rgba(lnk)
                    } else {
                        extract_file_icon_rgba(&entry.icon_key)
                    };
                    if let Some(rgba) = rgba_opt {
                        extracted_icons.insert(entry.icon_key.clone());
                        let _ = tx.send(WorkerMsg::IconReady {
                            key: entry.icon_key.clone(),
                            rgba,
                        });
                        woke = true;
                    }
                }

                let sig = entry_signature(&entries);
                if sig != last_sig {
                    last_sig = sig;
                    if let Ok(mut guard) = shared_entries.lock() {
                        *guard = entries.clone();
                    }
                    let _ = tx.send(WorkerMsg::EntriesUpdated(entries));
                    woke = true;
                }

                if tick.is_multiple_of(4) {
                    let snap = sampler.sample_live();
                    let _ = tx.send(WorkerMsg::TelemetryUpdated(snap));
                    woke = true;
                }

                if tick.is_multiple_of(2) {
                    let fs = shell::is_fullscreen_app_active();
                    if fs != last_fullscreen {
                        last_fullscreen = fs;
                        let _ = tx.send(WorkerMsg::FullscreenChanged(fs));
                        woke = true;
                    }
                }

                if woke {
                    OverlayWindow::post_wake(hwnd_raw);
                }

                tick = tick.wrapping_add(1);
                std::thread::sleep(Duration::from_millis(250));
            }
        });
}

/// Dedicated WinRT GSMTC media worker thread so cross-process COM IPC never stalls
/// `kanso-desktop-poller` and transport commands reuse one persistent worker instead of
/// spawning a new OS thread per click.
fn spawn_media_worker(
    hwnd_raw: isize,
    tx: mpsc::Sender<WorkerMsg>,
    cmd_rx: mpsc::Receiver<MediaCommand>,
    media_enabled: Arc<AtomicBool>,
    running: Arc<AtomicBool>,
) {
    let _ = std::thread::Builder::new()
        .name("kanso-media-worker".to_owned())
        .spawn(move || {
            init_com_mta();
            let mut poller = MediaSessionPoller::new();
            let mut last_media = MediaTrackInfo::default();

            while running.load(Ordering::Acquire) {
                let active = media_enabled.load(Ordering::Acquire);
                match cmd_rx.recv_timeout(Duration::from_millis(if active { 500 } else { 750 })) {
                    Ok(cmd) => {
                        poller.execute_command(cmd);
                        while let Ok(extra) = cmd_rx.try_recv() {
                            poller.execute_command(extra);
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
                if !running.load(Ordering::Acquire) {
                    break;
                }
                if !media_enabled.load(Ordering::Acquire) {
                    if last_media.has_session {
                        last_media = MediaTrackInfo::default();
                        let _ = tx.send(WorkerMsg::MediaUpdated(last_media.clone()));
                        OverlayWindow::post_wake(hwnd_raw);
                    }
                    continue;
                }
                let next = snapshot_to_track_info(poller.poll());
                if next != last_media {
                    last_media = next.clone();
                    let _ = tx.send(WorkerMsg::MediaUpdated(next));
                    OverlayWindow::post_wake(hwnd_raw);
                }
            }
        });
}

#[allow(clippy::too_many_arguments)]
fn spawn_backdrop_capturer(
    hwnd_raw: isize,
    shared_config: Arc<Mutex<ReplacementTaskbarConfig>>,
    shared_notch_config: Arc<Mutex<NotchConfig>>,
    auto_hide_revealed: Arc<AtomicBool>,
    notch_glass_visible: Arc<AtomicBool>,
    shared_backdrop: Arc<Mutex<BackdropFrame>>,
    backdrop_gen: Arc<AtomicU64>,
    shared_notch_backdrop: Arc<Mutex<BackdropFrame>>,
    notch_backdrop_gen: Arc<AtomicU64>,
    running: Arc<AtomicBool>,
) {
    let _ = std::thread::Builder::new()
        .name("kanso-backdrop-capturer".to_owned())
        .spawn(move || {
            let mut capturer = DesktopStripCapturer::new();
            let mut last_bgra: Vec<u8> = Vec::new();
            let mut last_notch_bgra: Vec<u8> = Vec::new();
            let started = Instant::now();
            let mut pacer = BackdropPacer::new(0);

            while running.load(Ordering::Acquire) {
                let cfg = shared_config.lock().map(|g| g.clone()).unwrap_or_default();

                // Invariant #3: pause continuous capture whenever overlays are visible in screenshots
                // to prevent feedback loops.
                if !cfg.hide_in_screenshots {
                    std::thread::sleep(Duration::from_millis(100));
                    continue;
                }

                let capture_bar = !cfg.auto_hide || auto_hide_revealed.load(Ordering::Acquire);
                let capture_notch = notch_glass_visible.load(Ordering::Acquire);

                if !capture_bar && !capture_notch {
                    last_bgra.clear();
                    last_notch_bgra.clear();
                    std::thread::sleep(Duration::from_millis(100));
                    continue;
                }

                let monitor = shell::primary_monitor_geometry();
                let now_ms = started.elapsed().as_millis() as u64;
                let mut captured_any = false;

                if capture_bar
                    && capture_strip_into(
                        &mut capturer,
                        &cfg,
                        monitor,
                        &shared_backdrop,
                        &mut last_bgra,
                        &backdrop_gen,
                    )
                {
                    captured_any = true;
                } else if !capture_bar {
                    last_bgra.clear();
                }

                if capture_notch {
                    let notch_cfg = shared_notch_config
                        .lock()
                        .map(|g| g.clone())
                        .unwrap_or_default();
                    let (nx, ny, nw, nh, _, _) = NotchHost::compute_bounds_px(&notch_cfg, monitor);
                    let dst_w = (nw as u32 / 2).clamp(160, 512);
                    let dst_h = (nh as u32 / 2).clamp(64, 192);
                    if capturer.capture_bgra_into(
                        nx,
                        ny,
                        nw,
                        nh,
                        dst_w,
                        dst_h,
                        &mut last_notch_bgra,
                    ) {
                        let next_gen = notch_backdrop_gen.fetch_add(1, Ordering::AcqRel) + 1;
                        if let Ok(mut guard) = shared_notch_backdrop.lock() {
                            guard.generation = next_gen;
                            guard.width = dst_w;
                            guard.height = dst_h;
                            guard.bgra.clear();
                            guard.bgra.extend_from_slice(&last_notch_bgra);
                        }
                        captured_any = true;
                    }
                } else {
                    last_notch_bgra.clear();
                }

                if captured_any {
                    pacer.record_activity(now_ms, shell::foreground_window_id());
                    OverlayWindow::post_wake(hwnd_raw);
                }

                let sleep_ms = pacer.next_sleep_ms(started.elapsed().as_millis() as u64).max(16);
                let mut slept = 0u64;
                while slept < sleep_ms && running.load(Ordering::Acquire) {
                    let step = (sleep_ms - slept).min(24);
                    std::thread::sleep(Duration::from_millis(step));
                    slept += step;
                    let fg = shell::foreground_window_id();
                    if pacer.fg_changed(fg) {
                        pacer.record_activity(started.elapsed().as_millis() as u64, fg);
                        break;
                    }
                }
            }
        });
}

#[allow(clippy::too_many_arguments)]
fn spawn_auto_hide_monitor(
    hwnd_raw: isize,
    tx: mpsc::Sender<WorkerMsg>,
    shared_config: Arc<Mutex<ReplacementTaskbarConfig>>,
    shared_notch_config: Arc<Mutex<NotchConfig>>,
    auto_hide_revealed: Arc<AtomicBool>,
    hold_open_count: Arc<AtomicUsize>,
    shared_backdrop: Arc<Mutex<BackdropFrame>>,
    backdrop_gen: Arc<AtomicU64>,
    running: Arc<AtomicBool>,
) {
    let _ = std::thread::Builder::new()
        .name("kanso-auto-hide".to_owned())
        .spawn(move || {
            let started = Instant::now();
            let mut ctrl = AutoHideController::new(auto_hide_revealed.load(Ordering::Acquire));
            let mut reveal_capturer = DesktopStripCapturer::new();
            let mut reveal_scratch = Vec::new();
            let mut notch_in_trigger = false;

            while running.load(Ordering::Acquire) {
                let cfg = shared_config.lock().map(|g| g.clone()).unwrap_or_default();
                let notch_cfg = shared_notch_config
                    .lock()
                    .map(|g| g.clone())
                    .unwrap_or_default();
                let notch_watch = notch_cfg.enabled
                    && notch_cfg.auto_hide
                    && notch_cfg.expand_on_hover
                    && cfg.position != BarPosition::Top;

                let cursor = shell::cursor_position_px();
                let monitor = shell::primary_monitor_geometry();

                if notch_watch {
                    let hit = cursor_in_notch_trigger_zone(
                        cursor,
                        monitor.left_px,
                        monitor.top_px,
                        monitor.width_px,
                        monitor.scale,
                        notch_cfg.width_scale,
                    );
                    if hit || notch_in_trigger {
                        notch_in_trigger = hit;
                        OverlayWindow::post_wake(hwnd_raw);
                    }
                } else {
                    notch_in_trigger = false;
                }

                if !cfg.auto_hide {
                    if !auto_hide_revealed.swap(true, Ordering::AcqRel) {
                        let _ = tx.send(WorkerMsg::AutoHideChanged(true));
                        OverlayWindow::post_wake(hwnd_raw);
                    }
                    std::thread::sleep(Duration::from_millis(if notch_watch { 20 } else { 60 }));
                    continue;
                }

                let hold = hold_open_count.load(Ordering::Acquire) > 0
                    || shell::is_windows_shell_flyout_open();
                let now_ms = started.elapsed().as_millis() as u64;

                match ctrl.step(
                    cfg.auto_hide,
                    cfg.position,
                    cursor,
                    monitor,
                    cfg.reserved_height_pt(),
                    hold,
                    now_ms,
                ) {
                    AutoHideTransition::Reveal => {
                        // Invariant #3: pre-capture clean desktop pixels before revealing the bar.
                        reveal_scratch.clear();
                        let _ = capture_strip_into(
                            &mut reveal_capturer,
                            &cfg,
                            monitor,
                            &shared_backdrop,
                            &mut reveal_scratch,
                            &backdrop_gen,
                        );
                        auto_hide_revealed.store(true, Ordering::Release);
                        let _ = tx.send(WorkerMsg::AutoHideChanged(true));
                        OverlayWindow::post_wake(hwnd_raw);
                    }
                    AutoHideTransition::Hide => {
                        auto_hide_revealed.store(false, Ordering::Release);
                        let _ = tx.send(WorkerMsg::AutoHideChanged(false));
                        OverlayWindow::post_wake(hwnd_raw);
                    }
                    AutoHideTransition::Unchanged => {}
                }

                std::thread::sleep(Duration::from_millis(16));
            }
        });
}

fn build_tray_context_menu() -> Vec<MenuItem> {
    vec![
        MenuItem::Action {
            id: CMD_TRAY_OPEN_STUDIO,
            label: "Open Kanso Studio...".to_owned(),
            checked: false,
        },
        MenuItem::Separator,
        MenuItem::Action {
            id: CMD_TRAY_RESTORE_QUIT,
            label: "Restore Windows Taskbar & Quit".to_owned(),
            checked: false,
        },
    ]
}

fn build_entry_context_menu(entry: &TaskbarEntry, idx: usize, total: usize) -> Vec<MenuItem> {
    let mut items = Vec::new();
    if !entry.windows.is_empty() {
        items.push(MenuItem::Action {
            id: CMD_ENTRY_FOCUS,
            label: format!("Focus / Toggle {}", entry.label),
            checked: false,
        });
        items.push(MenuItem::Action {
            id: CMD_ENTRY_MINIMIZE,
            label: "Minimize".to_owned(),
            checked: false,
        });
        if entry.launch_path.is_some() {
            items.push(MenuItem::Action {
                id: CMD_ENTRY_LAUNCH,
                label: "Open New Window".to_owned(),
                checked: false,
            });
        }
        items.push(MenuItem::Separator);
        items.push(MenuItem::Action {
            id: CMD_ENTRY_CLOSE,
            label: "Close Window".to_owned(),
            checked: false,
        });
    } else if entry.launch_path.is_some() {
        items.push(MenuItem::Action {
            id: CMD_ENTRY_LAUNCH,
            label: format!("Open {}", entry.label),
            checked: false,
        });
    }

    if total > 1 {
        items.push(MenuItem::Separator);
        if idx > 0 {
            items.push(MenuItem::Action {
                id: CMD_ENTRY_MOVE_LEFT,
                label: "Move Left".to_owned(),
                checked: false,
            });
        }
        if idx + 1 < total {
            items.push(MenuItem::Action {
                id: CMD_ENTRY_MOVE_RIGHT,
                label: "Move Right".to_owned(),
                checked: false,
            });
        }
    }
    items
}

fn parse_config_from_args<'a>(
    args: impl IntoIterator<Item = &'a str>,
) -> ReplacementTaskbarConfig {
    let mut cfg = ReplacementTaskbarConfig::default();
    let list: Vec<&'a str> = args.into_iter().collect();
    let mut i = 0usize;
    while i < list.len() {
        match list[i] {
            "--auto-hide" => cfg.auto_hide = true,
            "--show-in-screenshots" => cfg.hide_in_screenshots = false,
            "--top" => cfg.position = BarPosition::Top,
            "--layout" if i + 1 < list.len() => {
                i += 1;
                cfg.layout = match list[i] {
                    "dock" | "floating" => BarLayout::FloatingDock,
                    "full" => BarLayout::FullBar,
                    _ => BarLayout::SplitIslands,
                };
            }
            "--glass" if i + 1 < list.len() => {
                i += 1;
                let style = match list[i] {
                    "frozen" => GlassStyle::FrozenGlass,
                    "prism" => GlassStyle::CrystalPrism,
                    "smoked" => GlassStyle::SmokedGlass,
                    _ => GlassStyle::LiquidGlass,
                };
                cfg.select_glass_style(style);
            }
            "--theme" if i + 1 < list.len() => {
                i += 1;
                cfg.theme = match list[i] {
                    "midnight" => BarTheme::MidnightFrost,
                    "emerald" => BarTheme::EmeraldCarbon,
                    "daylight" | "light" => BarTheme::DaylightGlass,
                    _ => BarTheme::ObsidianGlass,
                };
            }
            _ => {}
        }
        i += 1;
    }
    cfg
}

fn parse_initial_config() -> ReplacementTaskbarConfig {
    let args: Vec<String> = std::env::args().skip(1).collect();
    parse_config_from_args(args.iter().map(String::as_str))
}

fn main() {
    if std::env::args().any(|a| a == "--restore") {
        shell::restore_native_taskbar_now();
        println!("Restored native Windows taskbar and screen work area.");
        return;
    }

    let Some(_single_instance) = SingleInstanceGuard::acquire("Local\\KansoDaemonSingleInstance") else {
        return;
    };

    // Invariant #2: Initialize Per-Monitor V2 DPI before querying monitor geometry or cursor coords.
    shell::init_dpi_awareness();
    shell::install_emergency_restore_hooks();

    let mut cfg = parse_initial_config();
    let mut notch_cfg = NotchConfig::default();
    if std::env::args().any(|a| a == "--no-notch") {
        notch_cfg.enabled = false;
    }
    let open_studio_now = std::env::args().any(|a| a == "--settings");
    let monitor = shell::primary_monitor_geometry();

    let shared_config = Arc::new(Mutex::new(cfg.clone()));
    let shared_notch_config = Arc::new(Mutex::new(notch_cfg.clone()));
    let shared_order = Arc::new(Mutex::new(load_custom_order()));
    let shared_entries = Arc::new(Mutex::new(Vec::<TaskbarEntry>::new()));
    let hotkeys_enabled = Arc::new(AtomicBool::new(cfg.enable_win_number_shortcuts));
    let notch_hotkey_enabled = Arc::new(AtomicBool::new(
        notch_cfg.enabled && notch_cfg.enable_win_a_shortcut && cfg.position != BarPosition::Top,
    ));
    let notch_media_enabled = Arc::new(AtomicBool::new(
        notch_cfg.enabled && notch_cfg.show_media && cfg.position != BarPosition::Top,
    ));
    let notch_glass_visible = Arc::new(AtomicBool::new(false));
    let auto_hide_revealed = Arc::new(AtomicBool::new(!cfg.auto_hide));
    let hold_open_count = Arc::new(AtomicUsize::new(0));
    let running = Arc::new(AtomicBool::new(true));
    let backdrop_gen = Arc::new(AtomicU64::new(0));
    let shared_backdrop = Arc::new(Mutex::new(BackdropFrame {
        generation: 0,
        width: 0,
        height: 0,
        bgra: Vec::new(),
    }));
    let notch_backdrop_gen = Arc::new(AtomicU64::new(0));
    let shared_notch_backdrop = Arc::new(Mutex::new(BackdropFrame {
        generation: 0,
        width: 0,
        height: 0,
        bgra: Vec::new(),
    }));

    // Hide the native Windows taskbar BEFORE capturing the initial clean desktop strip so
    // `--show-in-screenshots` never freezes an image of `Shell_TrayWnd` behind our glass.
    sync_shell_visibility_and_work_area(&cfg);
    if cfg.hide_native_taskbar {
        std::thread::sleep(Duration::from_millis(40));
    }
    {
        let mut init_cap = DesktopStripCapturer::new();
        let mut scratch = Vec::new();
        let _ = capture_strip_into(
            &mut init_cap,
            &cfg,
            monitor,
            &shared_backdrop,
            &mut scratch,
            &backdrop_gen,
        );
    }

    let (x_px, y_px, w_px, h_px, mut canvas_w_pt, mut canvas_h_pt) =
        compute_overlay_bounds_px(&cfg, monitor);
    let mut last_overlay_bounds = (
        x_px,
        y_px,
        w_px,
        h_px,
        (monitor.scale * 100.0).round() as i32,
    );

    let mut window = match OverlayWindow::new(
        "Kanso Taskbar",
        x_px,
        y_px,
        w_px,
        h_px,
        monitor.scale,
        cfg.hide_in_screenshots,
    ) {
        Ok(w) => w,
        Err(_) => {
            shell::restore_native_taskbar_now();
            return;
        }
    };

    let mut renderer = match D2dOverlayRenderer::new(
        window.hwnd(),
        w_px as u32,
        h_px as u32,
        monitor.scale,
    ) {
        Ok(r) => r,
        Err(_) => {
            shell::restore_native_taskbar_now();
            return;
        }
    };

    let entries_for_hook = shared_entries.clone();
    hotkeys::start_win_number_hook(hotkeys_enabled.clone(), move |hk| {
        let act = entries_for_hook.lock().ok().and_then(|list| {
            list.get(hk.slot_index)
                .map(|entry| resolve_entry_activation(entry, hk.new_instance))
        });
        if let Some(a) = act {
            execute_resolved_action(a);
        }
    });

    let shell_sync = ShellSyncWorker::spawn(running.clone());
    let (tx, rx) = mpsc::channel::<WorkerMsg>();
    let (media_cmd_tx, media_cmd_rx) = mpsc::channel::<MediaCommand>();
    let hwnd_raw = window.hwnd_raw();
    let mut notch = NotchHost::new(&notch_cfg, &cfg, monitor);

    let mut excluded_hwnds = vec![hwnd_raw];
    if let Some(ref n) = notch {
        excluded_hwnds.push(n.window.hwnd_raw());
    }

    let notch_tx = tx.clone();
    hotkeys::set_notch_toggle_handler(notch_hotkey_enabled.clone(), move || {
        let _ = notch_tx.send(WorkerMsg::ToggleNotch);
        OverlayWindow::post_wake(hwnd_raw);
    });

    spawn_desktop_poller(
        hwnd_raw,
        excluded_hwnds,
        tx.clone(),
        shared_config.clone(),
        shared_order.clone(),
        shared_entries.clone(),
        running.clone(),
    );
    spawn_media_worker(
        hwnd_raw,
        tx.clone(),
        media_cmd_rx,
        notch_media_enabled.clone(),
        running.clone(),
    );
    spawn_backdrop_capturer(
        hwnd_raw,
        shared_config.clone(),
        shared_notch_config.clone(),
        auto_hide_revealed.clone(),
        notch_glass_visible.clone(),
        shared_backdrop.clone(),
        backdrop_gen.clone(),
        shared_notch_backdrop.clone(),
        notch_backdrop_gen.clone(),
        running.clone(),
    );
    spawn_auto_hide_monitor(
        hwnd_raw,
        tx,
        shared_config.clone(),
        shared_notch_config.clone(),
        auto_hide_revealed.clone(),
        hold_open_count.clone(),
        shared_backdrop.clone(),
        backdrop_gen.clone(),
        running.clone(),
    );

    let mut entries: Vec<TaskbarEntry> = Vec::new();
    let mut telemetry = SystemMetricsSnapshot::deterministic_default();
    let mut media_info = MediaTrackInfo::default();
    let mut fullscreen_active = false;
    let mut bar_input = TaskbarInteractionState::default();
    let mut bar_visible = !cfg.auto_hide;
    // Start at 0.0 so the taskbar smoothly springs out from the screen edge on startup & auto-hide.
    let mut reveal_spring = Spring::snappy(0.0);
    reveal_spring.set_target(if bar_visible { 1.0 } else { 0.0 });
    let loop_started = Instant::now();
    let mut last_frame_time = loop_started;
    let mut uploaded_backdrop_gen = 0u64;
    let mut uploaded_notch_backdrop_gen = 0u64;
    let mut dirty = true;
    let mut animating = reveal_spring.is_animating();
    let mut notch_animating = false;
    let mut studio: Option<StudioHost> = if open_studio_now {
        StudioHost::open(&cfg, monitor)
    } else {
        None
    };
    let mut monitor_info = format!(
        "{} × {} @ {:.0}%",
        monitor.width_px,
        monitor.height_px,
        monitor.scale * 100.0
    );
    let mut last_layout = compute_layout_with_measure(
        &bar_view::build_taskbar_tree(&cfg, &entries, &telemetry, None, None, true, canvas_w_pt, canvas_h_pt),
        canvas_w_pt,
        canvas_h_pt,
        |s, st| renderer.measure_text(s, st),
    );

    'main_loop: loop {
        // Block in the OS kernel at 0% idle CPU when settled; wake immediately on any input,
        // shell event, or worker `WM_KANSO_WAKE`. Use 6 ms pacing only while spring-animating.
        // Invariant #7: check sibling Studio & Notch HWNDs before blocking in wait_for_events.
        let studio_needs_pump = studio
            .as_ref()
            .is_some_and(|s| s.dirty || s.window.has_events());
        let notch_needs_pump = notch
            .as_ref()
            .is_some_and(|n| n.dirty || n.window.has_events());
        let notch_needs_timer = notch.as_ref().is_some_and(|n| {
            n.input.hovered_surface
                || n.controller.mode() == NotchMode::Expanded
                || (notch_cfg.enabled
                    && notch_cfg.show_media
                    && media_info.is_playing
                    && n.controller.mode() != NotchMode::Hidden
                    && n.controller.mode() != NotchMode::MinimalIndicator)
        });
        let events = if dirty || studio_needs_pump || notch_needs_pump {
            window.poll_events()
        } else {
            let timeout = if animating || notch_animating {
                Some(6)
            } else if notch_needs_timer {
                Some(33)
            } else {
                None
            };
            window.wait_for_events(timeout)
        };

        let now = Instant::now();
        let dt_sec = now.duration_since(last_frame_time).as_secs_f32();
        last_frame_time = now;

        while let Ok(msg) = rx.try_recv() {
            match msg {
                WorkerMsg::EntriesUpdated(next) => {
                    if !bar_input.is_dragging() {
                        entries = next;
                        dirty = true;
                    }
                }
                WorkerMsg::IconReady { key, rgba } => {
                    if !renderer.has_icon(&key) {
                        renderer.upload_icon_rgba(key, ICON_EXPORT_SIZE, &rgba);
                        dirty = true;
                    }
                }
                WorkerMsg::TelemetryUpdated(snap) => {
                    telemetry = snap;
                    dirty = true;
                    if let Some(ref mut n) = notch {
                        n.dirty = true;
                    }
                }
                WorkerMsg::MediaUpdated(next_media) => {
                    media_info = next_media;
                    if let Some(ref mut n) = notch {
                        n.dirty = true;
                    }
                }
                WorkerMsg::FullscreenChanged(fs) => {
                    fullscreen_active = fs;
                    if let Some(ref mut n) = notch {
                        n.dirty = true;
                    }
                }
                WorkerMsg::ToggleNotch => {
                    if notch_cfg.enabled
                        && cfg.position != BarPosition::Top
                        && let Some(ref mut n) = notch
                    {
                        n.controller.toggle_pinned();
                        n.dirty = true;
                    }
                }
                WorkerMsg::AutoHideChanged(revealed) => {
                    if bar_visible != revealed {
                        bar_visible = revealed;
                        reveal_spring.set_target(if bar_visible { 1.0 } else { 0.0 });
                        if !bar_visible {
                            bar_input.hovered_id = None;
                        }
                        dirty = true;
                    }
                }
            }
        }

        // Upload new backdrop pixels into D3D11 if generation advanced.
        if let Ok(bd) = shared_backdrop.lock()
            && bd.generation != uploaded_backdrop_gen
            && bd.width > 0
            && bd.height > 0
        {
            renderer.upload_backdrop_bgra(bd.width, bd.height, &bd.bgra);
            uploaded_backdrop_gen = bd.generation;
            dirty = true;
        }
        if let Some(ref mut n) = notch
            && let Ok(nbd) = shared_notch_backdrop.lock()
            && nbd.generation != uploaded_notch_backdrop_gen
            && nbd.width > 0
            && nbd.height > 0
        {
            n.renderer
                .upload_backdrop_bgra(nbd.width, nbd.height, &nbd.bgra);
            uploaded_notch_backdrop_gen = nbd.generation;
            n.dirty = true;
        }

        for ev in events {
            match ev {
                OverlayEvent::Quit => break 'main_loop,
                OverlayEvent::Wake => {}
                OverlayEvent::CaptureLost => {
                    let cmds = bar_input.handle_capture_lost();
                    apply_bar_commands(
                        &cmds,
                        &cfg,
                        &entries,
                        &shared_order,
                        &shared_entries,
                        &hold_open_count,
                        &mut studio,
                        &mut dirty,
                    );
                }
                OverlayEvent::DisplayChanged => {
                    reposition_overlay_and_recapture(
                        &cfg,
                        &window,
                        &mut renderer,
                        &shared_backdrop,
                        &backdrop_gen,
                        &mut uploaded_backdrop_gen,
                        &mut canvas_w_pt,
                        &mut canvas_h_pt,
                        &mut last_overlay_bounds,
                        bar_visible,
                    );
                    let m = shell::primary_monitor_geometry();
                    monitor_info = format!("{} × {} @ {:.0}%", m.width_px, m.height_px, m.scale * 100.0);
                    if let Some(ref mut n) = notch {
                        n.reposition(&notch_cfg, &cfg, m);
                    }
                    if let Some(ref mut st) = studio {
                        st.dirty = true;
                    }
                    shell_sync.request(&cfg, true);
                    dirty = true;
                }
                OverlayEvent::TaskbarCreated => {
                    window.reinstall_tray_icon();
                    shell_sync.request(&cfg, true);
                    dirty = true;
                }
                OverlayEvent::MouseLeave => {
                    let cmds = bar_input.handle_mouse_leave();
                    apply_bar_commands(
                        &cmds,
                        &cfg,
                        &entries,
                        &shared_order,
                        &shared_entries,
                        &hold_open_count,
                        &mut studio,
                        &mut dirty,
                    );
                }
                OverlayEvent::MouseMove { x_pt, y_pt } => {
                    let cmds = if let Ok(mut order) = shared_order.lock() {
                        bar_input.handle_mouse_move(
                            x_pt,
                            y_pt,
                            &cfg,
                            &last_layout,
                            &mut entries,
                            &mut order,
                        )
                    } else {
                        Vec::new()
                    };
                    apply_bar_commands(
                        &cmds,
                        &cfg,
                        &entries,
                        &shared_order,
                        &shared_entries,
                        &hold_open_count,
                        &mut studio,
                        &mut dirty,
                    );
                }
                OverlayEvent::LeftDown { x_pt, y_pt } => {
                    let cmds = bar_input.handle_left_down(x_pt, y_pt, &last_layout, &entries);
                    apply_bar_commands(
                        &cmds,
                        &cfg,
                        &entries,
                        &shared_order,
                        &shared_entries,
                        &hold_open_count,
                        &mut studio,
                        &mut dirty,
                    );
                }
                OverlayEvent::LeftUp { x_pt, y_pt } => {
                    let cmds = bar_input.handle_left_up(x_pt, y_pt, &last_layout, &entries);
                    apply_bar_commands(
                        &cmds,
                        &cfg,
                        &entries,
                        &shared_order,
                        &shared_entries,
                        &hold_open_count,
                        &mut studio,
                        &mut dirty,
                    );
                }
                OverlayEvent::RightClick {
                    x_pt,
                    y_pt,
                    screen_x,
                    screen_y,
                } => {
                    // Right-clicking a dock icon opens its per-app menu; settings live exclusively in Kanso Studio.
                    let picked_entry = last_layout
                        .hit_test(x_pt, y_pt)
                        .and_then(|h| h.id.strip_prefix("entry:"))
                        .and_then(|id| entries.iter().enumerate().find(|(_, e)| e.id == id))
                        .map(|(idx, e)| (idx, e.clone()));

                    if let Some((idx, entry)) = picked_entry {
                        hold_open_count.fetch_add(1, Ordering::AcqRel);
                        let menu = build_entry_context_menu(&entry, idx, entries.len().min(15));
                        let picked = window.show_popup_menu(&menu, screen_x, screen_y);
                        hold_open_count.fetch_sub(1, Ordering::AcqRel);
                        let hwnd = entry.windows.first().map(|w| w.hwnd);
                        match picked {
                            Some(CMD_ENTRY_FOCUS) => {
                                if let Some(h) = hwnd {
                                    actions::focus_or_toggle_window(h);
                                }
                            }
                            Some(CMD_ENTRY_MINIMIZE) => {
                                if let Some(h) = hwnd {
                                    actions::minimize_window(h);
                                }
                            }
                            Some(CMD_ENTRY_CLOSE) => {
                                if let Some(h) = hwnd {
                                    actions::close_window(h);
                                }
                            }
                            Some(CMD_ENTRY_LAUNCH) => {
                                if let Some(ref p) = entry.launch_path {
                                    actions::launch_shortcut(p);
                                }
                            }
                            Some(CMD_ENTRY_MOVE_LEFT) => {
                                if let Some(pos) = entries.iter().position(|e| e.id == entry.id)
                                    && pos > 0
                                    && let Ok(mut order) = shared_order.lock()
                                    && reorder_entry(&mut entries, &mut order, pos, pos - 1)
                                {
                                    save_custom_order(&order);
                                    if let Ok(mut guard) = shared_entries.lock() {
                                        *guard = entries.clone();
                                    }
                                    dirty = true;
                                }
                            }
                            Some(CMD_ENTRY_MOVE_RIGHT) => {
                                if let Some(pos) = entries.iter().position(|e| e.id == entry.id)
                                    && pos + 1 < entries.len()
                                    && let Ok(mut order) = shared_order.lock()
                                    && reorder_entry(&mut entries, &mut order, pos, pos + 1)
                                {
                                    save_custom_order(&order);
                                    if let Ok(mut guard) = shared_entries.lock() {
                                        *guard = entries.clone();
                                    }
                                    dirty = true;
                                }
                            }
                            _ => {}
                        }
                    }
                }
                OverlayEvent::TrayRightClick { screen_x, screen_y } => {
                    let menu = build_tray_context_menu();
                    match window.show_popup_menu(&menu, screen_x, screen_y) {
                        Some(CMD_TRAY_OPEN_STUDIO) => {
                            if let Some(ref st) = studio {
                                st.window.focus();
                            } else {
                                studio = StudioHost::open(&cfg, shell::primary_monitor_geometry());
                            }
                        }
                        Some(CMD_TRAY_RESTORE_QUIT) => break 'main_loop,
                        _ => {}
                    }
                }
                OverlayEvent::TrayLeftClick => {
                    if let Some(ref st) = studio {
                        st.window.focus();
                    } else {
                        studio = StudioHost::open(&cfg, shell::primary_monitor_geometry());
                    }
                }
            }
        }

        // Process Kanso Notch overlay events using pure-Rust NotchInteractionState.
        let mut open_studio_from_notch = false;
        if let Some(ref mut n) = notch {
            let notch_events = n.window.take_events();
            for nev in notch_events {
                match nev {
                    OverlayEvent::MouseMove { x_pt, y_pt } => {
                        if n.input.handle_mouse_move(x_pt, y_pt, &n.last_layout) {
                            n.dirty = true;
                        }
                    }
                    OverlayEvent::MouseLeave => {
                        if n.input.handle_mouse_leave() {
                            n.dirty = true;
                        }
                    }
                    OverlayEvent::CaptureLost => {
                        let _ = n.input.handle_capture_lost();
                    }
                    OverlayEvent::LeftDown { x_pt, y_pt } => {
                        n.input.handle_left_down(x_pt, y_pt, &n.last_layout);
                    }
                    OverlayEvent::LeftUp { x_pt, y_pt } => {
                        if let Some(cmd) = n.input.handle_left_up(x_pt, y_pt, &n.last_layout) {
                            match cmd {
                                NotchCommand::MediaTogglePlayPause => {
                                    let _ = media_cmd_tx.send(MediaCommand::TogglePlayPause);
                                }
                                NotchCommand::MediaNext => {
                                    let _ = media_cmd_tx.send(MediaCommand::Next);
                                }
                                NotchCommand::MediaPrev => {
                                    let _ = media_cmd_tx.send(MediaCommand::Prev);
                                }
                                NotchCommand::ToggleMute => actions::toggle_volume_mute(),
                                NotchCommand::OpenStudioNotchTab => {
                                    open_studio_from_notch = true;
                                }
                                NotchCommand::TogglePinned => {
                                    n.controller.toggle_pinned();
                                    n.dirty = true;
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        if open_studio_from_notch {
            if let Some(ref mut st) = studio {
                st.state.active_tab = StudioTab::Notch;
                st.dirty = true;
                st.window.focus();
            } else if let Some(mut st) = StudioHost::open(&cfg, shell::primary_monitor_geometry()) {
                st.state.active_tab = StudioTab::Notch;
                st.dirty = true;
                studio = Some(st);
            }
        }

        // Process dedicated Kanso Studio window events (and drop Studio to 0 MB when closed).
        let mut close_studio_now = false;
        let mut quit_from_studio = false;
        if let Some(ref mut st) = studio {
            let studio_events = st.window.take_events();
            for sev in studio_events {
                match sev {
                    AppWindowEvent::CloseRequested => {
                        close_studio_now = true;
                    }
                    AppWindowEvent::Resized { width_px, height_px } => {
                        st.width_pt = (width_px as f32 / st.scale).max(640.0);
                        st.height_pt = (height_px as f32 / st.scale).max(480.0);
                        let _ = st.renderer.resize(width_px, height_px, st.scale);
                        st.dirty = true;
                    }
                    AppWindowEvent::DpiChanged { scale } => {
                        st.scale = scale;
                        let (w_px, h_px) = st.window.client_size_px();
                        st.width_pt = (w_px as f32 / scale).max(640.0);
                        st.height_pt = (h_px as f32 / scale).max(480.0);
                        let _ = st.renderer.resize(w_px, h_px, scale);
                        st.dirty = true;
                    }
                    AppWindowEvent::MouseLeave => {
                        if st.state.handle_mouse_leave() {
                            st.dirty = true;
                        }
                    }
                    AppWindowEvent::CaptureLost => {
                        let _ = st.state.handle_capture_lost();
                    }
                    AppWindowEvent::MouseMove { x_pt, y_pt } => {
                        let (act_opt, st_dirty) = st.state.handle_mouse_move(
                            x_pt,
                            y_pt,
                            &mut cfg,
                            &mut notch_cfg,
                            &st.last_layout,
                        );
                        if st_dirty {
                            st.dirty = true;
                        }
                        if let Some(act) = act_opt {
                            apply_studio_side_effects(
                                &act,
                                &cfg,
                                &notch_cfg,
                                &window,
                                &mut renderer,
                                notch.as_mut(),
                                &shell_sync,
                                &shared_config,
                                &shared_notch_config,
                                &shared_order,
                                &shared_backdrop,
                                &backdrop_gen,
                                &mut uploaded_backdrop_gen,
                                &hotkeys_enabled,
                                &notch_hotkey_enabled,
                                &notch_media_enabled,
                                &auto_hide_revealed,
                                &mut bar_visible,
                                &mut canvas_w_pt,
                                &mut canvas_h_pt,
                                &mut last_overlay_bounds,
                                st,
                                &mut dirty,
                                &mut close_studio_now,
                                &mut quit_from_studio,
                            );
                        }
                    }
                    AppWindowEvent::LeftDown { x_pt, y_pt } => {
                        let (act_opt, st_dirty) = st.state.handle_left_down(
                            x_pt,
                            y_pt,
                            &mut cfg,
                            &mut notch_cfg,
                            &st.last_layout,
                        );
                        if st_dirty {
                            st.dirty = true;
                        }
                        if let Some(act) = act_opt {
                            apply_studio_side_effects(
                                &act,
                                &cfg,
                                &notch_cfg,
                                &window,
                                &mut renderer,
                                notch.as_mut(),
                                &shell_sync,
                                &shared_config,
                                &shared_notch_config,
                                &shared_order,
                                &shared_backdrop,
                                &backdrop_gen,
                                &mut uploaded_backdrop_gen,
                                &hotkeys_enabled,
                                &notch_hotkey_enabled,
                                &notch_media_enabled,
                                &auto_hide_revealed,
                                &mut bar_visible,
                                &mut canvas_w_pt,
                                &mut canvas_h_pt,
                                &mut last_overlay_bounds,
                                st,
                                &mut dirty,
                                &mut close_studio_now,
                                &mut quit_from_studio,
                            );
                        }
                    }
                    AppWindowEvent::LeftUp { x_pt, y_pt } => {
                        let (act_opt, st_dirty) = st.state.handle_left_up(
                            x_pt,
                            y_pt,
                            &mut cfg,
                            &mut notch_cfg,
                            &st.last_layout,
                        );
                        if st_dirty {
                            st.dirty = true;
                        }
                        if let Some(act) = act_opt {
                            apply_studio_side_effects(
                                &act,
                                &cfg,
                                &notch_cfg,
                                &window,
                                &mut renderer,
                                notch.as_mut(),
                                &shell_sync,
                                &shared_config,
                                &shared_notch_config,
                                &shared_order,
                                &shared_backdrop,
                                &backdrop_gen,
                                &mut uploaded_backdrop_gen,
                                &hotkeys_enabled,
                                &notch_hotkey_enabled,
                                &notch_media_enabled,
                                &auto_hide_revealed,
                                &mut bar_visible,
                                &mut canvas_w_pt,
                                &mut canvas_h_pt,
                                &mut last_overlay_bounds,
                                st,
                                &mut dirty,
                                &mut close_studio_now,
                                &mut quit_from_studio,
                            );
                        }
                    }
                }
            }
            if !close_studio_now && !quit_from_studio {
                st.render_if_dirty(&cfg, &notch_cfg, &monitor_info);
            }
        }
        if quit_from_studio {
            break 'main_loop;
        }
        if close_studio_now {
            studio = None;
        }

        let now_ms = loop_started.elapsed().as_millis() as u64;
        notch_animating = if let Some(ref mut n) = notch {
            n.step_and_render(
                &notch_cfg,
                &cfg,
                &media_info,
                &telemetry,
                fullscreen_active,
                &notch_glass_visible,
                dt_sec,
                now_ms,
            )
        } else {
            false
        };

        reveal_spring.set_target(if bar_visible { 1.0 } else { 0.0 });
        animating = reveal_spring.step(dt_sec);
        if animating {
            dirty = true;
        }

        if dirty {
            let progress = reveal_spring.value;
            let visible_for_draw = progress > 0.005 || bar_visible;
            if !visible_for_draw {
                window.set_interactive_regions(Vec::new(), &[], false);
                window.set_visible(false);
                dirty = false;
                continue;
            }
            window.set_visible(true);

            let drag_id = bar_input.active_drag_entry_id();
            let tree = bar_view::build_taskbar_tree(
                &cfg,
                &entries,
                &telemetry,
                bar_input.hovered_id.as_deref(),
                drag_id,
                visible_for_draw,
                canvas_w_pt,
                canvas_h_pt,
            );
            last_layout = compute_layout_with_measure(
                &tree,
                canvas_w_pt,
                canvas_h_pt,
                |s, st| renderer.measure_text(s, st),
            );

            let slide_dist = canvas_h_pt + 14.0;
            let y_offset_pt = match cfg.position {
                BarPosition::Bottom => (1.0 - progress) * slide_dist,
                BarPosition::Top => -(1.0 - progress) * slide_dist,
            };

            if progress >= 0.85 {
                let region_rects = bar_view::compute_window_region_rects(
                    &last_layout,
                    y_offset_pt,
                    canvas_w_pt,
                    canvas_h_pt,
                );
                window.set_interactive_regions(
                    last_layout.interactive_rects.clone(),
                    &region_rects,
                    true,
                );
            } else {
                // While sliding in/out, stay 100% click-through and unclipped so animation is smooth.
                window.set_interactive_regions(Vec::new(), &[], false);
            }

            let global_opacity = (progress * 1.15).clamp(0.0, 1.0);
            let _ = renderer.render_with_transform(
                &last_layout.commands,
                canvas_w_pt,
                canvas_h_pt,
                y_offset_pt,
                global_opacity,
            );
            dirty = false;
        }
    }

    running.store(false, Ordering::Release);
    shell_sync.wake_for_exit();
    // Invariant #4: unhook keyboard hook strictly on process exit, then restore native taskbar.
    hotkeys::stop_win_number_hook();
    shell::restore_native_taskbar_now();
}

#[allow(clippy::too_many_arguments)]
fn apply_bar_commands(
    cmds: &[TaskbarCommand],
    cfg: &ReplacementTaskbarConfig,
    entries: &[TaskbarEntry],
    shared_order: &Arc<Mutex<Vec<String>>>,
    shared_entries: &Arc<Mutex<Vec<TaskbarEntry>>>,
    hold_open_count: &Arc<AtomicUsize>,
    studio: &mut Option<StudioHost>,
    dirty: &mut bool,
) {
    for cmd in cmds {
        match cmd {
            TaskbarCommand::HoldOpenInc => {
                hold_open_count.fetch_add(1, Ordering::AcqRel);
            }
            TaskbarCommand::HoldOpenDec => {
                hold_open_count.fetch_sub(1, Ordering::AcqRel);
            }
            TaskbarCommand::MarkDirty => {
                *dirty = true;
            }
            TaskbarCommand::SyncSharedEntries => {
                if let Ok(mut guard) = shared_entries.lock() {
                    *guard = entries.to_vec();
                }
            }
            TaskbarCommand::SaveCustomOrder => {
                if let Ok(order) = shared_order.lock() {
                    save_custom_order(&order);
                }
            }
            TaskbarCommand::ActivateEntry(action) => {
                execute_resolved_action(action.clone());
            }
            TaskbarCommand::OpenStartMenu => actions::open_start_menu(),
            TaskbarCommand::OpenSearch => actions::open_search(),
            TaskbarCommand::OpenTaskView => actions::open_task_view(),
            TaskbarCommand::OpenQuickSettings => actions::open_quick_settings(),
            TaskbarCommand::OpenNotifications => actions::open_notifications(),
            TaskbarCommand::OpenOrFocusStudio => {
                if let Some(st) = studio.as_ref() {
                    st.window.focus();
                } else {
                    *studio = StudioHost::open(cfg, shell::primary_monitor_geometry());
                }
            }
            TaskbarCommand::ShowDesktop => actions::show_desktop(),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn reposition_overlay_and_recapture(
    cfg: &ReplacementTaskbarConfig,
    window: &OverlayWindow,
    renderer: &mut D2dOverlayRenderer,
    shared_backdrop: &Arc<Mutex<BackdropFrame>>,
    backdrop_gen: &AtomicU64,
    uploaded_backdrop_gen: &mut u64,
    canvas_w_pt: &mut f32,
    canvas_h_pt: &mut f32,
    last_overlay_bounds: &mut (i32, i32, i32, i32, i32),
    bar_visible: bool,
) {
    let monitor = shell::primary_monitor_geometry();
    let (x, y, w, h, cw, ch) = compute_overlay_bounds_px(cfg, monitor);
    let scale_i = (monitor.scale * 100.0).round() as i32;
    let next_bounds = (x, y, w, h, scale_i);
    if next_bounds == *last_overlay_bounds {
        return;
    }
    let (_, _, prev_w, prev_h, prev_scale_i) = *last_overlay_bounds;
    let size_or_scale_changed = (w, h, scale_i) != (prev_w, prev_h, prev_scale_i);
    *last_overlay_bounds = next_bounds;
    *canvas_w_pt = cw;
    *canvas_h_pt = ch;

    if !cfg.hide_in_screenshots {
        // Hide overlay briefly before recapturing the new edge strip so it never captures itself.
        window.set_visible(false);
        std::thread::sleep(Duration::from_millis(25));
        let mut cap = DesktopStripCapturer::new();
        let mut scratch = Vec::new();
        if capture_strip_into(&mut cap, cfg, monitor, shared_backdrop, &mut scratch, backdrop_gen)
            && let Ok(bd) = shared_backdrop.lock()
            && bd.width > 0
            && bd.height > 0
        {
            renderer.upload_backdrop_bgra(bd.width, bd.height, &bd.bgra);
            *uploaded_backdrop_gen = bd.generation;
        }
        window.set_visible(bar_visible);
    }

    window.set_bounds(x, y, w, h, monitor.scale);
    if size_or_scale_changed {
        let _ = renderer.resize(w as u32, h as u32, monitor.scale);
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_studio_side_effects(
    act: &studio_view::StudioAction,
    cfg: &ReplacementTaskbarConfig,
    notch_cfg: &NotchConfig,
    window: &OverlayWindow,
    renderer: &mut D2dOverlayRenderer,
    mut notch: Option<&mut NotchHost>,
    shell_sync: &ShellSyncWorker,
    shared_config: &Arc<Mutex<ReplacementTaskbarConfig>>,
    shared_notch_config: &Arc<Mutex<NotchConfig>>,
    shared_order: &Arc<Mutex<Vec<String>>>,
    shared_backdrop: &Arc<Mutex<BackdropFrame>>,
    backdrop_gen: &AtomicU64,
    uploaded_backdrop_gen: &mut u64,
    hotkeys_enabled: &Arc<AtomicBool>,
    notch_hotkey_enabled: &Arc<AtomicBool>,
    notch_media_enabled: &Arc<AtomicBool>,
    auto_hide_revealed: &Arc<AtomicBool>,
    bar_visible: &mut bool,
    canvas_w_pt: &mut f32,
    canvas_h_pt: &mut f32,
    last_overlay_bounds: &mut (i32, i32, i32, i32, i32),
    studio: &mut StudioHost,
    bar_dirty: &mut bool,
    close_studio_now: &mut bool,
    quit_from_studio: &mut bool,
) {
    if let Some(ref msg) = act.status_message {
        studio.state.status_line = msg.clone();
    }
    if act.restore_and_quit {
        *quit_from_studio = true;
        return;
    }
    if act.close_studio {
        *close_studio_now = true;
        return;
    }
    if act.reset_order
        && let Ok(mut order) = shared_order.lock()
    {
        order.clear();
        save_custom_order(&order);
        *bar_dirty = true;
    }
    if act.tab_changed || act.config_changed || act.notch_changed || act.reset_order {
        studio.dirty = true;
    }
    if act.notch_changed || act.reposition {
        let notch_active = notch_cfg.enabled && cfg.position != BarPosition::Top;
        notch_hotkey_enabled.store(
            notch_active && notch_cfg.enable_win_a_shortcut,
            Ordering::Release,
        );
        notch_media_enabled.store(notch_active && notch_cfg.show_media, Ordering::Release);
        if let Ok(mut guard) = shared_notch_config.lock() {
            *guard = notch_cfg.clone();
        }
        if let Some(ref mut n) = notch {
            let mon = shell::primary_monitor_geometry();
            if !notch_active {
                n.controller.collapse();
            }
            n.reposition(notch_cfg, cfg, mon);
            if notch_active && notch_cfg.surface == NotchSurface::LiquidGlass {
                n.capture_backdrop_if_glass(notch_cfg, cfg, mon);
            }
            n.dirty = true;
        }
    }
    if !act.config_changed {
        return;
    }
    if let Ok(mut guard) = shared_config.lock() {
        *guard = cfg.clone();
    }
    if !cfg.auto_hide {
        *bar_visible = true;
        auto_hide_revealed.store(true, Ordering::Release);
    }
    if act.screenshots_changed {
        window.set_exclude_from_capture(cfg.hide_in_screenshots);
        if let Some(ref mut n) = notch {
            n.window.set_exclude_from_capture(cfg.hide_in_screenshots);
        }
    }
    if act.hotkeys_changed {
        hotkeys_enabled.store(cfg.enable_win_number_shortcuts, Ordering::Release);
    }
    if act.theme_changed {
        studio
            .window
            .set_dark_titlebar(cfg.theme != BarTheme::DaylightGlass);
        if let Some(ref mut n) = notch {
            n.dirty = true;
        }
    }
    if act.sync_shell {
        shell_sync.request(cfg, false);
    }
    if act.reposition {
        reposition_overlay_and_recapture(
            cfg,
            window,
            renderer,
            shared_backdrop,
            backdrop_gen,
            uploaded_backdrop_gen,
            canvas_w_pt,
            canvas_h_pt,
            last_overlay_bounds,
            *bar_visible,
        );
    }
    *bar_dirty = true;
}

#[cfg(test)]
mod tests {
    use super::*;
    use kanso_taskbar::sample_taskbar_entries;

    #[test]
    fn parse_config_from_args_handles_all_cli_flags_and_trailing_incomplete_flags() {
        let cfg = parse_config_from_args([
            "--auto-hide",
            "--show-in-screenshots",
            "--top",
            "--layout",
            "dock",
            "--glass",
            "prism",
            "--theme",
            "daylight",
        ]);
        assert!(cfg.auto_hide);
        assert!(!cfg.hide_in_screenshots);
        assert_eq!(cfg.position, BarPosition::Top);
        assert_eq!(cfg.layout, BarLayout::FloatingDock);
        assert_eq!(cfg.glass_style, GlassStyle::CrystalPrism);
        assert_eq!(cfg.theme, BarTheme::DaylightGlass);

        // Trailing flag without value and unknown flags must not panic
        let fallback = parse_config_from_args([
            "--unknown-flag",
            "--layout",
            "full",
            "--theme",
            "midnight",
            "--glass",
        ]);
        assert_eq!(fallback.layout, BarLayout::FullBar);
        assert_eq!(fallback.theme, BarTheme::MidnightFrost);
        assert_eq!(fallback.glass_style, GlassStyle::LiquidGlass);
    }

    #[test]
    fn compute_overlay_bounds_px_respects_edges_dpi_and_multi_monitor_offsets() {
        let mut cfg = ReplacementTaskbarConfig::default();
        let mon = MonitorGeometry {
            left_px: -1920,
            top_px: 120,
            width_pt: 1280.0,
            height_pt: 720.0,
            scale: 1.5,
            width_px: 1920,
            height_px: 1080,
        };

        cfg.position = BarPosition::Bottom;
        let (x_b, y_b, w_b, h_b, cw_b, ch_b) = compute_overlay_bounds_px(&cfg, mon);
        assert_eq!(x_b, -1920);
        assert_eq!(w_b, 1920);
        assert_eq!(y_b + h_b, mon.top_px + mon.height_px);
        assert!((cw_b - 1280.0).abs() < 1e-4);
        assert!((ch_b - cfg.canvas_height_pt().ceil()).abs() < 1e-4);

        cfg.position = BarPosition::Top;
        let (x_t, y_t, w_t, h_t, _, _) = compute_overlay_bounds_px(&cfg, mon);
        assert_eq!(x_t, -1920);
        assert_eq!(y_t, 120);
        assert_eq!(w_t, 1920);
        assert_eq!(h_t, h_b);
    }

    #[test]
    fn context_menu_builders_and_entry_signature_cover_all_states() {
        let tray = build_tray_context_menu();
        assert!(tray.iter().any(|item| matches!(item, MenuItem::Action { id, .. } if *id == CMD_TRAY_OPEN_STUDIO)));
        assert!(tray.iter().any(|item| matches!(item, MenuItem::Action { id, .. } if *id == CMD_TRAY_RESTORE_QUIT)));

        let mut entries = sample_taskbar_entries();
        assert!(entries.len() >= 3);

        // Middle running entry has Focus, Minimize, optional Launch, Close, Move Left & Move Right
        let mid = build_entry_context_menu(&entries[1], 1, entries.len());
        let mid_ids: Vec<u32> = mid
            .iter()
            .filter_map(|m| match m {
                MenuItem::Action { id, .. } => Some(*id),
                _ => None,
            })
            .collect();
        assert!(mid_ids.contains(&CMD_ENTRY_FOCUS));
        assert!(mid_ids.contains(&CMD_ENTRY_MINIMIZE));
        assert!(mid_ids.contains(&CMD_ENTRY_CLOSE));
        assert!(mid_ids.contains(&CMD_ENTRY_MOVE_LEFT));
        assert!(mid_ids.contains(&CMD_ENTRY_MOVE_RIGHT));

        // First entry has no Move Left; last entry has no Move Right
        let first = build_entry_context_menu(&entries[0], 0, entries.len());
        assert!(!first.iter().any(|m| matches!(m, MenuItem::Action { id, .. } if *id == CMD_ENTRY_MOVE_LEFT)));

        let last = build_entry_context_menu(&entries[entries.len() - 1], entries.len() - 1, entries.len());
        assert!(!last.iter().any(|m| matches!(m, MenuItem::Action { id, .. } if *id == CMD_ENTRY_MOVE_RIGHT)));

        // Pinned-only entry has Launch instead of Focus/Minimize/Close
        entries[0].windows.clear();
        entries[0].launch_path = Some("C:\\Apps\\Pinned.lnk".to_owned());
        let pinned_menu = build_entry_context_menu(&entries[0], 0, entries.len());
        assert!(pinned_menu.iter().any(|m| matches!(m, MenuItem::Action { id, .. } if *id == CMD_ENTRY_LAUNCH)));
        assert!(!pinned_menu.iter().any(|m| matches!(m, MenuItem::Action { id, .. } if *id == CMD_ENTRY_CLOSE)));

        // entry_signature changes when focus/tooltip changes
        let sig_before = entry_signature(&entries);
        entries[1].is_focused = !entries[1].is_focused;
        let sig_after = entry_signature(&entries);
        assert_ne!(sig_before, sig_after);
    }
}
