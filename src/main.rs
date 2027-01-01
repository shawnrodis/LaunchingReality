//! Launching Reality: launcher + updater for Shawn's apps.
//! Tray-resident, boots minimized, keeps everything (including
//! itself) updated in the background. Layout: dark card grid,
//! search, filters, Open/Install per card.

#![cfg_attr(all(target_os = "windows", not(debug_assertions)), windows_subsystem = "windows")]

use eframe::egui;
use launching_reality::catalog::{self, AppInfo};
use launching_reality::engine::{self, Cmd, Shared, SharedState};
use launching_reality::diag;
use launching_reality::logexport;
use launching_reality::remote;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

const MUTED: egui::Color32 = egui::Color32::from_rgb(0x8a, 0x99, 0xad);
const CYAN: egui::Color32 = egui::Color32::from_rgb(0x2d, 0xc8, 0xdc);
const BG: egui::Color32 = egui::Color32::from_rgb(0x05, 0x07, 0x0b);
const CARD: egui::Color32 = egui::Color32::from_rgb(0x0a, 0x0e, 0x16);
const BORDER: egui::Color32 = egui::Color32::from_rgb(0x1e, 0x2a, 0x3d);

// ---- tray actions (thread -> UI queue; hidden windows may
// never run a frame, so the tray thread also shows the window
// directly through the OS) ----
#[derive(Clone, Copy, Debug, PartialEq)]
enum TrayAction { Show(&'static str), Check, ToggleServer, Quit }
static TRAY_QUEUE: Mutex<Vec<TrayAction>> = Mutex::new(Vec::new());
// Tray actions that must work while the window is hidden are
// handled in the dispatch thread against these, instead of
// showing the window just to run a frame (the old behaviour:
// every tray click popped the window up and SW_RESTORE
// un-maximized it, so Toggle Server mode looked broken).
static TRAY_SHARED: Mutex<Option<SharedState>> = Mutex::new(None);
static TRAY_CMD: Mutex<Option<Sender<Cmd>>> = Mutex::new(None);
static TRAY_QUITTING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
static WAKE_CTX: Mutex<Option<egui::Context>> = Mutex::new(None);
#[cfg(target_os = "windows")]
static MAIN_HWND: std::sync::atomic::AtomicIsize =
    std::sync::atomic::AtomicIsize::new(0);

fn dispatch_tray(a: TrayAction) {
    diag::log(format!("tray action: {a:?}"));
    match a {
        // Only Open shows the window. Toggle/Check/Quit act in
        // place, hidden or not, exactly once per click.
        TrayAction::Show(_) => {
            if let Ok(mut q) = TRAY_QUEUE.lock() { q.push(a); }
            #[cfg(target_os = "windows")]
            win32_show_main();
        }
        TrayAction::ToggleServer => {
            let shared = TRAY_SHARED.lock().ok()
                .and_then(|slot| slot.clone());
            match shared {
                Some(shared) => {
                    if let Ok(mut s) = shared.lock() {
                        s.prefs.server_mode = !s.prefs.server_mode;
                        engine::save_prefs(&s.prefs);
                        diag::log(format!(
                            "server mode -> {} (tray menu checkmark syncs to {})",
                            s.prefs.server_mode, s.prefs.server_mode));
                    }
                }
                // Startup race before the shared handle is
                // published: queue it for the first frame.
                None => {
                    if let Ok(mut q) = TRAY_QUEUE.lock() { q.push(a); }
                }
            }
        }
        TrayAction::Check => {
            let cmd = TRAY_CMD.lock().ok()
                .and_then(|slot| slot.clone());
            match cmd {
                Some(cmd) => { let _ = cmd.send(Cmd::CheckNow); }
                None => {
                    if let Ok(mut q) = TRAY_QUEUE.lock() { q.push(a); }
                }
            }
        }
        TrayAction::Quit => {
            TRAY_QUITTING.store(true,
                std::sync::atomic::Ordering::SeqCst);
            diag::note_session_end_reason("tray-quit");
            if let Ok(slot) = TRAY_CMD.lock() {
                if let Some(cmd) = &*slot { let _ = cmd.send(Cmd::Quit); }
            }
            if let Ok(mut q) = TRAY_QUEUE.lock() { q.push(a); }
            if let Ok(slot) = WAKE_CTX.lock() {
                if let Some(ctx) = &*slot {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }
    }
    if let Ok(slot) = WAKE_CTX.lock() {
        if let Some(ctx) = &*slot { ctx.request_repaint(); }
    }
}
#[cfg(target_os = "windows")]
fn win32_show_main() {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        FindWindowW, IsIconic, SetForegroundWindow,
        ShowWindowAsync, SW_RESTORE, SW_SHOW,
    };
    let mut hwnd = MAIN_HWND.load(std::sync::atomic::Ordering::SeqCst);
    if hwnd == 0 {
        let title: Vec<u16> = "Launching Reality".encode_utf16()
            .chain(std::iter::once(0)).collect();
        hwnd = unsafe { FindWindowW(std::ptr::null(), title.as_ptr()) as isize };
    }
    if hwnd != 0 {
        unsafe {
            // SW_RESTORE un-maximizes a maximized window; only
            // restore when actually minimized.
            if IsIconic(hwnd as _) != 0 {
                ShowWindowAsync(hwnd as _, SW_RESTORE);
            } else {
                ShowWindowAsync(hwnd as _, SW_SHOW);
            }
            SetForegroundWindow(hwnd as _);
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Filter { All, Installed, Updates, PhoneWeb, Hidden }

struct App {
    shared: SharedState,
    cmd: Sender<Cmd>,
    filter: Filter,
    search: String,
    search_focus: bool,
    detail: Option<String>, // repo
    phone_status: Option<String>,
    launch_opts: Option<(String, String)>, // repo, args being edited
    confirm: Option<(String, String, String)>, // repo, action, version
    show_settings: bool,
    settings_tab: usize, // 0 General, 1 Updates, 2 Storage, 3 Diagnostics
    storage_sizes: std::collections::HashMap<String, u64>,
    status_note: String,
    // Update-button lock: pressed once, disabled with
    // progress until the engine reports landed/failed.
    update_gate: engine::UpdateGate,
    press_at: HashMap<String, u64>,
    action_states: HashMap<String, engine::ActionState>,
    quitting: bool,
    hidden: bool,
    // Startup-visibility proof: when this process started,
    // whether the first legitimate show has been logged yet
    // (reason + timestamp), last frame's focus (a focus gain
    // while hidden with no show request is a spurious show),
    // and how many of those were re-hidden.
    started_at: std::time::Instant,
    first_show_logged: bool,
    prev_focused: bool,
    spurious_rehides: u32,
    // repo -> (raw icon mtime, thumbnail px, texture).
    // None texture = known missing/corrupt at that mtime,
    // so a bad icon isn't re-decoded every frame.
    textures: HashMap<String, (Option<std::time::SystemTime>, u32,
                               Option<egui::TextureHandle>)>,
    icon_cache_hits: u32,
    icon_cache_misses: u32,
    // Click instrumentation: hit rects registered each frame,
    // clicks logged against the previous frame's rects.
    hit_rects: Vec<(String, egui::Rect)>,
    prev_hit_rects: Vec<(String, egui::Rect)>,
    last_window: Option<(egui::Vec2, f32, bool)>,
    last_refresh_click: Option<std::time::Instant>,
    // Manual edge resize (Windows): dir, press pos, outer rect
    // and inner size at press. No egui Area strips: they stole
    // every click in the window (proven headless + on device).
    resize_drag: Option<(egui::ResizeDirection,
                         std::time::Instant, u32, u32, f32,
                         std::time::Instant, egui::Vec2)>,
    // Instrumentation: last viewport state + frame time, so
    // focus/visibility/maximize/wake transitions log once.
    last_viewport: Option<(bool, bool, bool, bool)>,
    last_frame_at: Option<std::time::Instant>,
    prev_repaint_s: f32,
    prev_hidden: bool,
    // Hidden-render stop: frames skipped while tray-hidden
    // or minimized (layout/render never runs), and whether
    // the last frame was gated, for transition logging.
    hidden_frames_skipped: u64,
    render_gated: bool,
    // Show/presentation instrumentation (2026-12-31 black
    // first-show): composed frames vs skipped, repaint
    // requests we issued on show/gate paths, when the
    // current show began and from where, whether a frame
    // has composed since, and the first-show repaint
    // burst + 1px surface nudge that forces the wgpu
    // swapchain to reconfigure after a hidden period.
    frames_composed: u64,
    repaint_requests: u64,
    show_pending_since: Option<std::time::Instant>,
    show_source: &'static str,
    show_composed: bool,
    show_watchdog_fired: bool,
    repaint_burst: u32,
    surface_nudge_restore: Option<egui::Vec2>,
    last_vis_state: Option<(bool, bool, bool)>,
    frame_hist: [u32; 6], frame_hist_n: u32,
    last_search_len: usize,
    // Geometry audit: search text rects/baselines, magnifier
    // bounds, menu row heights, deferred-row rects.
    geo_search: Option<(egui::Rect, egui::Rect, f32, f32, egui::Rect)>,
    geo_menu_rows: Vec<f32>,
    geo_deferred: Option<(egui::Rect, egui::Rect)>,
    geo_settings_was_open: bool,
    icon_stat_at: Option<std::time::Instant>,
    screenshot_arm: bool,
    screenshot_pending: Option<&'static str>,
    screenshot_main: Option<Arc<egui::ColorImage>>,
    screenshot_panels: Vec<egui::ColorImage>,
    screenshot_wait: u32,
    settings_rect: Option<egui::Rect>,
    screenshot_ppp: f32,
    shot_rx: std::sync::mpsc::Receiver<Arc<egui::ColorImage>>,
    shot_tx: Sender<Arc<egui::ColorImage>>,
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    _tray: Option<tray_icon::TrayIcon>,
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    tray_server_item: Option<tray_icon::menu::CheckMenuItem>,
}




/// Pure hidden-render decision: skip layout/render only
/// when tray-hidden or minimized, and never while a
/// screenshot flow needs frames. Everything that must keep
/// working hidden (engine catalog/auto-update, Companion
/// commands, tray actions) runs off the UI thread or above
/// this gate in ui(), so gating here cannot stall it.
fn render_gate(hidden: bool, minimized: bool, focused: bool,
               screenshot_active: bool) -> bool {
    // A focused window is on screen by definition: a stale
    // hidden/minimized snapshot on the first frame after a
    // show must never gate painting (2026-12-31 black
    // first-show: gate returned, no repaint was scheduled,
    // window sat black until reopened).
    (hidden || minimized) && !focused && !screenshot_active
}

/// OS presented the window while our flag said hidden
/// (taskbar/Alt-Tab restore, tray show racing the queue).
/// Only the boot race (first seconds, never shown yet) is
/// re-hidden; after that the user presenting the window
/// wins and we adopt it as shown instead of fighting it
/// with Visible(false) — that rapid toggle left a stale
/// wgpu surface: UI composed, screen black.
fn adopt_os_presented(hidden: bool, focused: bool,
                      uptime_s: f32, first_show_done: bool)
    -> bool {
    hidden && focused && (first_show_done || uptime_s > 15.0)
}

/// Visible-but-unpainted watchdog: a show that has not
/// composed a frame within 2s is a named error.
fn show_watchdog_due(pending_ms: Option<u128>,
                     composed_since_show: bool,
                     already_fired: bool) -> bool {
    !already_fired && !composed_since_show
        && pending_ms.map(|ms| ms >= 2000).unwrap_or(false)
}

/// Which resize edge/corner a pointer position is on, if any.
/// 6px edges, 12px corners. Pure pointer math, no widgets:
/// the old egui::Area resize strips registered a click-sensing
/// move response over the whole window and swallowed every
/// caption/gear/search click while windowed (maximized had no
/// strips, so clicks worked there).
fn resize_dir_at(pos: egui::Pos2, rect: egui::Rect)
    -> Option<egui::ResizeDirection> {
    use egui::ResizeDirection::*;
    let (t, c) = (6.0, 12.0);
    let (l, r) = (pos.x - rect.min.x, rect.max.x - pos.x);
    let (u, d) = (pos.y - rect.min.y, rect.max.y - pos.y);
    if l < 0.0 || r < 0.0 || u < 0.0 || d < 0.0 { return None; }
    if l <= c && u <= c { return Some(NorthWest); }
    if r <= c && u <= c { return Some(NorthEast); }
    if l <= c && d <= c { return Some(SouthWest); }
    if r <= c && d <= c { return Some(SouthEast); }
    if u <= t { return Some(North); }
    if d <= t { return Some(South); }
    if l <= t { return Some(West); }
    if r <= t { return Some(East); }
    None
}

/// New outer position + inner size for an edge drag. North/West
/// move the outer position so the opposite edge stays put.
/// Clamped to the window minimum (900x600).
fn resize_geometry(dir: egui::ResizeDirection, start_outer: egui::Rect,
                   start_inner: egui::Vec2, delta: egui::Vec2)
    -> (egui::Pos2, egui::Vec2) {
    use egui::ResizeDirection::*;
    let (mut dx, mut dy) = (0.0, 0.0);
    let (mut dw, mut dh) = (0.0, 0.0);
    match dir {
        East => dw = delta.x,
        West => { dx = delta.x; dw = -delta.x; }
        South => dh = delta.y,
        North => { dy = delta.y; dh = -delta.y; }
        NorthEast => { dy = delta.y; dh = -delta.y; dw = delta.x; }
        NorthWest => { dx = delta.x; dw = -delta.x;
                       dy = delta.y; dh = -delta.y; }
        SouthEast => { dw = delta.x; dh = delta.y; }
        SouthWest => { dx = delta.x; dw = -delta.x; dh = delta.y; }
    }
    let w = (start_inner.x + dw).max(900.0);
    let h = (start_inner.y + dh).max(600.0);
    // If clamped, don't move the outer edge past the clamp.
    if dx != 0.0 { dx = start_inner.x - w; }
    if dy != 0.0 { dy = start_inner.y - h; }
    (egui::pos2(start_outer.min.x + dx, start_outer.min.y + dy),
     egui::vec2(w, h))
}

/// Empty title-bar area: drag to move, double-click toggles
/// maximize/restore. Explicit areas only, so buttons/search
/// in the bar are never covered.
fn title_drag(ui: &mut egui::Ui, ctx: &egui::Context, width: f32) {
    if width <= 0.0 { return; }
    let (rect, resp) = ui.allocate_exact_size(
        egui::vec2(width, 32.0), egui::Sense::click_and_drag());
    let _ = rect;
    if resp.drag_started() {
        diag::log("action: title-bar drag -> StartDrag");
        ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
    }
    if resp.double_clicked() {
        diag::log("action: title-bar double-click -> toggle maximize");
        let max = ctx.input(|i| i.viewport()
            .maximized.unwrap_or(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!max));
    }
}

/// Native-sized Windows caption button: 46x32, contiguous with
/// its neighbours, glyph drawn as vector lines at 11x11 so it
/// stays crisp at any scale (unicode glyphs rendered tiny).
/// Hit rect is exactly the painted rect.
fn caption_button(ui: &mut egui::Ui, kind: &str, hover: &str)
    -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(
        egui::vec2(46.0, 32.0), egui::Sense::click());
    let painter = ui.painter();
    if resp.hovered() || resp.is_pointer_button_down_on() {
        let fill = if kind == "close" {
            egui::Color32::from_rgb(0xe8, 0x11, 0x23)
        } else { egui::Color32::from_rgb(0x2a, 0x2a, 0x2a) };
        painter.rect_filled(rect, 0.0, fill);
    }
    let c = rect.center();
    let stroke = egui::Stroke::new(1.1, egui::Color32::WHITE);
    let h = 5.5; // half of the 11px glyph box
    match kind {
        "min" => { painter.line_segment(
            [egui::pos2(c.x - h, c.y), egui::pos2(c.x + h, c.y)], stroke); }
        "max" => { painter.rect_stroke(
            egui::Rect::from_center_size(c, egui::vec2(11.0, 11.0)),
            0.0, stroke, egui::StrokeKind::Middle); }
        "restore" => {
            painter.rect_stroke(egui::Rect::from_min_size(
                egui::pos2(c.x - 3.0, c.y - 6.0), egui::vec2(9.0, 9.0)),
                0.0, stroke, egui::StrokeKind::Middle);
            painter.rect_filled(egui::Rect::from_min_size(
                egui::pos2(c.x - 6.0, c.y - 3.0), egui::vec2(9.0, 9.0)),
                0.0, egui::Color32::BLACK);
            painter.rect_stroke(egui::Rect::from_min_size(
                egui::pos2(c.x - 6.0, c.y - 3.0), egui::vec2(9.0, 9.0)),
                0.0, stroke, egui::StrokeKind::Middle);
        }
        _ => { // close
            painter.line_segment([egui::pos2(c.x - h, c.y - h),
                egui::pos2(c.x + h, c.y + h)], stroke);
            painter.line_segment([egui::pos2(c.x - h, c.y + h),
                egui::pos2(c.x + h, c.y - h)], stroke);
        }
    }
    resp.on_hover_text(hover)
}

/// Reference-style hover glow: brightened fill + cyan edge
/// on hover, applied via scoped widget visuals.
fn hover_glow(ui: &mut egui::Ui, base: egui::Color32) {
    let lift = |c: egui::Color32, n: u8| egui::Color32::from_rgb(
        c.r().saturating_add(n), c.g().saturating_add(n),
        c.b().saturating_add(n));
    let cyan = egui::Color32::from_rgb(0x3d, 0xc8, 0xe8);
    let v = &mut ui.visuals_mut().widgets;
    v.inactive.bg_fill = base;
    v.inactive.weak_bg_fill = base;
    v.inactive.bg_stroke = egui::Stroke::new(1.0, BORDER);
    v.hovered.bg_fill = lift(base, 0x1c);
    v.hovered.weak_bg_fill = lift(base, 0x1c);
    v.hovered.bg_stroke = egui::Stroke::new(1.0, cyan);
    v.active.bg_fill = lift(base, 0x2c);
    v.active.weak_bg_fill = lift(base, 0x2c);
    v.active.bg_stroke = egui::Stroke::new(1.0, cyan);
}

/// Toolbar icon button with a drawn glyph (refresh / grid /
/// list / gear / back) instead of a small unicode glyph.
fn icon_button(ui: &mut egui::Ui, kind: &str, hover: &str)
    -> egui::Response {
    let size = if kind == "gear" || kind == "back" {
        egui::vec2(36.0, 32.0)
    } else { egui::vec2(36.0, 28.0) };
    let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::click());
    let painter = ui.painter();
    let fill = if resp.hovered() {
        egui::Color32::from_rgb(0x1a, 0x26, 0x3d)
    } else if kind == "gear" || kind == "back" {
        egui::Color32::BLACK
    } else { BG };
    painter.rect_filled(rect, 2.0, fill);
    painter.rect_stroke(rect, 2.0,
        if resp.hovered() {
            egui::Stroke::new(1.0,
                egui::Color32::from_rgb(0x3d, 0xc8, 0xe8))
        } else { egui::Stroke::new(1.0, BORDER) },
        egui::StrokeKind::Inside);
    let c = rect.center();
    let col = egui::Color32::from_rgb(0xd6, 0xde, 0xe8);
    let stroke = egui::Stroke::new(1.6, col);
    match kind {
        "refresh" => {
            // Classic circular arrow: 300-degree arc with the
            // opening at upper-right and a filled triangular
            // head there, pointing clockwise (down-right).
            // A near-closed ring with thin barbs read as a
            // power symbol; the wide gap + solid head doesn't.
            let r = 6.8;
            let end = -0.85; // upper-right, ~-49 degrees
            let sweep = 5.24; // 300 degrees, clockwise
            let start = end - sweep;
            let pts: Vec<egui::Pos2> = (0..=48).map(|i| {
                let a = start + (i as f32 / 48.0) * sweep;
                egui::pos2(c.x + r * a.cos(), c.y + r * a.sin())
            }).collect();
            painter.add(egui::Shape::line(pts,
                egui::Stroke::new(1.8, col)));
            let tip = egui::pos2(c.x + r * end.cos(),
                                 c.y + r * end.sin());
            let tangent = egui::vec2(-end.sin(), end.cos());
            let radial = egui::vec2(end.cos(), end.sin());
            // Solid head: tip pushed past the arc end along
            // the tangent, base straddling the arc.
            let head_tip = tip + tangent * 1.9;
            let base = tip - tangent * 1.7;
            painter.add(egui::Shape::convex_polygon(vec![
                head_tip,
                base + radial * 2.7,
                base - radial * 2.7,
            ], col, egui::Stroke::NONE));
        }
        "grid" => {
            for dx in [-8.0, 1.0] { for dy in [-8.0, 1.0] {
                painter.rect_stroke(egui::Rect::from_min_size(
                    egui::pos2(c.x + dx, c.y + dy), egui::vec2(7.0, 7.0)),
                    1.0, egui::Stroke::new(1.4, col),
                    egui::StrokeKind::Middle);
            } }
        }
        "list" => {
            for dy in [-6.0, 0.0, 6.0] {
                painter.circle_filled(
                    egui::pos2(c.x - 7.0, c.y + dy), 1.6, col);
                painter.line_segment(
                    [egui::pos2(c.x - 3.0, c.y + dy),
                     egui::pos2(c.x + 8.0, c.y + dy)], stroke);
            }
        }
        "back" => { // left arrow
            painter.line_segment(
                [egui::pos2(c.x + 7.0, c.y),
                 egui::pos2(c.x - 7.0, c.y)], stroke);
            painter.line_segment(
                [egui::pos2(c.x - 7.0, c.y),
                 egui::pos2(c.x - 1.0, c.y - 6.0)], stroke);
            painter.line_segment(
                [egui::pos2(c.x - 7.0, c.y),
                 egui::pos2(c.x - 1.0, c.y + 6.0)], stroke);
        }
        _ => { // gear: ring + spokes, 18px across
            painter.circle_stroke(c, 5.5, stroke);
            painter.circle_filled(c, 2.0, col);
            for i in 0..8 {
                let a = i as f32 * std::f32::consts::FRAC_PI_4;
                painter.line_segment([
                    egui::pos2(c.x + 7.0 * a.cos(), c.y + 7.0 * a.sin()),
                    egui::pos2(c.x + 9.5 * a.cos(), c.y + 9.5 * a.sin()),
                ], egui::Stroke::new(2.2, col));
            }
        }
    }
    resp.on_hover_text(hover)
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>, start_hidden: bool,
           prefs: engine::Prefs, prefs_source: &'static str,
           started_at: std::time::Instant)
        -> Self {
        diag::init();
        // GPU adapter the renderer actually picked (wgpu): name +
        // backend + driver, the trio behind "flashes/stutters on
        // my machine" reports.
        let gpu = cc.wgpu_render_state.as_ref().map(|rs| {
            let info = rs.adapter.get_info();
            format!("{} backend={:?} type={:?} driver={} {}",
                info.name, info.backend, info.device_type,
                info.driver, info.driver_info)
        }).unwrap_or_else(|| "none (no wgpu adapter)".into());
        diag::log(format!(
            "startup: Launching Reality {} build={} os={} os_version=\"{}\" arch={} elevated={} hidden={} gpu=\"{gpu}\" display_ppp={:.3} boot={} pid={}",
            catalog::VERSION, diag::BUILD_STAMP,
            std::env::consts::OS, diag::os_version_string(),
            std::env::consts::ARCH, engine::self_elevated(),
            start_hidden, cc.egui_ctx.pixels_per_point(),
            if start_hidden { "minimized-to-tray" } else { "window" },
            std::process::id()));
        let mut style = (*cc.egui_ctx.global_style()).clone();
        style.visuals = egui::Visuals::dark();
        style.visuals.panel_fill = BG;
        style.visuals.window_fill = egui::Color32::from_rgb(0x12, 0x1a, 0x2a);
        style.visuals.extreme_bg_color = egui::Color32::from_rgb(0x0c, 0x12, 0x1e);
        style.visuals.widgets.inactive.bg_fill =
            egui::Color32::from_rgb(0x12, 0x1a, 0x2a);
        style.visuals.widgets.hovered.bg_fill =
            egui::Color32::from_rgb(0x1a, 0x26, 0x3d);
        style.visuals.selection.bg_fill =
            egui::Color32::from_rgb(0x1d, 0x4e, 0x89);
        register_fonts(&cc.egui_ctx);
        cc.egui_ctx.set_global_style(style);
        if let Ok(mut slot) = WAKE_CTX.lock() {
            *slot = Some(cc.egui_ctx.clone());
        }
        diag::log(format!(
            "prefs: source={prefs_source} start_with_windows={} boot_minimized={} server_mode={} always_force_update={} diagnostics={}",
            prefs.start_with_windows, prefs.boot_minimized,
            prefs.server_mode, prefs.always_force_update,
            diag::enabled()));
        if !start_hidden {
            diag::log(
                "first show: reason=initial-window at startup");
        }
        engine::reconcile_autostart(&prefs);
        diag::log("autostart registration reconciled");
        let shared: SharedState = Arc::new(Mutex::new(Shared {
            status: "Checking for updates…".into(),
            history: engine::load_history(),
            prefs,
            catalog_meta: catalog::load_catalog_meta(),
            window_hidden: start_hidden,
            ..Default::default()
        }));
        let cmd = engine::spawn_engine(shared.clone());
        if let Ok(mut slot) = TRAY_SHARED.lock() {
            *slot = Some(shared.clone());
        }
        if let Ok(mut slot) = TRAY_CMD.lock() {
            *slot = Some(cmd.clone());
        }
        let (shot_tx, shot_rx) = std::sync::mpsc::channel();
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        let (tray, tray_server_item) =
            build_tray(shared.lock().map(|s| s.prefs.server_mode)
                .unwrap_or(false));
        Self {
            shared, cmd, filter: Filter::All,
            search: String::new(), search_focus: false, detail: None, phone_status: None, launch_opts: None, confirm: None,
            show_settings: false, settings_tab: 0, storage_sizes: Default::default(),
            status_note: String::new(),
            update_gate: engine::UpdateGate::default(),
            press_at: HashMap::new(),
            action_states: HashMap::new(),
            quitting: false, hidden: start_hidden,
            started_at,
            first_show_logged: !start_hidden,
            prev_focused: false, spurious_rehides: 0,
            textures: HashMap::new(), icon_stat_at: None,
            icon_cache_hits: 0, icon_cache_misses: 0,
            hit_rects: Vec::new(), prev_hit_rects: Vec::new(),
            last_window: None, last_refresh_click: None, resize_drag: None,
            last_viewport: None, last_frame_at: None, prev_repaint_s: 5.0, prev_hidden: start_hidden, hidden_frames_skipped: 0, render_gated: false, frames_composed: 0, repaint_requests: 0, show_pending_since: None, show_source: "none", show_composed: true, show_watchdog_fired: false, repaint_burst: 0, surface_nudge_restore: None, last_vis_state: None, frame_hist: [0; 6], frame_hist_n: 0, last_search_len: 0,
            geo_search: None, geo_menu_rows: Vec::new(),
            geo_deferred: None, geo_settings_was_open: false,
            screenshot_arm: false,
            screenshot_pending: None, screenshot_main: None,
            screenshot_wait: 0, screenshot_panels: Vec::new(), settings_rect: None, screenshot_ppp: 1.0,
            shot_rx, shot_tx,
            #[cfg(any(target_os = "windows", target_os = "macos"))]
            _tray: tray,
            #[cfg(any(target_os = "windows", target_os = "macos"))]
            tray_server_item,
        }
    }

    /// First legitimate show of a hidden start: reason and
    /// how long after startup, once. The log line's own
    /// epoch prefix is the timestamp.
    fn note_first_show(&mut self, reason: &str) {
        if !self.first_show_logged {
            self.first_show_logged = true;
            diag::log(format!(
                "first show: reason={reason} \
                 after_start={:.1}s",
                self.started_at.elapsed().as_secs_f32()));
        }
    }

    /// Arm first-paint tracking + presentation burst for a
    /// show transition, whatever the source. Logs size/
    /// scale and counters so composed-vs-presented and
    /// first-show-vs-reopen are distinguishable in Copy-all.
    fn begin_show(&mut self, ctx: &egui::Context,
                  source: &'static str) {
        let was_first = !self.first_show_logged;
        self.note_first_show(source);
        self.show_pending_since = Some(std::time::Instant::now());
        self.show_source = source;
        self.show_composed = false;
        self.show_watchdog_fired = false;
        self.repaint_burst = 6;
        let rect = ctx.content_rect();
        diag::log(format!(
            "show: source={source} first_show={} \
             window={:.0}x{:.0} scale={:.2} \
             frames_composed={} frames_skipped={} \
             repaint_requests={} burst=6",
            was_first, rect.width(),
            rect.height(), ctx.pixels_per_point(),
            self.frames_composed, self.hidden_frames_skipped,
            self.repaint_requests));
        self.repaint_requests += 1;
        ctx.request_repaint();
    }

    fn reg_hit(&mut self, label: &str, rect: egui::Rect) {
        self.hit_rects.push((label.to_string(), rect));
    }

    /// Windows caption buttons (min / max-restore / close) at
    /// the right end of the top bar, on both pages.
    fn caption_buttons(&mut self, ui: &mut egui::Ui,
                       ctx: &egui::Context) {
        #[cfg(target_os = "windows")]
        {
            ui.add_space(8.0);
            let maximized = ctx.input(|i| i.viewport()
                .maximized.unwrap_or(false));
            let min = caption_button(ui, "min", "Minimize");
            self.reg_hit("caption-min", min.rect);
            if min.clicked() {
                diag::log("action: caption-min -> Minimized(true)");
                ctx.send_viewport_cmd(
                    egui::ViewportCommand::Minimized(true));
            }
            let maxb = caption_button(ui,
                if maximized { "restore" } else { "max" },
                if maximized { "Restore" } else { "Maximize" });
            self.reg_hit("caption-max", maxb.rect);
            if maxb.clicked() {
                diag::log(format!(
                    "action: caption-max -> Maximized({})",
                    !maximized));
                ctx.send_viewport_cmd(
                    egui::ViewportCommand::Maximized(!maximized));
            }
            let close = caption_button(ui, "close", "Close to tray");
            self.reg_hit("caption-close", close.rect);
            if close.clicked() {
                diag::log("action: caption-close -> Close");
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
        #[cfg(not(target_os = "windows"))]
        { let _ = (ui, ctx); }
    }

    /// First press locks; double-press is refused and
    /// logged, never queued as a second update.
    fn press_action(&mut self, repo: &str, action: &str) -> bool {
        if self.action_states.get(repo)
            .map(|s| s.active()).unwrap_or(false)
            || !self.update_gate.try_press(repo) {
            diag::log(format!(
                "action: {action} {repo} ignored, already                  updating (button locked)"));
            return false;
        }
        self.press_at.insert(repo.to_string(),
                             remote::now_epoch());
        diag::log(format!(
            "action: {action} {repo} pressed, button locked              until landed/failed"));
        true
    }
    fn action_locked(&self, repo: &str) -> bool {
        self.update_gate.locked(repo)
            || self.action_states.get(repo)
                .map(|s| s.active()).unwrap_or(false)
    }

    fn snapshot(&self) -> (Vec<AppInfo>, String, String, bool, Vec<String>,
                           engine::Prefs, catalog::CatalogMeta, u64,
                           HashMap<String, engine::ActionState>) {
        match self.shared.lock() {
            Ok(s) => (s.apps.clone(), s.status.clone(),
                      s.last_check.clone(), s.checking,
                      s.history.clone(), s.prefs.clone(),
                      s.catalog_meta.clone(), s.next_check_at,
                      s.action_states.clone()),
            Err(_) => (vec![], String::new(), String::new(), false,
                       vec![], engine::Prefs::default(),
                       catalog::CatalogMeta::default(), 0,
                       HashMap::new()),
        }
    }

    fn icon_texture(&mut self, ctx: &egui::Context, repo: &str)
        -> Option<egui::TextureHandle> {
        // Cards and the detail window show icons at 72pt;
        // decode/cache at that size for this display scale
        // (2x supersampled) instead of the full 1024px source.
        let target = catalog::icon_target_px(ctx.pixels_per_point());
        let cache_repo = if repo == "HomesteadCompanion" {
            "Homestead"
        } else { repo };
        let path = if repo == "LaunchingReality" {
            None // embedded icon
        } else {
            Some(catalog::icon_path(cache_repo))
        };
        // Throttle filesystem stats: icons change rarely. A
        // scale change (different target) reloads at once.
        let fresh = self.icon_stat_at
            .map(|t| t.elapsed() < std::time::Duration::from_secs(30))
            .unwrap_or(false);
        if fresh {
            if let Some((_, t, tex)) = self.textures.get(repo) {
                if *t == target { return tex.clone(); }
            }
        } else {
            self.icon_stat_at = Some(std::time::Instant::now());
        }
        let mtime = path.as_ref()
            .and_then(|p| std::fs::metadata(p).ok())
            .and_then(|m| m.modified().ok());
        if let Some((t, px, tex)) = self.textures.get(repo) {
            if *t == mtime && *px == target {
                return tex.clone();
            }
        }
        let raw: Vec<u8> = match &path {
            None => include_bytes!("../assets/icon.png").to_vec(),
            Some(p) => std::fs::read(p).unwrap_or_default(),
        };
        let thumb = if raw.is_empty() { None }
            else { catalog::icon_thumb(cache_repo, &raw, target) };
        let tex = thumb.map(|thumb| {
            if thumb.cache_hit {
                self.icon_cache_hits += 1;
            } else {
                self.icon_cache_misses += 1;
            }
            diag::log(format!(
                "icons: {repo} {} target={target}px cache hits={} misses={}",
                if thumb.cache_hit { "hit".to_string() }
                else { format!("miss ({})", thumb.miss_reason) },
                self.icon_cache_hits, self.icon_cache_misses));
            let size = [thumb.image.width() as usize,
                        thumb.image.height() as usize];
            let color = egui::ColorImage::from_rgba_unmultiplied(
                size, thumb.image.as_raw());
            ctx.load_texture(
                format!("icon-{repo}-{target}-{}", thumb.hash),
                color, egui::TextureOptions::LINEAR)
        });
        self.textures.insert(repo.to_string(), (mtime, target, tex.clone()));
        tex
    }
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
fn build_tray(server_mode: bool)
    -> (Option<tray_icon::TrayIcon>,
        Option<tray_icon::menu::CheckMenuItem>) {
    use tray_icon::menu::{
        CheckMenuItem, Menu, MenuItem, PredefinedMenuItem};
    let menu = Menu::new();
    let open = MenuItem::new("Open Launching Reality", true, None);
    let check = MenuItem::new("Check for updates", true, None);
    // Checkable, like Homestead/Picket: the checkmark IS the
    // state. The old plain "Toggle Server mode" item showed
    // nothing, so there was no way to tell on from off.
    let server = CheckMenuItem::new(
        "Server mode", true, server_mode, None);
    let quit = MenuItem::new("Quit", true, None);
    let _ = menu.append(&open);
    let _ = menu.append(&check);
    let _ = menu.append(&server);
    let _ = menu.append(&PredefinedMenuItem::separator());
    let _ = menu.append(&quit);
    let (open_id, check_id, server_id, quit_id) =
        (open.id().clone(), check.id().clone(),
         server.id().clone(), quit.id().clone());
    // Tray uses the full icon; mac menu bar gets the monochrome
    // template mark.
    #[cfg(target_os = "macos")]
    let icon_bytes: &[u8] = include_bytes!("../assets/icon-menubar.png");
    #[cfg(not(target_os = "macos"))]
    let icon_bytes: &[u8] = include_bytes!("../assets/icon.png");
    // Menu-bar template at 22pt (@2x = 44px): an oversized
    // status item can land in the notch/center instead of with
    // the other right-side items.
    #[cfg(target_os = "macos")]
    let px = 44;
    #[cfg(not(target_os = "macos"))]
    let px = 64;
    let img = catalog::icon_thumb("LaunchingReality-tray",
            icon_bytes, px)
        .map(|t| t.image)
        .or_else(|| image::load_from_memory(icon_bytes).ok()
            .map(|i| i.thumbnail(px, px).to_rgba8()));
    let Some(img) = img else { return (None, None) };
    let (w, h) = (img.width(), img.height());
    let Ok(icon) = tray_icon::Icon::from_rgba(img.into_raw(), w, h)
        else { return (None, None) };
    let mut builder = tray_icon::TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip("Launching Reality")
        .with_icon(icon);
    #[cfg(target_os = "macos")]
    {
        builder = builder.with_icon_as_template(true)
            .with_menu_on_left_click(true);
    }
    let tray = match builder.build() {
        Ok(t) => t,
        Err(e) => {
            diag::log(format!("tray icon FAILED: {e}"));
            return (None, None);
        }
    };
    diag::log(format!(
        "tray icon created (menu bar right side, template); tray menu shown state: server_mode checked={server_mode}"));
    // Dedicated receiver threads: events must land even while
    // the window is hidden and no frame runs.
    std::thread::spawn(move || {
        use tray_icon::{MouseButton, MouseButtonState, TrayIconEvent};
        let rx = TrayIconEvent::receiver();
        while let Ok(ev) = rx.recv() {
            let show = match &ev {
                TrayIconEvent::DoubleClick { button, .. } =>
                    *button == MouseButton::Left,
                TrayIconEvent::Click { button, button_state, .. } =>
                    *button == MouseButton::Left
                        && *button_state == MouseButtonState::Up,
                _ => false,
            };
            if show { dispatch_tray(TrayAction::Show("tray-icon")); }
        }
    });
    std::thread::spawn(move || {
        let rx = tray_icon::menu::MenuEvent::receiver();
        while let Ok(ev) = rx.recv() {
            let a = if ev.id() == &open_id { Some(TrayAction::Show("tray-menu")) }
                else if ev.id() == &check_id { Some(TrayAction::Check) }
                else if ev.id() == &server_id {
                    Some(TrayAction::ToggleServer)
                } else if ev.id() == &quit_id { Some(TrayAction::Quit) }
                else { None };
            if let Some(a) = a { dispatch_tray(a); }
        }
    });
    (Some(tray), Some(server))
}

// Every card reserves the same slots, whether or not it has
// a status note: header + gap + one-line note + gap + action
// row. Long notes truncate with an ellipsis (full text on
// hover) instead of wrapping and stretching only that card,
// so grid rows and list rows stay even and buttons align.
const CARD_HEADER_H: f32 = 72.0;
const CARD_NOTE_H: f32 = 16.0;
const CARD_ACTION_H: f32 = 38.0;
const CARD_INNER_H: f32 =
    CARD_HEADER_H + 8.0 + CARD_NOTE_H + 12.0 + CARD_ACTION_H;
const CARD_H: f32 = CARD_INNER_H + 32.0;

/// One-line card description: first clause, cut at a word
/// boundary — never mid-word like the old 92-char slice.
fn short_desc(s: &str) -> String {
    let first = s.split(['.', ':']).next().unwrap_or(s).trim();
    let base = if first.chars().count() >= 18 { first } else { s.trim() };
    if base.chars().count() <= 52 { return base.to_string(); }
    let mut out = String::new();
    for word in base.split_whitespace() {
        if out.chars().count() + word.chars().count() + 1 > 52 { break; }
        if !out.is_empty() { out.push(' '); }
        out.push_str(word);
    }
    format!("{out}…")
}
fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n { s.to_string() }
    else { format!("{}…", s.chars().take(n).collect::<String>()) }
}

/// Footer left/right shares of one line: the right status
/// gets its measured width, capped at 60% of the line, and
/// the left status gets whatever remains. Both labels
/// truncate inside their share, so the two strings can
/// never draw over each other at any window width.
fn footer_widths(total: f32, right_measured: f32,
                 spacing: f32) -> (f32, f32) {
    let total = total.max(0.0);
    let right = right_measured.max(0.0).min(total * 0.6);
    let left = (total - right - spacing).max(0.0);
    (left, right)
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let pass_started = std::time::Instant::now();
        let ctx = ui.ctx().clone();
        // Click instrumentation: coords, window size/scale, and
        // which registered element the click hit (or missed, and
        // the nearest one) — button alignment bugs are invisible
        // without this.
        {
            let (clicked, pos) = ctx.input(|i| (
                i.pointer.primary_clicked(),
                i.pointer.interact_pos()));
            if clicked {
                if let Some(pos) = pos {
                    let rect = ctx.content_rect();
                    let ppp = ctx.pixels_per_point();
                    let maximized = ctx.input(|i| i.viewport()
                        .maximized.unwrap_or(false));
                    let hit = self.prev_hit_rects.iter().rev()
                        .find(|(_, r)| r.contains(pos));
                    let nearest = self.prev_hit_rects.iter()
                        .min_by(|a, b| {
                            let d = |r: &egui::Rect| {
                                let c = r.center();
                                (c.x - pos.x).powi(2)
                                    + (c.y - pos.y).powi(2)
                            };
                            d(&a.1).partial_cmp(&d(&b.1))
                                .unwrap_or(std::cmp::Ordering::Equal)
                        });
                    match hit {
                        Some((label, r)) => diag::log(format!(
                            "click ({:.0},{:.0}) phys ({:.0},{:.0}) window {:.0}x{:.0} scale {ppp:.2} maximized={maximized} hit {label} rect ({:.0},{:.0})-({:.0},{:.0})",
                            pos.x, pos.y, pos.x * ppp, pos.y * ppp,
                            rect.width(), rect.height(),
                            r.min.x, r.min.y, r.max.x, r.max.y)),
                        None => diag::log(format!(
                            "click ({:.0},{:.0}) phys ({:.0},{:.0}) window {:.0}x{:.0} scale {ppp:.2} maximized={maximized} hit none nearest {}",
                            pos.x, pos.y, pos.x * ppp, pos.y * ppp,
                            rect.width(), rect.height(),
                            nearest.map(|(l, r)| format!(
                                "{l} rect ({:.0},{:.0})-({:.0},{:.0})",
                                r.min.x, r.min.y, r.max.x, r.max.y))
                                .unwrap_or_else(|| "none".into()))),
                    }
                }
            }
            self.hit_rects.clear();
        }
        // Viewport state transitions + wake/sleep gaps.
        {
            let now = std::time::Instant::now();
            if let Some(prev) = self.last_frame_at {
                let gap = now.duration_since(prev).as_secs_f32();
                if gap > 10.0 {
                    diag::log(format!(
                        "frame gap {gap:.0}s (wake from sleep/hibernate or long hidden)"));
                } else if diag::ui_stall_secs(
                    gap, self.prev_repaint_s,
                    self.hidden || self.prev_hidden)
                    .is_some() {
                    // Freeze watchdog: gap past the cadence
                    // the previous frame requested, deduped.
                    // A hidden->shown transition is not a stall.
                    diag::log_ui_stall(
                        gap, self.prev_repaint_s,
                        self.hidden || self.prev_hidden);
                } else if gap > 0.0 && gap < 1.0 && !self.hidden {
                    // Frame-time histogram, logged every 600 frames.
                    let ms = gap * 1000.0;
                    let b = if ms < 8.0 { 0 } else if ms < 16.7 { 1 }
                        else if ms < 33.0 { 2 } else if ms < 50.0 { 3 }
                        else if ms < 100.0 { 4 } else { 5 };
                    self.frame_hist[b] += 1;
                    self.frame_hist_n += 1;
                    if self.frame_hist_n >= 600 {
                        diag::log(format!(
                            "frame histogram (600 visible frames, ms; hidden excluded): <8={} 8-16={} 16-33={} 33-50={} 50-100={} >100={}",
                            self.frame_hist[0], self.frame_hist[1],
                            self.frame_hist[2], self.frame_hist[3],
                            self.frame_hist[4], self.frame_hist[5]));
                        self.frame_hist = [0; 6];
                        self.frame_hist_n = 0;
                    }
                }
            }
            self.last_frame_at = Some(now);
            self.prev_hidden = self.hidden;
            let vp = ctx.input(|i| {
                let v = i.viewport();
                (i.focused, v.maximized.unwrap_or(false),
                 v.minimized.unwrap_or(false),
                 v.close_requested())
            });
            if self.last_viewport != Some(vp) {
                // First frame included: a hidden start that
                // nevertheless came up focused must be
                // visible in the log, not suppressed as the
                // initial state.
                diag::log(format!(
                    "viewport{}: focused={} maximized={} minimized={} close_requested={} hidden={} after_start={:.1}s",
                    if self.last_viewport.is_none() {
                        " (first frame)"
                    } else { "" },
                    vp.0, vp.1, vp.2, vp.3, self.hidden,
                    self.started_at.elapsed().as_secs_f32()));
                self.last_viewport = Some(vp);
            }
        }
        #[cfg(target_os = "windows")]
        {
            use raw_window_handle::{HasWindowHandle, RawWindowHandle};
            if let Ok(handle) = frame.window_handle() {
                if let RawWindowHandle::Win32(h) = handle.as_raw() {
                    MAIN_HWND.store(h.hwnd.get(),
                        std::sync::atomic::Ordering::SeqCst);
                }
            }
        }
        #[cfg(not(target_os = "windows"))]
        let _ = frame;

        // Tray actions.
        let actions: Vec<TrayAction> = TRAY_QUEUE.lock()
            .map(|mut q| std::mem::take(&mut *q)).unwrap_or_default();
        for a in actions {
            match a {
                TrayAction::Show(source) => {
                    self.begin_show(&ctx, source);
                    self.hidden = false;
                    if let Ok(mut s) = self.shared.lock() { s.window_hidden = false; }
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                }
                TrayAction::Check => { let _ = self.cmd.send(Cmd::CheckNow); }
                TrayAction::ToggleServer => {
                    if let Ok(mut s) = self.shared.lock() {
                        s.prefs.server_mode = !s.prefs.server_mode;
                        engine::save_prefs(&s.prefs);
                        diag::log(format!("server mode -> {}",
                            s.prefs.server_mode));
                    }
                }
                TrayAction::Quit => {
                    diag::note_session_end_reason("tray-quit");
                    self.quitting = true;
                    let _ = self.cmd.send(Cmd::Quit);
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }
        // Keep the tray checkmark equal to the real pref,
        // however it changed (tray click or Settings).
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        if let Some(item) = &self.tray_server_item {
            let want = self.shared.lock()
                .map(|s| s.prefs.server_mode).unwrap_or(false);
            if item.is_checked() != want {
                item.set_checked(want);
                diag::log(format!(
                    "tray menu shown state: server_mode checked={want}"));
            }
        }
        // Close hides to tray; Quit is the only way out.
        if ctx.input(|i| i.viewport().close_requested())
            && !self.quitting
            && !TRAY_QUITTING.load(
                std::sync::atomic::Ordering::SeqCst) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            self.hidden = true;
            if let Ok(mut s) = self.shared.lock() { s.window_hidden = true; }
            diag::log(format!(
                "visibility: hidden source=close-to-tray \
                 frames_composed={} frames_skipped={} \
                 repaint_requests={}",
                self.frames_composed,
                self.hidden_frames_skipped,
                self.repaint_requests));
        }
        // Focus bookkeeping. A legitimate show (tray,
        // second launch) clears `hidden` above before this
        // runs, so a focus GAIN while still hidden means the
        // OS presented the window on its own — the boot
        // race. Re-hide instead of adopting it as shown
        // (the old code flipped hidden=false here, so a
        // spurious show stuck). Focus already held from the
        // previous frame (close-to-tray snapshot) is not a
        // gain and does not trigger this.
        let focused = ctx.input(|i| i.focused);
        // Windows only: on Mac a Dock-click reopen legitimately
        // focuses the hidden window and must not be fought.
        if adopt_os_presented(self.hidden, focused,
                self.started_at.elapsed().as_secs_f32(),
                self.first_show_logged) {
            diag::log(format!(
                "visibility: OS presented window while \
                 hidden flag set; adopting as shown \
                 source=os-presented uptime={:.1}s \
                 frames_composed={} frames_skipped={}",
                self.started_at.elapsed().as_secs_f32(),
                self.frames_composed,
                self.hidden_frames_skipped));
            self.begin_show(&ctx, "os-presented");
            self.hidden = false;
            if let Ok(mut s) = self.shared.lock() {
                s.window_hidden = false; }
        } else if cfg!(target_os = "windows")
            && focused && !self.prev_focused && self.hidden {
            self.spurious_rehides += 1;
            diag::log(format!(
                "spurious show re-hidden: focus gained while \
                 hidden, no show request (count={}, \
                 after_start={:.1}s)",
                self.spurious_rehides,
                self.started_at.elapsed().as_secs_f32()));
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        } else if focused && self.hidden
            && !cfg!(target_os = "windows") {
            // Mac reopen: adopt the OS-presented window.
            self.begin_show(&ctx, "os-reopen");
            self.hidden = false;
            if let Ok(mut s) = self.shared.lock() { s.window_hidden = false; }
        } else if focused && !self.hidden {
            if let Ok(mut s) = self.shared.lock() { s.window_hidden = false; }
        }
        self.prev_focused = focused;
        // Hidden-render stop: while tray-hidden or minimized,
        // no layout/render work runs at all — the frame ends
        // here, before snapshot, panels, and painting. This
        // gates drawing only. Catalog checks, auto-update,
        // the Companion command channel, and housekeeping
        // live on the engine thread (spawn_engine) and the
        // tray dispatch thread, neither of which ever waits
        // on a frame; tray actions and close/focus handling
        // above still run so a show request lands instantly.
        // A screenshot in flight is the one exception: it
        // was armed from the visible window and needs frames.
        let minimized = ctx.input(|i| i.viewport()
            .minimized.unwrap_or(false));
        let gated = render_gate(self.hidden, minimized,
            focused,
            self.screenshot_pending.is_some()
                || self.screenshot_arm);
        // Every visibility transition, with source context
        // and counters (bounded: transitions only).
        let vis_state = (self.hidden, minimized, focused);
        if self.last_vis_state != Some(vis_state) {
            diag::log(format!(
                "visibility: hidden={} minimized={} \
                 focused={} show_source={} \
                 frames_composed={} frames_skipped={} \
                 repaint_requests={}",
                vis_state.0, vis_state.1, vis_state.2,
                self.show_source, self.frames_composed,
                self.hidden_frames_skipped,
                self.repaint_requests));
            self.last_vis_state = Some(vis_state);
        }
        // Watchdog: show pending >2s with no composed frame.
        let pending_ms = self.show_pending_since
            .map(|t| t.elapsed().as_millis());
        if show_watchdog_due(pending_ms, self.show_composed,
                self.show_watchdog_fired) {
            self.show_watchdog_fired = true;
            diag::log(format!(
                "ERROR visible-no-paint: show source={} \
                 pending_ms={} hidden={} minimized={} \
                 focused={} gated={gated} \
                 frames_composed={} frames_skipped={} \
                 repaint_requests={}; self-healing \
                 (force visible + repaint burst)",
                self.show_source,
                pending_ms.unwrap_or(0), self.hidden,
                minimized, focused, self.frames_composed,
                self.hidden_frames_skipped,
                self.repaint_requests));
            diag::write_downloads_diagnostic(
                "visible-no-paint",
                &format!("show source={} hidden={} \
                          minimized={minimized} \
                          focused={focused}",
                         self.show_source, self.hidden));
            self.hidden = false;
            if let Ok(mut s) = self.shared.lock() {
                s.window_hidden = false; }
            ctx.send_viewport_cmd(
                egui::ViewportCommand::Visible(true));
            self.repaint_burst = 6;
        }
        if gated {
            self.hidden_frames_skipped += 1;
            if !self.render_gated {
                self.render_gated = true;
                diag::log(format!(
                    "render gate: hidden/minimized, frame \
                     rendering stopped (hidden={} \
                     minimized={minimized}; engine, catalog, \
                     auto-update and command channel keep \
                     running)", self.hidden));
            }
            diag::log_throttled("hidden-frames-skipped",
                format!("render gate: {} frames skipped \
                         while hidden/minimized \
                         (reason hidden={} minimized={} \
                         focused={focused} \
                         frames_composed={} \
                         repaint_requests={})",
                        self.hidden_frames_skipped,
                        self.hidden, minimized,
                        self.frames_composed,
                        self.repaint_requests), 600);
            // Never sit gated with nothing scheduled: the
            // first frame after a show can carry a stale
            // hidden/minimized snapshot, and returning
            // without a repaint left the window black
            // until reopened. Re-evaluate shortly; this
            // is one cheap gated frame, not rendering.
            self.repaint_requests += 1;
            ctx.request_repaint_after(
                std::time::Duration::from_millis(250));
            return;
        }
        if self.render_gated {
            self.render_gated = false;
            diag::log(format!(
                "render gate: visible again, fresh redraw \
                 ({} frames skipped while hidden/minimized)",
                self.hidden_frames_skipped));
            // Fresh redraw on show, plus a repaint burst
            // and a 1px surface nudge (restored next
            // composed frame): 2026-12-31 the UI composed
            // on first show yet the screen stayed black —
            // a stale wgpu surface after the hidden period.
            // The nudge forces swapchain reconfigure, the
            // same thing close+reopen did by accident.
            if self.repaint_burst == 0 {
                self.repaint_burst = 6;
            }
            let size = ctx.content_rect().size();
            if size.x > 10.0 && size.y > 10.0
                && self.surface_nudge_restore.is_none() {
                self.surface_nudge_restore = Some(size);
                ctx.send_viewport_cmd(
                    egui::ViewportCommand::InnerSize(
                        egui::vec2(size.x, size.y + 1.0)));
                diag::log(format!(
                    "show: surface nudge {:.0}x{:.0} -> \
                     {:.0}x{:.0} (restore next frame)",
                    size.x, size.y, size.x, size.y + 1.0));
            }
            self.repaint_requests += 1;
            ctx.request_repaint();
        }
        // Ctrl+K search. From the settings page it returns to
        // the apps first, since search lives there.
        if ctx.input(|i| i.modifiers.command
            && i.key_pressed(egui::Key::K)) {
            if self.show_settings {
                diag::log("action: Ctrl+K in settings -> back to apps + focus search");
                self.show_settings = false;
            } else {
                diag::log("action: Ctrl+K -> focus search");
            }
            self.search_focus = true;
        }
        if self.show_settings
            && ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            diag::log("action: Esc in settings -> back to apps");
            self.show_settings = false;
        }

        // Screenshot flow: main, then settings cropped + stitched.
        while let Ok(image) = self.shot_rx.try_recv() {
            match self.screenshot_pending {
                Some("main") => {
                    self.screenshot_main = Some(image);
                    self.screenshot_pending = Some("settings");
                    self.settings_tab = 0;
                    self.screenshot_panels.clear();
                    self.show_settings = true;
                    self.screenshot_wait = 45;
                    diag::log("screenshot: main captured, opening settings");
                }
                Some("settings") => {
                    // Capture every category, not just the
                    // visible one: cycle tabs, crop each
                    // settings page, stitch main + all four.
                    if let Some(r) = self.settings_rect {
                        if let Some(panel) =
                            crop_image(&image, r, self.screenshot_ppp) {
                            self.screenshot_panels.push(panel);
                        }
                    }
                    if self.settings_tab < 3 {
                        self.settings_tab += 1;
                        self.screenshot_wait = 20;
                        diag::log(format!(
                            "screenshot: settings tab {} captured, next",
                            self.settings_tab - 1));
                    } else {
                        self.screenshot_pending = None;
                        self.settings_tab = 0;
                        if let Some(main) = self.screenshot_main.take() {
                            let mut tall = (*main).clone();
                            for panel in self.screenshot_panels.drain(..) {
                                tall = concat_images(&tall, &panel);
                            }
                            let path = diag::downloads_dir()
                                .join("launching-reality-screenshots.png");
                            match save_png(&tall, &path) {
                                Ok(p) => {
                                    self.status_note = format!(
                                        "Screenshots saved to {}",
                                        p.display());
                                    diag::log(&self.status_note);
                                }
                                Err(e) => self.status_note =
                                    format!("Screenshot failed: {e}"),
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        if self.screenshot_pending == Some("settings")
            && self.screenshot_wait > 0 {
            self.screenshot_wait -= 1;
            ctx.request_repaint();
            if self.screenshot_wait == 0 {
                let tx = self.shot_tx.clone();
                ctx.request_screenshot(move |image| {
                    let _ = tx.send(image);
                });
            }
        }
        if self.screenshot_arm {
            self.screenshot_arm = false;
            self.screenshot_pending = Some("main");
            let tx = self.shot_tx.clone();
            ctx.request_screenshot(move |image| { let _ = tx.send(image); });
        }

        let (apps, status, last_check, checking, _history, prefs, catalog_meta, next_check_at, action_states) =
            self.snapshot();
        self.action_states = action_states;
        // Unlock only on a terminal landed/failed state
        // newer than the press, with its reason on the card.
        let mut finished = Vec::new();
        for (repo, at) in &self.press_at {
            if let Some(state) = self.action_states.get(repo) {
                if state.terminal() && state.at_epoch >= *at {
                    finished.push(repo.clone());
                }
            }
        }
        for repo in finished {
            self.update_gate.finish(&repo);
            self.press_at.remove(&repo);
            diag::log(format!(
                "action: card {repo} button unlocked (terminal)"));
        }
        // Gentle refresh while visible so busy/status land;
        // nothing while hidden (near-zero idle, no GPU work).
        if !self.hidden {
            // Fast only while work is in flight; idle visible
            // window repaints rarely (input still wakes it).
            let busy = checking || apps.iter()
                .any(|a| !a.busy.is_empty());
            self.prev_repaint_s = if busy { 0.5 } else { 5.0 };
            ctx.request_repaint_after(
                std::time::Duration::from_millis(
                    if busy { 500 } else { 5000 }));
        }

        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(BG)
                .inner_margin(egui::Margin::same(0)))
            .show(ui, |ui| {
            // ---- top bar: black, logo left, search + settings
            // + caption buttons right. Exact widths, zero item
            // spacing: the old estimate overflowed the frame and
            // pushed caption hit-rects off the window edge, worse
            // at smaller sizes. Search shrinks first; caption
            // buttons never move or clip.
            egui::Frame::new().fill(egui::Color32::BLACK)
                .inner_margin(egui::Margin::symmetric(16, 8))
                .show(ui, |ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                ui.horizontal(|ui| {
                    let bar_w = ui.available_width();
                    #[cfg(target_os = "macos")]
                    let lights_w = 64.0;
                    #[cfg(not(target_os = "macos"))]
                    let lights_w = 0.0;
                    if lights_w > 0.0 { ui.add_space(lights_w); }
                    if self.show_settings {
                        // Settings is a full-window page, not a
                        // popup: back arrow + heading replace
                        // the logo/search/gear in the top bar.
                        let back = icon_button(ui, "back",
                            "Back to apps");
                        self.reg_hit("settings-back", back.rect);
                        if back.clicked() {
                            diag::log("action: settings back -> apps");
                            self.show_settings = false;
                        }
                        ui.add_space(10.0);
                        let heading = ui.label(egui::RichText::new(
                            "Settings").size(17.0).strong()
                            .color(egui::Color32::WHITE));
                        self.reg_hit("settings-heading",
                                     heading.rect);
                        ui.add_space(8.0);
                        let version = ui.label(egui::RichText::new(
                            format!("v{}", catalog::VERSION))
                            .size(11.5).color(MUTED));
                        #[cfg(target_os = "windows")]
                        let caption_w = 3.0 * 46.0 + 8.0;
                        #[cfg(not(target_os = "windows"))]
                        let caption_w = 0.0;
                        let used = lights_w + 36.0 + 10.0
                            + heading.rect.width() + 8.0
                            + version.rect.width();
                        title_drag(ui, &ctx,
                            (bar_w - used - caption_w).max(0.0));
                        self.caption_buttons(ui, &ctx);
                        return;
                    }
                    // Wordmark with the app icon's launch
                    // chevrons integrated before the text.
                    let title_font = title_font_id(&ctx);
                    let measure = |ui: &mut egui::Ui, t: &str| {
                        ui.fonts_mut(|f| f.layout_no_wrap(
                            t.into(), title_font.clone(),
                            egui::Color32::WHITE).size().x)
                    };
                    let l_w = measure(ui, "L");
                    let rest_w = measure(ui, "UNCHING REALITY");
                    let a_w = 15.0;
                    let (logo_rect, logo) = ui.allocate_exact_size(
                        egui::vec2(l_w + a_w + rest_w, 32.0),
                        egui::Sense::click_and_drag());
                    {
                        // The A in LAUNCHING is the icon's
                        // stacked chevrons (cyan upper, white
                        // lower), pointing up like the icon.
                        let painter = ui.painter();
                        let cy = logo_rect.center().y;
                        painter.text(
                            egui::pos2(logo_rect.min.x, cy),
                            egui::Align2::LEFT_CENTER, "L",
                            title_font.clone(), egui::Color32::WHITE);
                        let ax = logo_rect.min.x + l_w;
                        for (dy, col) in [(-4.5, CYAN),
                            (3.5, egui::Color32::WHITE)] {
                            painter.add(egui::Shape::line(vec![
                                egui::pos2(ax + 1.0, cy + dy + 6.0),
                                egui::pos2(ax + a_w / 2.0, cy + dy - 5.0),
                                egui::pos2(ax + a_w - 1.0, cy + dy + 6.0),
                            ], egui::Stroke::new(2.6, col)));
                        }
                        painter.text(
                            egui::pos2(ax + a_w, cy),
                            egui::Align2::LEFT_CENTER,
                            "UNCHING REALITY", title_font,
                            egui::Color32::WHITE);
                    }
                    self.reg_hit("logo", logo.rect);
                    if logo.drag_started() {
                        diag::log("action: logo drag -> StartDrag");
                        ctx.send_viewport_cmd(
                            egui::ViewportCommand::StartDrag);
                    }
                    if logo.double_clicked() {
                        diag::log("action: logo double-click -> toggle maximize");
                        let max = ctx.input(|i| i.viewport()
                            .maximized.unwrap_or(false));
                        ctx.send_viewport_cmd(
                            egui::ViewportCommand::Maximized(!max));
                    }
                    #[cfg(target_os = "windows")]
                    let caption_w = 3.0 * 46.0;
                    #[cfg(not(target_os = "windows"))]
                    let caption_w = 0.0;
                    let gear_w = 36.0;
                    let fixed = lights_w + logo.rect.width()
                        + gear_w + caption_w + 24.0;
                    let search_w = (bar_w - fixed - 40.0)
                        .clamp(110.0, 340.0);
                    let drag_w = (bar_w - fixed - search_w).max(0.0);
                    title_drag(ui, &ctx, drag_w);
                    ui.add_space(8.0);
                    // Squared outlined field: magnifier left,
                    // Ctrl+K right-aligned, like the reference.
                    let resp = egui::Frame::new()
                        .fill(egui::Color32::from_rgb(0x0a, 0x0f, 0x16))
                        .stroke(egui::Stroke::new(1.0,
                            egui::Color32::from_rgb(0x36, 0x44, 0x5a)))
                        .corner_radius(0.0)
                        .inner_margin(egui::Margin::symmetric(12, 0))
                        .show(ui, |ui| {
                        ui.set_width(search_w - 24.0);
                        ui.set_height(36.0);
                        ui.horizontal_centered(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            // Magnifier glyph, drawn.
                            let (mrect, _) = ui.allocate_exact_size(
                                egui::vec2(16.0, 16.0),
                                egui::Sense::hover());
                            let mc = egui::pos2(
                                mrect.center().x - 1.5,
                                mrect.center().y);
                            ui.painter().circle_stroke(mc, 4.2,
                                egui::Stroke::new(1.3,
                                    egui::Color32::from_rgb(0x9a, 0xa7, 0xb8)));
                            ui.painter().line_segment([
                                egui::pos2(mc.x + 3.0, mc.y + 3.0),
                                egui::pos2(mc.x + 6.5, mc.y + 6.5)],
                                egui::Stroke::new(1.3,
                                    egui::Color32::from_rgb(0x9a, 0xa7, 0xb8)));
                            let edit_w = (search_w - 24.0 - 16.0
                                - 8.0 - 44.0).max(40.0);
                            let search = egui::TextEdit::singleline(
                                &mut self.search)
                                .hint_text(egui::RichText::new(
                                    "Search apps").size(13.0)
                                    .color(egui::Color32::from_rgb(
                                        0xa7, 0xb3, 0xc2)))
                                .font(egui::FontId::proportional(13.0))
                                .vertical_align(egui::Align::Center)
                                .frame(egui::Frame::NONE)
                                .desired_width(edit_w);
                            let resp = ui.add_sized(
                                egui::vec2(edit_w, 36.0), search);
                            let ctrl = ui.with_layout(
                                egui::Layout::right_to_left(
                                    egui::Align::Center), |ui| {
                                ui.label(egui::RichText::new("Ctrl+K")
                                    .size(13.0).color(
                                        egui::Color32::from_rgb(
                                            0x8a, 0x99, 0xad)))
                            }).inner;
                            // Geometry audit capture.
                            let ph_w = ui.fonts_mut(|f| f
                                .layout_no_wrap("Search apps".into(),
                                    egui::FontId::proportional(13.0),
                                    MUTED).size());
                            let ph = egui::Rect::from_min_size(
                                egui::pos2(resp.rect.min.x + 4.0,
                                    resp.rect.center().y
                                        - ph_w.y / 2.0), ph_w);
                            let base = |r: egui::Rect|
                                r.center().y + 13.0 * 0.35;
                            self.geo_search = Some((ph, ctrl.rect,
                                base(ph), base(ctrl.rect),
                                egui::Rect::from_center_size(mc,
                                    egui::vec2(15.0, 15.0))));
                            resp
                        }).inner
                    }).inner;
                    self.reg_hit("search", resp.rect);
                    if resp.gained_focus() {
                        diag::log("search: focus gained");
                    }
                    if resp.lost_focus() {
                        diag::log(format!(
                            "search: focus lost ({} chars)",
                            self.search.chars().count()));
                    }
                    if self.search.len() != self.last_search_len {
                        self.last_search_len = self.search.len();
                        diag::log(format!(
                            "search: query {} chars",
                            self.search.chars().count()));
                    }
                    if self.search_focus {
                        resp.request_focus();
                        self.search_focus = false;
                    }
                    ui.add_space(8.0);
                    let gear = icon_button(ui, "gear",
                        &format!("Settings · v{}", catalog::VERSION));
                    self.reg_hit("settings-gear", gear.rect);
                    if gear.clicked() {
                        self.show_settings = true;
                        self.storage_sizes.clear();
                        diag::log("action: settings gear -> settings page");
                    }
                    self.caption_buttons(ui, &ctx);
                });
            });
            ui.separator();
            if self.show_settings {
                // Full-window settings page in place of the
                // filter row + card grid; footer stays.
                let body_h = (ui.available_height() - 44.0)
                    .max(80.0);
                ui.allocate_ui(
                    egui::vec2(ui.available_width(), body_h),
                    |ui| {
                        self.settings_page(ui, &ctx, &status);
                    });
            } else {
            // ---- filter row: exact widths so the right cluster
            // (sort/refresh/view) never overlaps filters at
            // narrow sizes; filter buttons shrink first.
            egui::Frame::new().fill(BG)
                .inner_margin(egui::Margin::symmetric(16, 8))
                .show(ui, |ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                ui.horizontal(|ui| {
                    let row_w = ui.available_width();
                    let sort_w = 150.0;
                    let right_w = sort_w + 8.0 + 36.0 + 8.0 + 36.0;
                    let btn_w = ((row_w - right_w - 16.0 - 4.0 * 8.0)
                        / 5.0).clamp(58.0, 96.0);
                    for (i, (f, label)) in [(Filter::All, "All apps"),
                                       (Filter::Installed, "Installed"),
                                       (Filter::Updates, "Updates"),
                                       (Filter::PhoneWeb, "Phone & web"),
                                       (Filter::Hidden, "Hidden")]
                        .iter().enumerate() {
                        if i > 0 { ui.add_space(8.0); }
                        let selected = self.filter == *f;
                        hover_glow(ui, if selected {
                            egui::Color32::from_rgb(0x14, 0x1c, 0x2c)
                        } else { BG });
                        let btn = egui::Button::new(
                            egui::RichText::new(*label).size(12.5)
                                .color(if selected {
                                    egui::Color32::WHITE } else { MUTED }))
                            .corner_radius(2.0)
                            .min_size(egui::vec2(btn_w, 28.0));
                        let resp = ui.add_sized(
                            egui::vec2(btn_w, 28.0), btn);
                        self.reg_hit(&format!("filter-{label}"), resp.rect);
                        if resp.clicked() {
                            diag::log(format!("action: filter -> {label}"));
                            self.filter = *f;
                        }
                    }
                    let used = 5.0 * btn_w + 4.0 * 8.0;
                    ui.add_space((row_w - used - right_w).max(8.0));
                    let sorts = [
                        ("installed", "Installed"),
                        ("name-asc", "Name A–Z"),
                        ("name-desc", "Name Z–A"),
                        ("recent", "Recently updated"),
                        ("frequent", "Frequently used"),
                        ("not-installed", "Not installed"),
                    ];
                    let cur = sorts.iter()
                        .find(|(k, _)| *k == prefs.sort)
                        .map(|(_, l)| *l).unwrap_or("Installed");
                    ui.spacing_mut().button_padding =
                        egui::vec2(10.0, 7.0);
                    let combo = egui::ComboBox::from_id_salt("sort")
                        .selected_text(
                            egui::RichText::new(cur).size(13.0))
                        .width(sort_w)
                        .show_ui(ui, |ui| {
                            // Spaced rows like the reference:
                            // 38px tall, padded, hover fill.
                            ui.set_min_width(190.0);
                            ui.spacing_mut().item_spacing =
                                egui::vec2(0.0, 2.0);
                            for (key, label) in sorts {
                                let selected = prefs.sort == key;
                                let (rect, resp) =
                                    ui.allocate_exact_size(
                                        egui::vec2(190.0, 38.0),
                                        egui::Sense::click());
                                if resp.hovered() || selected {
                                    ui.painter().rect_filled(rect,
                                        2.0, egui::Color32::from_rgb(
                                            0x1a, 0x26, 0x3d));
                                }
                                ui.painter().text(
                                    egui::pos2(rect.min.x + 14.0,
                                        rect.center().y),
                                    egui::Align2::LEFT_CENTER,
                                    label,
                                    egui::FontId::proportional(13.5),
                                    if selected {
                                        egui::Color32::WHITE
                                    } else {
                                        egui::Color32::from_rgb(
                                            0xc4, 0xcf, 0xdd)
                                    });
                                if resp.clicked() {
                                    self.save_pref(|p|
                                        p.sort = key.to_string());
                                    diag::log(format!("sort -> {key}"));
                                    ui.close();
                                }
                            }
                        });
                    self.reg_hit("sort-dropdown", combo.response.rect);
                    ui.add_space(8.0);
                    let refresh = icon_button(ui, "refresh",
                        "Check now");
                    self.reg_hit("refresh", refresh.rect);
                    if refresh.clicked() {
                        // Debounce: bursts of clicks (or a click
                        // while a pass runs) must not queue passes.
                        let recent = self.last_refresh_click
                            .map(|t| t.elapsed()
                                < std::time::Duration::from_secs(2))
                            .unwrap_or(false);
                        if recent {
                            diag::log(
                                "refresh click debounced (double-click)");
                        } else {
                            // Explicit refresh is never swallowed
                            // by a running pass: it queues and
                            // runs a real pass after it.
                            if checking {
                                diag::log(
                                    "refresh click queued behind running pass");
                            }
                            self.last_refresh_click =
                                Some(std::time::Instant::now());
                            diag::log("action: refresh -> CheckNow");
                            let _ = self.cmd.send(Cmd::CheckNow);
                        }
                    }
                    ui.add_space(8.0);
                    let toggle = icon_button(ui,
                        if prefs.list_view { "grid" } else { "list" },
                        if prefs.list_view { "Grid view" }
                        else { "List view" });
                    self.reg_hit("view-toggle", toggle.rect);
                    if toggle.clicked() {
                        diag::log(format!(
                            "action: view toggle -> {}",
                            if prefs.list_view { "grid" } else { "list" }));
                        self.save_pref(|p| p.list_view = !p.list_view);
                    }
                });
            });

            // ---- body ----
            let body_h = (ui.available_height() - 44.0).max(80.0);
            ui.allocate_ui(egui::vec2(ui.available_width(), body_h),
                |ui| {
                self.apps_grid(ui, &ctx, &apps, &prefs, catalog_meta.stale() || catalog_meta.last_success_at.is_none());
            });
            }

            // ---- footer ----
            ui.separator();
            egui::Frame::new().fill(BG)
                .inner_margin(egui::Margin {
                    left: 16, right: 16, top: 8, bottom: 12 })
                .show(ui, |ui| {
                // One footer line, two shares: left status and
                // right catalog age each truncate with an
                // ellipsis inside their allocated width (full
                // text on hover) instead of drawing over each
                // other when both run long.
                ui.horizontal(|ui| {
                    let text = if !self.status_note.is_empty() {
                        self.status_note.clone()
                    } else if status.is_empty() {
                        "Ready".to_string()
                    } else { status.clone() };
                    let left_text = text.to_uppercase();
                    let age = remote::catalog_age_label(
                        catalog_meta.last_success_at,
                        remote::now_epoch(),
                        catalog_meta.stale_reason.as_deref());
                    let next = if next_check_at > 0 {
                        format!(" · next check {}",
                            catalog::fmt_local_epoch(
                                next_check_at))
                    } else { String::new() };
                    let right_text = format!("{age}{next}");
                    let stale = catalog_meta.stale();
                    let right_color = if stale {
                        egui::Color32::from_rgb(0xf0, 0xb4, 0x29)
                    } else { MUTED };
                    let font = egui::FontId::new(10.5,
                        egui::FontFamily::Proportional);
                    let measure = |ui: &egui::Ui, s: &str| {
                        ui.painter().layout_no_wrap(
                            s.to_string(), font.clone(), MUTED)
                            .size().x
                    };
                    let spacing = ui.spacing().item_spacing.x;
                    let mut right_measured =
                        measure(ui, &right_text);
                    if prefs.server_mode {
                        right_measured += spacing
                            + measure(ui, "● SERVER MODE");
                    }
                    let (left_w, right_w) = footer_widths(
                        ui.available_width(), right_measured,
                        spacing);
                    ui.allocate_ui_with_layout(
                        egui::vec2(left_w, 18.0),
                        egui::Layout::left_to_right(
                            egui::Align::Center), |ui| {
                        ui.add(egui::Label::new(
                            egui::RichText::new(&left_text)
                                .size(10.5).color(MUTED))
                            .truncate())
                            .on_hover_text(&left_text);
                    });
                    ui.allocate_ui_with_layout(
                        egui::vec2(right_w, 18.0),
                        egui::Layout::right_to_left(
                            egui::Align::Center), |ui| {
                        if prefs.server_mode {
                            ui.label(egui::RichText::new(
                                "● SERVER MODE")
                                .size(10.5).color(CYAN));
                        }
                        ui.add(egui::Label::new(
                            egui::RichText::new(&right_text)
                                .size(10.5).color(right_color))
                            .truncate())
                            .on_hover_text(if last_check.is_empty() {
                                format!("{right_text}\nNo verified catalog check yet")
                            } else {
                                format!("{right_text}\nLast verified check {last_check}")
                            });
                    });
                });
            });
        });

        // Edge resize via the OS modal sizing loop
        // (BeginResize -> WM_SYSCOMMAND SC_SIZE): DWM drives
        // live resize and we repaint on size changes, like a
        // native window. The old per-frame pointer math sent
        // OuterPosition+InnerSize every frame, fighting DWM:
        // lag and ghosting on drag (Shawn's video). No egui
        // Area strips either: they stole every click.
        #[cfg(target_os = "windows")]
        {
            let rect = ctx.content_rect();
            let maximized = ctx.input(|i| i.viewport()
                .maximized.unwrap_or(false));
            let (pressed, down, released, pos) = ctx.input(|i| (
                i.pointer.primary_pressed(),
                i.pointer.primary_down(),
                i.pointer.primary_released(),
                i.pointer.interact_pos()));
            if maximized { self.resize_drag = None; }
            if pressed && !maximized && self.resize_drag.is_none() {
                if let Some(pos) = pos {
                    if let Some(dir) = resize_dir_at(pos, rect) {
                        let now = std::time::Instant::now();
                        self.resize_drag = Some((dir, now, 0, 0, 0.0,
                            now, rect.size()));
                        diag::log(format!(
                            "resize start {dir:?} (OS modal loop) at ({:.0},{:.0}) window {:.0}x{:.0} scale {:.2}",
                            pos.x, pos.y, rect.width(), rect.height(),
                            ctx.pixels_per_point()));
                        ctx.send_viewport_cmd(
                            egui::ViewportCommand::BeginResize(dir));
                    }
                }
            }
            if let Some((dir, started, frames, changes, max_ms,
                         last_frame, last_size)) =
                &mut self.resize_drag {
                let now = std::time::Instant::now();
                let dt_ms = now.duration_since(*last_frame)
                    .as_secs_f32() * 1000.0;
                *last_frame = now;
                *frames += 1;
                if dt_ms > *max_ms && *frames > 1 {
                    *max_ms = dt_ms;
                }
                if rect.size() != *last_size {
                    *changes += 1;
                    *last_size = rect.size();
                }
                ctx.request_repaint();
                if released || !down {
                    let secs = started.elapsed().as_secs_f32()
                        .max(0.001);
                    diag::log(format!(
                        "resize end {dir:?} window {:.0}x{:.0}                          {:.2}s frames={} ({:.0}/s) size_changes={}                          ({:.0}/s) max_frame={:.1}ms",
                        rect.width(), rect.height(), secs,
                        frames, *frames as f32 / secs,
                        changes, *changes as f32 / secs, max_ms));
                    self.resize_drag = None;
                }
            }
            // Resize cursor on edges.
            if !maximized && self.resize_drag.is_none() {
                if let Some(pos) = pos {
                    use egui::ResizeDirection::*;
                    let icon = match resize_dir_at(pos, rect) {
                        Some(North) | Some(South) =>
                            Some(egui::CursorIcon::ResizeVertical),
                        Some(East) | Some(West) =>
                            Some(egui::CursorIcon::ResizeHorizontal),
                        Some(NorthWest) | Some(SouthEast) =>
                            Some(egui::CursorIcon::ResizeNwSe),
                        Some(NorthEast) | Some(SouthWest) =>
                            Some(egui::CursorIcon::ResizeNeSw),
                        None => None,
                    };
                    if let Some(icon) = icon {
                        ctx.set_cursor_icon(icon);
                    }
                }
            }
        }
        // Window size/scale changes: log with the title/filter
        // hit rects so alignment at each size is on record.
        {
            let rect = ctx.content_rect();
            let cur = (rect.size(), ctx.pixels_per_point(),
                ctx.input(|i| i.viewport().maximized.unwrap_or(false)));
            if self.last_window != Some(cur) {
                self.last_window = Some(cur);
                let rects: Vec<String> = self.hit_rects.iter()
                    .filter(|(l, _)| !l.starts_with("card:"))
                    .map(|(l, r)| format!(
                        "{l} ({:.0},{:.0})-({:.0},{:.0})",
                        r.min.x, r.min.y, r.max.x, r.max.y)).collect();
                diag::log(format!(
                    "window {:.0}x{:.0} scale {:.2} maximized={} buttons: {}",
                    cur.0.x, cur.0.y, cur.1, cur.2, rects.join("; ")));
                self.geo_audit("resize");
            }
            self.prev_hit_rects = self.hit_rects.clone();
        }
        if let Some(repo) = self.detail.clone() {
            if let Some(app) = apps.iter().find(|a| a.repo == repo) {
                self.detail_window(&ctx, app, &prefs);
            } else {
                self.detail = None;
            }
        }
        if self.show_settings && !self.geo_settings_was_open {
            self.geo_audit("settings-open");
        }
        self.geo_settings_was_open = self.show_settings;
        // Settings renders as a page inside the central panel
        // above; there is no overlay window to draw here.
        self.dialogs(&ctx, &apps);
        // Composed-frame marker: distinguishes "UI composed"
        // from "presented" in the log. First composed frame
        // after a show logs latency + size/scale + counters.
        self.frames_composed += 1;
        if !self.show_composed {
            self.show_composed = true;
            let latency_ms = self.show_pending_since
                .map(|t| t.elapsed().as_millis()).unwrap_or(0);
            let rect = ctx.content_rect();
            diag::log(format!(
                "show: first frame composed source={} \
                 latency_ms={latency_ms} \
                 window={:.0}x{:.0} scale={:.2} \
                 frames_composed={} frames_skipped={} \
                 repaint_requests={} burst_left={} \
                 (composed; presentation follows burst + \
                 surface nudge)",
                self.show_source, rect.width(), rect.height(),
                ctx.pixels_per_point(), self.frames_composed,
                self.hidden_frames_skipped,
                self.repaint_requests, self.repaint_burst));
            self.show_pending_since = None;
        }
        if let Some(size) = self.surface_nudge_restore.take() {
            ctx.send_viewport_cmd(
                egui::ViewportCommand::InnerSize(size));
            diag::log(format!(
                "show: surface nudge restored {:.0}x{:.0}",
                size.x, size.y));
        }
        if self.repaint_burst > 0 {
            self.repaint_burst -= 1;
            self.repaint_requests += 1;
            ctx.request_repaint();
        }
        diag::log_ui_pass_duration(pass_started.elapsed());
    }
}


/// Minimal markdown for release notes: headings, **bold**,
/// `code`, - bullets, [text](url). No raw ** in the UI.
fn render_markdown(ui: &mut egui::Ui, text: &str) {
    for raw in text.lines() {
        let line = raw.trim_end();
        if line.trim().is_empty() { ui.add_space(4.0); continue; }
        let (size, strong, body) =
            if let Some(h) = line.strip_prefix("### ") {
                (13.0, true, h)
            } else if let Some(h) = line.strip_prefix("## ") {
                (14.0, true, h)
            } else if let Some(h) = line.strip_prefix("# ") {
                (15.0, true, h)
            } else if let Some(b) = line.trim_start()
                .strip_prefix("- ").or_else(||
                    line.trim_start().strip_prefix("* ")) {
                (12.0, false, b)
            } else { (12.0, false, line.trim_start()) };
        let bullet = line.trim_start().starts_with("- ")
            || line.trim_start().starts_with("* ");
        let mut job = egui::text::LayoutJob::default();
        job.wrap.max_width = ui.available_width();
        let fmt = |bold: bool, code: bool| egui::TextFormat {
            font_id: egui::FontId::proportional(size),
            color: if code { CYAN } else {
                egui::Color32::from_rgb(0xc4, 0xcf, 0xdd) },
            ..Default::default()
        };
        if bullet {
            job.append("•  ", 0.0, fmt(false, false));
        }
        // Split **bold** and `code` segments.
        let mut rest = body;
        loop {
            let bold_at = rest.find("**");
            let code_at = rest.find('`');
            let (at, marker, is_bold) = match (bold_at, code_at) {
                (Some(b), Some(c)) if c < b => (c, "`", false),
                (Some(b), _) => (b, "**", true),
                (None, Some(c)) => (c, "`", false),
                (None, None) => {
                    job.append(&strip_links(rest), 0.0,
                        fmt(strong, false));
                    break;
                }
            };
            if at > 0 {
                job.append(&strip_links(&rest[..at]), 0.0,
                    fmt(strong, false));
            }
            let after = &rest[at + marker.len()..];
            if let Some(end) = after.find(marker) {
                let seg = &after[..end];
                let mut f = fmt(true, !is_bold);
                if is_bold || strong {
                    f.font_id = egui::FontId::proportional(size);
                    // egui has no bold family by default here;
                    // brighten + slightly larger reads as bold.
                    f.color = egui::Color32::WHITE;
                }
                job.append(&strip_links(seg), 0.0, f);
                rest = &after[end + marker.len()..];
            } else {
                job.append(&strip_links(after), 0.0,
                    fmt(strong, false));
                break;
            }
        }
        ui.label(job);
    }
}

fn strip_links(s: &str) -> String {
    // [text](url) -> text
    let mut out = String::new();
    let mut rest = s;
    while let Some(open) = rest.find('[') {
        if let Some(close) = rest[open..].find("](") {
            if let Some(end) = rest[open + close..].find(')') {
                out.push_str(&rest[..open]);
                out.push_str(&rest[open + 1..open + close]);
                rest = &rest[open + close + end + 1..];
                continue;
            }
        }
        break;
    }
    out.push_str(rest);
    out
}

impl App {
    fn save_pref<F: FnOnce(&mut engine::Prefs)>(&self, f: F) {
        if let Ok(mut s) = self.shared.lock() {
            f(&mut s.prefs);
            engine::save_prefs(&s.prefs);
        }
    }
    fn open_counted(&self, app: &AppInfo, prefs: &engine::Prefs) {
        let args = prefs.launch_args.get(&app.repo)
            .cloned().unwrap_or_default();
        engine::open_app_with_args(app, &args);
        self.save_pref(|p| {
            *p.launch_counts.entry(app.repo.clone()).or_insert(0) += 1;
        });
    }
    fn dialogs(&mut self, ctx: &egui::Context, apps: &[AppInfo]) {
        if let Some((repo, mut args)) = self.launch_opts.clone() {
            let name = apps.iter().find(|a| a.repo == repo)
                .map(|a| a.name.clone()).unwrap_or_default();
            let mut open = true;
            egui::Window::new(format!("Launch options — {name}"))
                .open(&mut open).resizable(false)
                .show(ctx, |ui| {
                    ui.label("Arguments passed when opening:");
                    ui.add(egui::TextEdit::singleline(&mut args)
                        .desired_width(320.0)
                        .hint_text("--flag value"));
                    ui.horizontal(|ui| {
                        if ui.button("Save").clicked() {
                            let r = repo.clone();
                            let a = args.clone();
                            self.save_pref(|p| {
                                if a.trim().is_empty() {
                                    p.launch_args.remove(&r);
                                } else {
                                    p.launch_args.insert(r, a);
                                }
                            });
                            diag::log(format!(
                                "launch options {name}: {args:?}"));
                            self.launch_opts = None;
                        }
                        if ui.button("Cancel").clicked() {
                            self.launch_opts = None;
                        }
                    });
                });
            if self.launch_opts.is_some() {
                self.launch_opts = Some((repo, args));
            }
            if !open { self.launch_opts = None; }
        }
        if let Some((repo, action, version)) = self.confirm.clone() {
            let app = apps.iter().find(|a| a.repo == repo);
            let name = app.map(|a| a.name.clone()).unwrap_or_default();
            let (title, body, go) = if action == "force" {
                (format!("Force update {name}?"),
                 format!("{name} is running. It will be closed,                           updated, and reopened. Unsaved work in                           {name} may be lost."),
                 "Close, update, reopen")
            } else if action == "phone-uninstall" {
                (format!("Uninstall {name} from your phone?"),
                 format!("{name} will be removed from your paired phone. You confirm on the phone, and Android asks again there."),
                 "Send to phone")
            } else if action == "uninstall" {
                (format!("Uninstall {name}?"),
                 format!("{name} will be removed from this computer."),
                 "Uninstall")
            } else {
                (format!("Install older {name}?"),
                 format!("v{version} is older than the installed                           version. Downgrading can lose settings or                           data the newer version created."),
                 "Install anyway")
            };
            let mut open = true;
            egui::Window::new(egui::RichText::new(title)
                    .size(15.0).strong()
                    .color(egui::Color32::WHITE))
                .open(&mut open).resizable(false).collapsible(false)
                .min_width(380.0)
                .frame(egui::Frame::window(
                    &ctx.global_style())
                    .fill(egui::Color32::from_rgb(0x0d, 0x14, 0x20))
                    .stroke(egui::Stroke::new(1.0, BORDER))
                    .corner_radius(4.0)
                    .inner_margin(egui::Margin::same(18)))
                .show(ctx, |ui| {
                    ui.set_min_width(344.0);
                    ui.label(egui::RichText::new(body).size(13.5)
                        .color(egui::Color32::from_rgb(
                            0xc4, 0xcf, 0xdd)));
                    ui.add_space(16.0);
                    ui.with_layout(egui::Layout::right_to_left(
                        egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        hover_glow(ui,
                            egui::Color32::from_rgb(0x12, 0x1a, 0x2a));
                        if ui.add(egui::Button::new(
                                egui::RichText::new("Cancel")
                                    .size(13.0))
                            .corner_radius(2.0)
                            .min_size(egui::vec2(88.0, 32.0)))
                            .clicked() {
                            self.confirm = None;
                        }
                        hover_glow(ui,
                            egui::Color32::from_rgb(0x16, 0x2c, 0x47));
                        if ui.add(egui::Button::new(
                                egui::RichText::new(go).size(13.0)
                                    .color(egui::Color32::WHITE))
                            .corner_radius(2.0)
                            .min_size(egui::vec2(160.0, 32.0)))
                            .clicked() {
                            if action == "phone-uninstall" {
                                if let Some(app) = app {
                                    self.phone_status = Some(
                                        match engine::phone_action(
                                            app, "uninstall") {
                                            Ok(m) => m,
                                            Err(e) => e,
                                        });
                                }
                            } else if self.press_action(&repo, &action) {
                                if action == "force" {
                                    diag::log(format!(
                                        "action: force update {repo} confirmed"));
                                    let _ = self.cmd.send(
                                        Cmd::ForceUpdate(repo.clone()));
                                } else if action == "uninstall" {
                                    let _ = self.cmd.send(
                                        Cmd::Uninstall(repo.clone()));
                                } else {
                                    let _ = self.cmd.send(
                                        Cmd::InstallVersion(
                                            repo.clone(),
                                            version.clone()));
                                }
                            }
                            self.confirm = None;
                        }
                    });
                });
            if !open { self.confirm = None; }
        }
    }

    /// Geometry audit: log rects/baselines/bounds and warn on
    /// >1px misalignment. Called on resize + settings open.
    fn geo_audit(&self, why: &str) {
        let fmt = |r: egui::Rect| format!(
            "({:.1},{:.1})-({:.1},{:.1})", r.min.x, r.min.y,
            r.max.x, r.max.y);
        let mut warns: Vec<String> = Vec::new();
        let mut parts: Vec<String> = Vec::new();
        if let Some((ph, ctrl, ph_base, ctrl_base, mag)) =
            self.geo_search {
            parts.push(format!(
                "search placeholder {} baseline={:.1} ctrlk {} \
                 baseline={:.1} magnifier {}",
                fmt(ph), ph_base, fmt(ctrl), ctrl_base, fmt(mag)));
            let d = (ph_base - ctrl_base).abs();
            if d > 1.0 { warns.push(format!(
                "search baseline delta {d:.1}px")); }
            let d = (mag.center().y - ph.center().y).abs();
            if d > 1.0 { warns.push(format!(
                "magnifier center delta {d:.1}px")); }
        }
        let get = |label: &str| self.hit_rects.iter()
            .find(|(l, _)| l == label).map(|(_, r)| *r);
        if let (Some(search), Some(gear)) =
            (get("search"), get("settings-gear")) {
            parts.push(format!("search field {} gear {}",
                fmt(search), fmt(gear)));
            let d = (search.center().y - gear.center().y).abs();
            if d > 1.0 { warns.push(format!(
                "search/gear center delta {d:.1}px")); }
        }
        if let Some(refresh) = get("refresh") {
            // Glyph bounds: r=6.8 arc + head, centered.
            let glyph = egui::Rect::from_center_size(
                refresh.center(), egui::vec2(17.6, 15.2));
            parts.push(format!("refresh button {} glyph {}",
                fmt(refresh), fmt(glyph)));
        }
        let filters: Vec<egui::Rect> = self.hit_rects.iter()
            .filter(|(l, _)| l.starts_with("filter-"))
            .map(|(_, r)| *r).collect();
        if filters.len() > 1 {
            let top = filters[0].min.y;
            for r in &filters {
                if (r.min.y - top).abs() > 1.0 {
                    warns.push(format!(
                        "filter top delta {:.1}px",
                        (r.min.y - top).abs()));
                }
            }
            parts.push(format!("filters {} tops={:.1}",
                filters.len(), top));
        }
        if !self.geo_menu_rows.is_empty() {
            parts.push(format!("menu rows heights={:?}",
                self.geo_menu_rows.iter()
                    .map(|h| format!("{h:.1}"))
                    .collect::<Vec<_>>()));
            let h0 = self.geo_menu_rows[0];
            for h in &self.geo_menu_rows {
                if (h - h0).abs() > 1.0 { warns.push(format!(
                    "menu row height delta {:.1}px",
                    (h - h0).abs())); }
            }
        }
        if let Some((label, btn)) = self.geo_deferred {
            parts.push(format!("deferred label {} force {}",
                fmt(label), fmt(btn)));
            let d = (label.center().y - btn.center().y).abs();
            if d > 1.0 { warns.push(format!(
                "deferred/force center delta {d:.1}px")); }
        }
        diag::log(format!("geo audit ({why}): {}",
            parts.join("; ")));
        for w in warns {
            diag::log(format!("geo audit WARN ({why}): {w}"));
        }
    }
    fn apps_grid(&mut self, ui: &mut egui::Ui, ctx: &egui::Context,
                 apps: &[AppInfo], prefs: &engine::Prefs,
                 catalog_stale: bool) {
        let query = self.search.to_lowercase();
        let mut visible: Vec<&AppInfo> = apps.iter().filter(|a| {
            let hidden = prefs.hidden.contains(&a.repo);
            let f = match self.filter {
                Filter::All => !hidden,
                Filter::Installed => a.installed && !hidden,
                Filter::Updates => a.update_needed && !hidden,
                Filter::PhoneWeb => a.platform_asset().is_none() && !hidden,
                Filter::Hidden => hidden,
            };
            f && (query.is_empty()
                || a.name.to_lowercase().contains(&query)
                || a.description.to_lowercase().contains(&query))
        }).collect();
        // Pinned first, then the chosen sort.
        let pin_rank = |a: &AppInfo| prefs.pinned.iter()
            .position(|r| r == &a.repo).unwrap_or(usize::MAX);
        visible.sort_by(|a, b| {
            pin_rank(a).cmp(&pin_rank(b)).then(match prefs.sort.as_str() {
                "name-desc" => b.name.to_lowercase()
                    .cmp(&a.name.to_lowercase()),
                "recent" => b.release_date.cmp(&a.release_date)
                    .then(a.name.to_lowercase().cmp(&b.name.to_lowercase())),
                "frequent" => prefs.launch_counts.get(&b.repo)
                    .unwrap_or(&0).cmp(prefs.launch_counts.get(&a.repo)
                    .unwrap_or(&0))
                    .then(a.name.to_lowercase().cmp(&b.name.to_lowercase())),
                "not-installed" => a.installed.cmp(&b.installed)
                    .then(a.name.to_lowercase().cmp(&b.name.to_lowercase())),
                "installed" => b.installed.cmp(&a.installed)
                    .then(a.name.to_lowercase().cmp(&b.name.to_lowercase())),
                _ => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
            })
        });
        if visible.is_empty() {
            ui.add_space(24.0);
            ui.vertical_centered(|ui| {
                ui.label(egui::RichText::new(if apps.is_empty() {
                    "Loading your apps from GitHub…"
                } else { "No apps match." }).color(MUTED).size(14.0));
            });
            return;
        }
        // Responsive grid: column count from actual available
        // width (logical points, so DPI is already accounted),
        // card width distributes the remainder so rows fill the
        // window exactly with no right-edge clipping at any size.
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
            ui.add_space(4.0);
            let avail = ui.available_width();
            let cols = if prefs.list_view { 1 } else {
                (((avail - 32.0 + 12.0) / 392.0).floor() as usize)
                    .clamp(1, 8)
            };
            let card_w = ((avail - 32.0 - 12.0 * (cols - 1) as f32)
                / cols as f32).max(280.0);
            for row in visible.chunks(cols) {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 0.0;
                    ui.add_space(16.0);
                    for (i, app) in row.iter().enumerate() {
                        if i > 0 { ui.add_space(12.0); }
                        self.card(ui, ctx, app, prefs, card_w, catalog_stale);
                    }
                });
                ui.add_space(12.0);
            }
        });
    }

    fn card(&mut self, ui: &mut egui::Ui, ctx: &egui::Context,
            app: &AppInfo, prefs: &engine::Prefs, width: f32,
            catalog_stale: bool) {
        let tex = self.icon_texture(ctx, &app.repo);
        let inner = width - 32.0;
        ui.allocate_ui_with_layout(egui::vec2(width, CARD_H),
            egui::Layout::top_down(egui::Align::Min), |ui| {
        ui.set_max_width(width);
        egui::Frame::new().fill(CARD)
            .stroke(egui::Stroke::new(1.0, BORDER))
            .corner_radius(4.0)
            .inner_margin(egui::Margin::same(16))
            .show(ui, |ui| {
            ui.set_width(inner);
            ui.set_height(CARD_INNER_H);
            ui.spacing_mut().item_spacing = egui::vec2(0.0, 0.0);
            ui.horizontal(|ui| {
                if let Some(tex) = &tex {
                    ui.add(egui::Image::new(tex)
                        .fit_to_exact_size(egui::vec2(72.0, 72.0))
                        .corner_radius(12.0));
                } else {
                    ui.allocate_space(egui::vec2(72.0, 72.0));
                }
                ui.add_space(14.0);
                ui.allocate_ui_with_layout(
                    egui::vec2((inner - 86.0).max(140.0), 72.0),
                    egui::Layout::top_down(egui::Align::Min), |ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(0.0, 3.0);
                    ui.horizontal(|ui| {
                        // Cap the name so truncation leaves
                        // room for the ··· menu on the right.
                        ui.allocate_ui_with_layout(
                            egui::vec2(
                                ((inner - 86.0).max(140.0) - 44.0)
                                    .max(80.0),
                                20.0),
                            egui::Layout::left_to_right(
                                egui::Align::Center), |ui| {
                            ui.add(egui::Label::new(
                                egui::RichText::new(&app.name)
                                    .size(16.0).strong()
                                    .color(egui::Color32::WHITE))
                                .truncate())
                                .on_hover_text(&app.name);
                        });
                        ui.with_layout(egui::Layout::right_to_left(
                            egui::Align::Center), |ui| {
                            let _ = ui.menu_button("···", |ui| {
                                // Cleaner menu: taller rows,
                                // real padding, grouped sections.
                                ui.set_min_width(240.0);
                                ui.spacing_mut().item_spacing =
                                    egui::vec2(0.0, 2.0);
                                ui.spacing_mut().button_padding =
                                    egui::vec2(10.0, 7.0);
                                ui.style_mut().visuals.widgets
                                    .inactive.weak_bg_fill =
                                    egui::Color32::TRANSPARENT;
                                let pinned = prefs.pinned.contains(&app.repo);
                                let hidden = prefs.hidden.contains(&app.repo);
                                if app.installed {
                                    let row = ui.button("Open");
                                    self.geo_menu_rows =
                                        vec![row.rect.height()];
                                    if row.clicked() {
                                    if app.is_self() {
                                        self.detail = Some(app.repo.clone());
                                    } else {
                                        self.open_counted(app, prefs);
                                    }
                                    ui.close();
                                    }
                                }
                                let row_rel = ui.button("Release notes");
                                self.geo_menu_rows.push(row_rel.rect.height());
                                if row_rel.clicked() {
                                    self.detail = Some(app.repo.clone());
                                    ui.close();
                                }
                                if app.installed
                                    && ui.button("Send log").clicked() {
                                    diag::log(format!(
                                        "action: send log {}", app.name));
                                    match logexport::send_log_url(app) {
                                        Ok(url) => {
                                            engine::open_url_quiet(&url,
                                                &format!("send log {}",
                                                    app.repo));
                                            self.status_note = format!(
                                                "Opened a GitHub issue draft for {} — review it and submit.",
                                                app.name);
                                        }
                                        Err(e) => self.status_note = format!(
                                            "Send log failed: {e}"),
                                    }
                                    ui.close();
                                }
                                ui.menu_button("Choose version", |ui| {
                                    ui.spacing_mut().item_spacing =
                                        egui::vec2(0.0, 2.0);
                                    ui.spacing_mut().button_padding =
                                        egui::vec2(10.0, 7.0);
                                    if app.releases.is_empty() {
                                        ui.label("No releases");
                                    }
                                    for rel in &app.releases {
                                        let cur = rel.version == app.version;
                                        let label = format!("v{}{}",
                                            rel.version,
                                            if cur { "  (latest)" } else { "" });
                                        if ui.button(label).clicked() {
                                            let down = !app.installed_version.is_empty()
                                                && catalog::version_tuple(&rel.version)
                                                    < catalog::version_tuple(
                                                        &app.installed_version);
                                            if down {
                                                self.confirm = Some((
                                                    app.repo.clone(),
                                                    "downgrade".into(),
                                                    rel.version.clone()));
                                            } else if self.press_action(
                                                &app.repo, "install") {
                                                let _ = self.cmd.send(
                                                    Cmd::InstallVersion(
                                                        app.repo.clone(),
                                                        rel.version.clone()));
                                            }
                                            ui.close();
                                        }
                                    }
                                });
                                if ui.button(if pinned {
                                    "Unpin from top" } else { "Pin to top" })
                                    .clicked() {
                                    let repo = app.repo.clone();
                                    self.save_pref(|p| {
                                        if pinned {
                                            p.pinned.retain(|r| r != &repo);
                                        } else {
                                            p.pinned.insert(0, repo);
                                        }
                                    });
                                    ui.close();
                                }
                                if ui.button("Launch options…").clicked() {
                                    self.launch_opts = Some((
                                        app.repo.clone(),
                                        prefs.launch_args.get(&app.repo)
                                            .cloned().unwrap_or_default()));
                                    ui.close();
                                }
                                #[cfg(target_os = "macos")]
                                let show_label = "Show in Finder";
                                #[cfg(not(target_os = "macos"))]
                                let show_label = "Show in Explorer";
                                if app.installed
                                    && ui.button(show_label).clicked() {
                                    engine::show_in_file_manager(app);
                                    ui.close();
                                }
                                if app.installed && ui.button(
                                    "Add desktop shortcut").clicked() {
                                    match engine::add_desktop_shortcut(app) {
                                        Ok(()) => self.status_note = format!(
                                            "Desktop shortcut added for {}",
                                            app.name),
                                        Err(e) => self.status_note = format!(
                                            "Shortcut failed: {e}"),
                                    }
                                    ui.close();
                                }
                                ui.add_space(4.0);
                                ui.separator();
                                ui.add_space(4.0);
                                // Phone/web (QR) apps have no
                                // local install to auto-update.
                                let mut auto = prefs.auto_for(&app.repo);
                                if app.platform_asset().is_some()
                                    && ui.checkbox(&mut auto,
                                    "Automatic updates").changed() {
                                    let repo = app.repo.clone();
                                    self.save_pref(|p| {
                                        p.auto_update.insert(repo, auto);
                                    });
                                }
                                if app.platform_asset().is_some()
                                    && ui.add_enabled(
                                        !self.action_locked(&app.repo),
                                        egui::Button::new("Reinstall"))
                                        .clicked()
                                    && self.press_action(
                                        &app.repo, "reinstall") {
                                    let _ = self.cmd.send(
                                        Cmd::Install(app.repo.clone()));
                                    ui.close();
                                }
                                if app.installed && !app.is_self() {
                                    let red = egui::RichText::new("Uninstall…")
                                        .color(egui::Color32::from_rgb(
                                            0xe5, 0x4d, 0x4d));
                                    if ui.button(red).clicked() {
                                        self.confirm = Some((
                                            app.repo.clone(),
                                            "uninstall".into(),
                                            String::new()));
                                        ui.close();
                                    }
                                }
                                ui.add_space(4.0);
                                ui.separator();
                                ui.add_space(4.0);
                                if !app.homepage.is_empty()
                                    && ui.button("Website").clicked() {
                                    engine::open_url(&app.homepage);
                                    ui.close();
                                }
                                if ui.button("GitHub repository").clicked() {
                                    engine::open_url(&app.html_url);
                                    ui.close();
                                }
                                if ui.button("All releases").clicked() {
                                    engine::open_url(&format!(
                                        "{}/releases", app.html_url));
                                    ui.close();
                                }
                                ui.separator();
                                if ui.button(if hidden {
                                    "Unhide App" } else { "Hide App" })
                                    .clicked() {
                                    let repo = app.repo.clone();
                                    self.save_pref(|p| {
                                        if hidden {
                                            p.hidden.retain(|r| r != &repo);
                                        } else {
                                            p.hidden.push(repo);
                                        }
                                    });
                                    ui.close();
                                }
                            });
                        });
                    });
                    ui.add(egui::Label::new(egui::RichText::new(
                        short_desc(&app.description))
                        .size(13.0).color(MUTED)).truncate());
                    ui.add_space(8.0);
                    // One clean row, no extra card height:
                    // left = when this copy was last updated
                    // here ("Updated Dec 28, 3:29 PM", or
                    // "Installed …" for the exe-mtime fallback;
                    // byline when unknown), right = version
                    // with the installed patch's publish time
                    // ("v2.9.0 · patch Dec 28, 3:21 PM").
                    // Both truncate instead of overlapping.
                    ui.horizontal(|ui| {
                        let updated = catalog::updated_label(
                            app.last_updated_epoch,
                            app.last_updated_from_mtime);
                        let left = if updated.is_empty() {
                            "By Shawn Rodis".to_string()
                        } else { updated };
                        ui.add(egui::Label::new(
                            egui::RichText::new(left)
                                .size(11.5).color(MUTED)).truncate());
                        ui.with_layout(egui::Layout::right_to_left(
                            egui::Align::Center), |ui| {
                            let patch = catalog::patch_label(
                                app.patch_epoch);
                            let patch = if patch.is_empty() {
                                String::new()
                            } else { format!(" · {patch}") };
                            let (label, color) = if app.update_needed {
                                // No bare "?": some installers
                                // record no version anywhere.
                                (if app.installed_version.is_empty() {
                                    format!("Update available · {}",
                                        app.version)
                                } else {
                                    format!("Update · {}{patch} → {}",
                                        app.installed_version, app.version)
                                },
                                 egui::Color32::from_rgb(0xf0, 0xb4, 0x29))
                            } else if app.installed
                                && (app.update_unknown
                                    || catalog_stale) {
                                // Stale catalog / unprovable
                                // copy: unknown, never current.
                                (format!("v{}{patch} · status unknown",
                                    if app.installed_version.is_empty() {
                                        app.version.clone()
                                    } else { app.installed_version.clone() }),
                                 egui::Color32::from_rgb(0xf0, 0xb4, 0x29))
                            } else if app.installed {
                                (format!("v{}{patch}",
                                    if app.installed_version.is_empty() {
                                        app.version.clone()
                                    } else { app.installed_version.clone() }),
                                 CYAN)
                            } else if !app.version.is_empty() {
                                (format!("Available · {}",
                                    app.version), MUTED)
                            } else { ("No release yet".into(), MUTED) };
                            ui.add(egui::Label::new(
                                egui::RichText::new(label)
                                    .size(11.5).color(color))
                                .truncate());
                        });
                    });
                });
            });
            // Last update outcome ("Updated · relaunch
            // confirmed/failed") stays on the card until the
            // next update is owed; it is not busy state, so
            // the Open button below remains available.
            ui.add_space(8.0);
            // Fixed one-line slot, reserved even when empty.
            ui.allocate_ui_with_layout(
                egui::vec2(inner, CARD_NOTE_H),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.set_max_width(inner);
                    if !app.note.is_empty() {
                        let color = if app.note.contains("failed") {
                            egui::Color32::from_rgb(0xf0, 0xb4, 0x29)
                        } else { CYAN };
                        ui.add(egui::Label::new(
                            egui::RichText::new(&app.note)
                                .size(12.5).color(color))
                            .truncate())
                            .on_hover_text(&app.note);
                    }
                });
            ui.add_space(12.0);
            // Bottom action row: download size left of the button
            // (installs only), button fills the rest of the card
            // width exactly — no inset.
            let locked = self.action_locked(&app.repo);
            if locked && app.busy.is_empty() {
                // Pressed, engine has not reported progress
                // yet: disabled button with progress, no
                // second press possible.
                ui.allocate_ui_with_layout(
                    egui::vec2(inner, CARD_ACTION_H),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                    ui.spinner();
                    ui.add_space(8.0);
                    ui.add_enabled(false, egui::Button::new(
                        egui::RichText::new("Updating…")
                            .size(13.0).color(CYAN))
                        .corner_radius(2.0)
                        .min_size(egui::vec2(inner - 40.0, CARD_ACTION_H)));
                    });
            } else if !app.busy.is_empty() {
                ui.allocate_ui_with_layout(
                    egui::vec2(inner, CARD_ACTION_H),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                    if app.busy.starts_with("Update deferred") {
                        // Cap the label so truncation leaves
                        // room for Force update on the right.
                        let mut deferred_rect = egui::Rect::NOTHING;
                        ui.allocate_ui_with_layout(
                            egui::vec2((inner - 120.0).max(80.0),
                                       CARD_ACTION_H),
                            egui::Layout::left_to_right(
                                egui::Align::Center), |ui| {
                            deferred_rect = ui.add(
                                egui::Label::new(
                                    egui::RichText::new(&app.busy)
                                        .size(12.5).color(MUTED))
                                    .truncate())
                                .on_hover_text(&app.busy).rect;
                        });
                        // Subtle outlined button, right-aligned
                        // with the card edge — not a solid block.
                        ui.with_layout(egui::Layout::right_to_left(
                            egui::Align::Center), |ui| {
                            hover_glow(ui,
                                egui::Color32::from_rgb(0x12, 0x1a, 0x2a));
                            let btn = egui::Button::new(
                                egui::RichText::new("Force update")
                                    .size(12.5)
                                    .color(egui::Color32::from_rgb(
                                        0xd6, 0xde, 0xe8)))
                                .corner_radius(2.0)
                                .min_size(egui::vec2(104.0, 28.0));
                            let resp = ui.add(btn);
                            self.geo_deferred = Some(
                                (deferred_rect, resp.rect));
                            self.reg_hit(
                                &format!("card:{}:Force update",
                                    app.repo),
                                resp.rect);
                            if resp.clicked() {
                                diag::log(format!(
                                    "action: card {} Force update",
                                    app.repo));
                                self.confirm = Some((app.repo.clone(),
                                    "force".into(), String::new()));
                            }
                        });
                    } else {
                        ui.spinner();
                        ui.add_space(8.0);
                        ui.add(egui::Label::new(
                            egui::RichText::new(&app.busy)
                                .size(13.0).color(CYAN))
                            .truncate())
                            .on_hover_text(&app.busy);
                    }
                });
            } else {
                let (label, fill, show_size) =
                    if app.platform_asset().is_some() {
                        if app.update_needed
                            && app.note.starts_with("Update failed") {
                            ("Retry update".to_string(), egui::Color32::from_rgb(0x1d, 0x4e, 0x89), true)
                        } else if app.update_needed {
                            ("Update".to_string(), egui::Color32::from_rgb(0x1d, 0x4e, 0x89), true)
                        } else if app.installed {
                            ("Open".to_string(), egui::Color32::from_rgb(0x12, 0x1a, 0x2a), false)
                        } else {
                            ("Install".to_string(), egui::Color32::from_rgb(0x12, 0x1a, 0x2a), true)
                        }
                    } else if app.android.is_some() && !app.web_url.is_empty() {
                        ("Get it on your phone / web".to_string(),
                         egui::Color32::from_rgb(0x12, 0x1a, 0x2a), true)
                    } else if app.android.is_some() {
                        ("Get it on your phone".to_string(),
                         egui::Color32::from_rgb(0x12, 0x1a, 0x2a), true)
                    } else if !app.web_url.is_empty() {
                        ("Open web version".to_string(),
                         egui::Color32::from_rgb(0x12, 0x1a, 0x2a), true)
                    } else {
                        // Windows-only on a Mac (Picket,
                        // Utility Closet): name it, never
                        // offer Install or a fake web link.
                        (app.platform_verdict().1,
                         egui::Color32::from_rgb(0x12, 0x1a, 0x2a), false)
                    };
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 0.0;
                    // Measure the size text and reserve exactly
                    // that + gap: the fixed 68px slot was narrower
                    // than the rendered text, so the button painted
                    // over its tail ("11.3 MB" clipped).
                    let size_text = if show_size
                        && !app.size_label().is_empty() {
                        format!("↓ {}", app.size_label())
                    } else { String::new() };
                    let size_w = if size_text.is_empty() { 0.0 } else {
                        let text_w = ui.fonts_mut(|f| f.layout_no_wrap(
                            size_text.clone(),
                            egui::FontId::proportional(12.0), MUTED)
                            .size().x);
                        let reserve = text_w.ceil() + 12.0;
                        let (rect, _) = ui.allocate_exact_size(
                            egui::vec2(reserve, 38.0),
                            egui::Sense::hover());
                        ui.painter().text(
                            egui::pos2(rect.min.x, rect.center().y),
                            egui::Align2::LEFT_CENTER, &size_text,
                            egui::FontId::proportional(12.0), MUTED);
                        reserve
                    };
                    let btn_w = (inner - size_w).max(80.0);
                    hover_glow(ui, fill);
                    let btn = egui::Button::new(
                        egui::RichText::new(&label).size(14.0))
                        .corner_radius(2.0)
                        .min_size(egui::vec2(btn_w, 38.0));
                    let resp = ui.add_sized(
                        egui::vec2(btn_w, 38.0), btn);
                    self.reg_hit(&format!("card:{}:{label}", app.repo),
                        resp.rect);
                    if resp.clicked() {
                        diag::log(format!(
                            "action: card {} button '{label}' installed={} update_needed={}",
                            app.repo, app.installed, app.update_needed));
                        if app.platform_asset().is_some() {
                            if app.installed && !app.update_needed {
                                if app.is_self() {
                                    self.detail = Some(app.repo.clone());
                                } else {
                                    self.open_counted(app, prefs);
                                }
                            } else if self.press_action(
                                &app.repo, &label) {
                                let _ = self.cmd.send(
                                    Cmd::Install(app.repo.clone()));
                            }
                        } else {
                            self.detail = Some(app.repo.clone());
                        }
                    }
                });
            }
        });
        });
    }

    fn detail_window(&mut self, ctx: &egui::Context, app: &AppInfo,
                     prefs: &engine::Prefs) {
        let tex = self.icon_texture(ctx, &app.repo);
        let mut open = true;
        egui::Window::new(&app.name)
            .open(&mut open)
            .default_width(520.0)
            .frame(egui::Frame::new()
                .fill(egui::Color32::from_rgb(0x12, 0x1a, 0x2a))
                .stroke(egui::Stroke::new(1.0, BORDER))
                .corner_radius(8.0)
                .inner_margin(egui::Margin::same(16)))
            .show(ctx, |ui| {
            ui.horizontal(|ui| {
                if let Some(tex) = &tex {
                    ui.add(egui::Image::new(tex)
                        .fit_to_exact_size(egui::vec2(72.0, 72.0))
                        .corner_radius(12.0));
                }
                ui.vertical(|ui| {
                    ui.label(egui::RichText::new(&app.name)
                        .size(18.0).strong());
                    ui.label(egui::RichText::new(&app.description)
                        .size(12.0).color(MUTED));
                    ui.label(egui::RichText::new(format!(
                        "Latest v{} · {}{}", app.version,
                        app.size_label(),
                        if app.installed {
                            format!(" · Installed {}",
                                if app.installed_version.is_empty() {
                                    "(version unknown)".into()
                                } else {
                                    format!("v{}", app.installed_version)
                                })
                        } else { String::new() }))
                        .size(12.0).color(CYAN));
                });
            });
            ui.add_space(10.0);
            ui.horizontal_wrapped(|ui| {
                if app.platform_asset().is_some() {
                    if app.installed && !app.update_needed && !app.is_self()
                        && ui.button("Open").clicked() {
                        self.open_counted(app, prefs);
                    }
                    let locked = self.action_locked(&app.repo);
                    let label = if locked { "Updating…" }
                        else if app.note.starts_with("Update failed") {
                            "Retry update"
                        } else if app.update_needed { "Update now" }
                        else if app.installed { "Reinstall / patch" }
                        else { "Install" };
                    if ui.add_enabled(!locked,
                        egui::Button::new(label)).clicked()
                        && self.press_action(&app.repo, label) {
                        let _ = self.cmd.send(Cmd::Install(app.repo.clone()));
                    }
                    if app.installed && !app.is_self()
                        && ui.add_enabled(!locked,
                            egui::Button::new("Uninstall")).clicked()
                        && self.press_action(&app.repo, "uninstall") {
                        let _ = self.cmd.send(
                            Cmd::Uninstall(app.repo.clone()));
                    }
                }
                let (supported, reason) = app.platform_verdict();
                if !supported {
                    ui.label(egui::RichText::new(&reason)
                        .size(12.5).color(MUTED));
                }
                if !app.web_url.is_empty()
                    && ui.button("Open web version").clicked() {
                    engine::open_url(&app.web_url);
                }
                if ui.button("View on GitHub").clicked() {
                    engine::open_url(&app.html_url);
                }
                let mut auto = prefs.auto_for(&app.repo);
                if app.platform_asset().is_some()
                    && ui.checkbox(&mut auto,
                        "Automatic updates").changed() {
                    if let Ok(mut s) = self.shared.lock() {
                        s.prefs.auto_update.insert(app.repo.clone(), auto);
                        engine::save_prefs(&s.prefs);
                    }
                }
            });
            if app.android.is_some() || app.platform_asset().is_none() {
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    draw_qr(ui, &app.qr_url(), 150.0);
                    ui.vertical(|ui| {
                        ui.label(egui::RichText::new(
                            if app.android.is_some() {
                                "Scan with your phone to download"
                            } else { "Scan to open on your phone" })
                            .size(12.5).strong());
                        ui.label(egui::RichText::new(
                            truncate(&app.qr_url(), 64))
                            .size(11.0).color(MUTED));
                        if ui.button("Copy link").clicked() {
                            ctx.copy_text(app.qr_url());
                        }
                        let paired =
                            engine::phone_pairing_state();
                        let can_send = (app.android.is_some()
                            || !app.web_url.is_empty())
                            && paired != Some(false);
                        let send = ui.add_enabled(can_send,
                            egui::Button::new(
                                "Send to phone"))
                            .on_disabled_hover_text(
                                if paired == Some(false) {
                                    "No phone paired with Homestead on this computer — pair in Companion first"
                                } else {
                                    "No Android or web version to send"
                                })
                            .on_hover_text(
                                "Needs a phone paired with Homestead on this computer; you confirm on the phone");
                        if send.clicked() {
                            self.phone_status = Some(
                                match engine::send_to_phone(app) {
                                    Ok(m) => m,
                                    Err(e) => e,
                                });
                        }
                        // Reverse manage: check what's on
                        // the paired phone, then open /
                        // reinstall / uninstall there.
                        // Every action prompts on the
                        // phone; unpaired disables with
                        // the reason above.
                        if let Some((installed, version,
                                     build, _at)) =
                            engine::phone_app_state(&app.repo) {
                            ui.label(egui::RichText::new(
                                if installed {
                                    format!("On your phone: v{version} build {build}")
                                } else {
                                    "On your phone: not installed".into()
                                })
                                .size(11.5).color(CYAN));
                        }
                        ui.horizontal_wrapped(|ui| {
                            let manage = paired != Some(false);
                            for (label, act) in [
                                ("Check phone", "status"),
                                ("Open on phone", "open"),
                                ("Reinstall on phone",
                                 "reinstall"),
                            ] {
                                let btn = ui.add_enabled(
                                    manage && (act == "status"
                                        || app.android.is_some()),
                                    egui::Button::new(label))
                                    .on_disabled_hover_text(
                                        "No phone paired with Homestead on this computer — pair in Companion first")
                                    .on_hover_text(
                                        "Needs a phone paired with Homestead on this computer; you confirm on the phone");
                                if btn.clicked() {
                                    self.phone_status = Some(
                                        match engine::phone_action(
                                            app, act) {
                                            Ok(m) => m,
                                            Err(e) => e,
                                        });
                                }
                            }
                            let un = ui.add_enabled(
                                manage && app.android.is_some(),
                                egui::Button::new(
                                    "Uninstall from phone"))
                                .on_disabled_hover_text(
                                    "No phone paired with Homestead on this computer — pair in Companion first");
                            if un.clicked() {
                                self.confirm = Some((
                                    app.repo.clone(),
                                    "phone-uninstall".into(),
                                    String::new()));
                            }
                        });
                        ui.label(egui::RichText::new(
                            if paired == Some(false) {
                                "No phone paired with Homestead on this computer — pair in Companion (Accounts tab), then Send to phone works. Nothing installs without your confirmation on the phone."
                            } else {
                                "Send to phone needs a phone paired with Homestead on this computer; nothing installs without your confirmation on the phone."
                            })
                            .size(11.0).color(MUTED));
                        if let Some(status) = engine::last_phone_status()
                            .as_ref().or(self.phone_status.as_ref()) {
                            ui.label(egui::RichText::new(status)
                                .size(11.5).color(CYAN));
                        }
                    });
                });
            }
            if !app.notes.trim().is_empty() {
                ui.add_space(10.0);
                ui.label(egui::RichText::new("Release notes")
                    .size(13.0).strong());
                egui::ScrollArea::vertical().max_height(220.0)
                    .show(ui, |ui| {
                        render_markdown(ui, app.notes.trim());
                    });
            }
        });
        if !open { self.detail = None; }
    }

    /// Settings as a full-window page (back arrow + heading
    /// live in the top bar): category nav left, controls
    /// center, runtime/what's-new right, centered column,
    /// scrolls when the window is short. Replaces the old
    /// floating overlay window.
    fn settings_page(&mut self, ui: &mut egui::Ui,
                     ctx: &egui::Context, status: &str) {
        // Capture-all crops this rect per category.
        self.settings_rect = Some(ui.max_rect());
        self.screenshot_ppp = ctx.pixels_per_point();
        let prefs = self.shared.lock().map(|s| s.prefs.clone())
            .unwrap_or_default();
        let mut new_prefs = prefs.clone();
        #[cfg(target_os = "macos")]
        let (start_label, start_desc, boot_label, boot_desc, hide_note) = (
            "Start at login",
            "Opens Launching Reality when you sign in.",
            "Boot minimized to the menu bar",
            "Starts hidden; open or quit it from the menu bar icon.",
            "Closing the window hides to the menu bar. Updates keep \
             installing in the background, this launcher included.");
        #[cfg(not(target_os = "macos"))]
        let (start_label, start_desc, boot_label, boot_desc, hide_note) = (
            "Start with Windows",
            "Opens Launching Reality when you sign in.",
            "Boot minimized to the tray",
            "Starts hidden; open or quit it from the tray icon.",
            "Closing the window hides to the tray. Updates keep \
             installing in the background, this launcher included.");
        let tab = self.settings_tab.min(3);
        // Storage tab: measure installed app folders once per
        // settings open (recursive, capped walk).
        if tab == 2 && self.storage_sizes.is_empty() {
            let apps = self.shared.lock()
                .map(|s| s.apps.clone()).unwrap_or_default();
            for app in apps.iter().filter(|a| a.installed
                && !a.exe_path.is_empty()) {
                if let Some(dir) = std::path::Path::new(&app.exe_path)
                    .parent() {
                    self.storage_sizes.insert(app.repo.clone(),
                        dir_size_capped(dir, 20000));
                }
            }
            diag::log(format!("settings storage: measured {} apps",
                self.storage_sizes.len()));
        }
        let storage_apps: Vec<(String, String, u64)> = if tab == 2 {
            let mut v: Vec<_> = self.shared.lock()
                .map(|s| s.apps.iter().filter(|a| a.installed)
                    .map(|a| (a.name.clone(),
                        a.installed_version.clone(),
                        *self.storage_sizes.get(&a.repo)
                            .unwrap_or(&0))).collect())
                .unwrap_or_default();
            v.sort_by(|a, b| b.2.cmp(&a.2));
            v
        } else { Vec::new() };
        let whats_new: String = self.shared.lock().ok()
            .and_then(|s| s.apps.iter().find(|a| a.is_self())
                .map(|a| a.notes.clone())).unwrap_or_default();
        let mut clicked_tab: Option<usize> = None;
        let avail_w = ui.available_width();
        let page_w = (avail_w - 32.0).min(1060.0).max(320.0);
        let nav_w = 170.0;
        let side_w = 250.0;
        let main_w = (page_w - nav_w - side_w - 28.0).max(260.0);
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
            ui.add_space(14.0);
            ui.horizontal_top(|ui| {
                ui.add_space(((avail_w - page_w) / 2.0).max(16.0));
                ui.vertical(|ui| {
                ui.set_width(page_w);
                ui.horizontal_top(|ui| {
                // ---- left nav
                ui.vertical(|ui| {
                    ui.set_width(nav_w);
                    for (i, name) in ["General", "Updates", "Storage", "Diagnostics"]
                        .iter().enumerate() {
                        let selected = tab == i;
                        let fill = if selected {
                            egui::Color32::from_rgb(0x16, 0x20, 0x33)
                        } else { egui::Color32::TRANSPARENT };
                        let r = egui::Frame::new().fill(fill)
                            .inner_margin(egui::Margin::symmetric(10, 7))
                            .show(ui, |ui| {
                                ui.set_width(nav_w - 20.0);
                                ui.label(egui::RichText::new(*name)
                                    .size(13.0).color(if selected {
                                        egui::Color32::WHITE
                                    } else { MUTED }));
                            }).response
                            .interact(egui::Sense::click());
                        if selected {
                            let rect = r.rect;
                            ui.painter().line_segment(
                                [egui::pos2(rect.left(), rect.bottom()),
                                 egui::pos2(rect.right(), rect.bottom())],
                                egui::Stroke::new(2.0, CYAN));
                        }
                        self.reg_hit(
                            &format!("settings-tab-{name}"), r.rect);
                        if r.clicked() { clicked_tab = Some(i); }
                    }
                });
                ui.add_space(10.0);
                // ---- main panel
                ui.vertical(|ui| {
                    ui.set_width(main_w);
                    egui::Frame::new().fill(CARD)
                        .stroke(egui::Stroke::new(1.0, BORDER))
                        .inner_margin(egui::Margin::same(14))
                        .show(ui, |ui| {
                        ui.set_width(main_w - 28.0);
                        match tab {
                        0 => {
                            setting_row(ui, start_label, start_desc,
                                &mut new_prefs.start_with_windows);
                            ui.separator();
                            setting_row(ui, boot_label, boot_desc,
                                &mut new_prefs.boot_minimized);
                            ui.separator();
                            ui.label(egui::RichText::new(hide_note)
                                .size(11.0).color(MUTED));
                            ui.add_space(10.0);
                            ui.horizontal(|ui| {
                                if ui.button("Capture screenshots")
                                    .clicked() {
                                    diag::log("action: capture screenshots");
                                    self.show_settings = false;
                                    self.screenshot_arm = true;
                                    ctx.request_repaint();
                                }
                                ui.label(egui::RichText::new(
                                    "Main + every settings category, \
                                     one tall PNG in Downloads.")
                                    .color(MUTED).size(11.0));
                            });
                        }
                        1 => {
                            ui.horizontal(|ui| {
                                if ui.button("Check for updates")
                                    .clicked() {
                                    diag::log("action: settings Check for updates -> CheckNow");
                                    let _ = self.cmd.send(Cmd::CheckNow);
                                }
                                if ui.button("Reinstall / patch")
                                    .clicked() {
                                    diag::log("action: settings Reinstall / patch -> ReinstallSelf");
                                    let _ = self.cmd
                                        .send(Cmd::ReinstallSelf);
                                }
                            });
                            ui.label(egui::RichText::new(status)
                                .size(11.5).color(MUTED));
                            ui.add_space(6.0);
                            ui.separator();
                            setting_row(ui, "Always force update",
                                "Apps in use are closed, updated, and \
                                 reopened automatically instead of \
                                 waiting. Per-app Automatic updates \
                                 still applies.",
                                &mut new_prefs.always_force_update);
                            ui.separator();
                            setting_row(ui, "Server mode",
                                "Quiet: checks every 30 minutes \
                                 instead of about every 5.",
                                &mut new_prefs.server_mode);
                        }
                        2 => {
                            let total: u64 = storage_apps.iter()
                                .map(|a| a.2).sum();
                            ui.horizontal(|ui| {
                                ui.label(egui::RichText::new(format!(
                                    "{} in total", fmt_bytes(total)))
                                    .size(13.0).strong()
                                    .color(egui::Color32::WHITE));
                                ui.with_layout(
                                    egui::Layout::right_to_left(
                                        egui::Align::Center), |ui| {
                                    ui.label(egui::RichText::new(
                                        format!("{} installed",
                                            storage_apps.len()))
                                        .size(11.0).color(MUTED));
                                });
                            });
                            ui.add_space(6.0);
                            for (name, version, size) in &storage_apps {
                                ui.separator();
                                ui.horizontal(|ui| {
                                    ui.label(egui::RichText::new(
                                        if version.is_empty() {
                                            name.clone()
                                        } else {
                                            format!("{name}  {version}")
                                        }).size(12.5));
                                    ui.with_layout(
                                        egui::Layout::right_to_left(
                                            egui::Align::Center), |ui| {
                                        ui.label(egui::RichText::new(
                                            fmt_bytes(*size))
                                            .size(11.5).color(MUTED));
                                    });
                                });
                            }
                            ui.add_space(6.0);
                            ui.label(egui::RichText::new(
                                "Measured from each app's install                                  folder.")
                                .size(11.0).color(MUTED));
                        }
                        _ => {
                            let mut diag_on = diag::enabled();
                            if setting_row(ui, "Diagnostics logging",
                                "Records what the launcher does so \
                                 problems can be diagnosed from the log.",
                                &mut diag_on) {
                                diag::set_enabled(diag_on);
                            }
                            ui.separator();
                            ui.horizontal(|ui| {
                                if ui.button("Send log").clicked() {
                                    diag::log("action: send log (settings)");
                                    engine::open_url_quiet(
                                        &logexport::send_own_log_url(),
                                        "send log LaunchingReality");
                                    self.status_note =
                                        "Opened a GitHub issue draft — review it and submit."
                                            .into();
                                }
                                if ui.button("Export all logs").clicked() {
                                    diag::log("action: export all logs");
                                    let apps = self.shared.lock()
                                        .map(|s| s.apps.clone())
                                        .unwrap_or_default();
                                    match logexport::export_logs(
                                        &apps, "all") {
                                        Ok(p) => self.status_note =
                                            format!("Log zip saved: {}",
                                                p.display()),
                                        Err(e) => self.status_note =
                                            format!("Log export failed: {e}"),
                                    }
                                }
                                if ui.button("Copy log").clicked() {
                                    let text = diag::copy_log_text();
                                    diag::log(format!(
                                        "action: copy log chars={} newest-lines",
                                        text.len()));
                                    ctx.copy_text(text);
                                    self.status_note =
                                        "Log copied (newest lines).".into();
                                }
                            });
                            ui.label(egui::RichText::new(
                                "Send log opens a prefilled GitHub \
                                 issue (sanitized, newest lines). \
                                 Export: one zip in Downloads, every \
                                 installed app's log + crash log.")
                                .color(MUTED).size(11.0));
                            ui.add_space(6.0);
                            ui.label(egui::RichText::new(
                                diag::log_path().display().to_string())
                                .color(MUTED).size(11.0));
                        }
                        }
                    });
                    ui.add_space(8.0);
                    ui.label(egui::RichText::new(format!(
                        "Launching Reality v{} — keeps Shawn's apps \
                         installed and up to date.", catalog::VERSION))
                        .color(MUTED).size(11.0));
                });
                ui.add_space(10.0);
                // ---- runtime & folders
                ui.vertical(|ui| {
                    ui.set_width(side_w);
                    egui::Frame::new().fill(CARD)
                        .stroke(egui::Stroke::new(1.0, BORDER))
                        .inner_margin(egui::Margin::same(14))
                        .show(ui, |ui| {
                        ui.set_width(side_w - 28.0);
                        if tab == 1 {
                            ui.label(egui::RichText::new(format!(
                                "What's new in {}", catalog::VERSION))
                                .size(13.0).strong()
                                .color(egui::Color32::WHITE));
                            ui.add_space(8.0);
                            let notes: String = whats_new.chars()
                                .take(700).collect();
                            ui.label(egui::RichText::new(
                                if notes.trim().is_empty() {
                                    "Release notes load with the catalog."
                                        .to_string()
                                } else { notes })
                                .size(11.0).color(MUTED));
                            ui.add_space(10.0);
                            if ui.button("Full release notes").clicked() {
                                diag::log("action: settings Full release notes");
                                engine::open_url_quiet(
                                    "https://github.com/shawnrodis/LaunchingReality/releases",
                                    "release notes");
                            }
                        } else {
                        ui.label(egui::RichText::new("Runtime & folders")
                            .size(13.0).strong()
                            .color(egui::Color32::WHITE));
                        ui.add_space(8.0);
                        status_row(ui, "Tray status", "Active");
                        status_row(ui, start_label,
                            if new_prefs.start_with_windows {
                                "On" } else { "Off" });
                        status_row(ui, "Always force update",
                            if new_prefs.always_force_update {
                                "On" } else { "Off" });
                        ui.add_space(8.0);
                        let program_dir = std::env::current_exe().ok()
                            .and_then(|p| p.parent()
                                .map(|d| d.to_path_buf()))
                            .unwrap_or_default();
                        ui.label(egui::RichText::new("Program folder")
                            .size(11.5).strong());
                        ui.label(egui::RichText::new(
                            program_dir.display().to_string())
                            .size(10.5).color(MUTED));
                        ui.add_space(6.0);
                        ui.label(egui::RichText::new("Config & logs")
                            .size(11.5).strong());
                        ui.label(egui::RichText::new(
                            diag::app_dir().display().to_string())
                            .size(10.5).color(MUTED));
                        ui.add_space(10.0);
                        ui.horizontal(|ui| {
                            if ui.button("Open config").clicked() {
                                diag::log("action: settings Open config");
                                engine::open_folder(&diag::app_dir(),
                                    "config");
                            }
                            if ui.button("Open logs").clicked() {
                                diag::log("action: settings Open logs");
                                engine::open_folder(&diag::app_dir(),
                                    "logs");
                            }
                        });
                        }
                    });
                });
                });
                });
            });
            ui.add_space(14.0);
            });
        if let Some(i) = clicked_tab {
            if i != self.settings_tab {
                diag::log(format!("action: settings tab -> {i}"));
                self.settings_tab = i;
            }
        }
        if new_prefs.start_with_windows != prefs.start_with_windows
            || new_prefs.boot_minimized != prefs.boot_minimized
            || new_prefs.server_mode != prefs.server_mode
            || new_prefs.always_force_update != prefs.always_force_update {
            diag::log(format!(
                "settings: start_with_windows={} boot_minimized={} server_mode={} always_force_update={}",
                new_prefs.start_with_windows, new_prefs.boot_minimized,
                new_prefs.server_mode, new_prefs.always_force_update));
            if let Ok(mut s) = self.shared.lock() {
                s.prefs.start_with_windows = new_prefs.start_with_windows;
                s.prefs.boot_minimized = new_prefs.boot_minimized;
                s.prefs.server_mode = new_prefs.server_mode;
                s.prefs.always_force_update = new_prefs.always_force_update;
                engine::save_prefs(&s.prefs);
            }
            engine::reconcile_autostart(&new_prefs);
        }
    }

}

/// One settings row: bold label + muted description left,
/// toggle switch right. Returns true when toggled.
fn setting_row(ui: &mut egui::Ui, label: &str, desc: &str,
               value: &mut bool) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.vertical(|ui| {
            ui.set_width(ui.available_width() - 56.0);
            ui.label(egui::RichText::new(label).size(13.0).strong()
                .color(egui::Color32::WHITE));
            ui.label(egui::RichText::new(desc).size(11.0)
                .color(MUTED));
        });
        if toggle_switch(ui, value) {
            diag::log(format!("action: settings toggle {label} -> {value}"));
            changed = true;
        }
    });
    ui.add_space(6.0);
    changed
}

fn status_row(ui: &mut egui::Ui, label: &str, value: &str) {
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new(label).size(11.5).color(MUTED));
        ui.with_layout(egui::Layout::right_to_left(
            egui::Align::Center), |ui| {
            ui.label(egui::RichText::new(value).size(11.5)
                .color(egui::Color32::WHITE));
        });
    });
    ui.add_space(4.0);
}

/// Pill toggle: blue track + white knob when on, dark track
/// when off. Returns true on click (value already flipped).
fn toggle_switch(ui: &mut egui::Ui, value: &mut bool) -> bool {
    let size = egui::vec2(44.0, 24.0);
    let (rect, resp) = ui.allocate_exact_size(size,
        egui::Sense::click());
    if resp.clicked() { *value = !*value; }
    let track = if *value {
        egui::Color32::from_rgb(0x2f, 0x6f, 0xf2)
    } else {
        egui::Color32::from_rgb(0x2a, 0x33, 0x42)
    };
    ui.painter().rect_filled(rect, 3.0, track);
    let knob_x = if *value { rect.right() - 11.0 }
        else { rect.left() + 11.0 };
    let knob = egui::Rect::from_center_size(
        egui::pos2(knob_x, rect.center().y), egui::vec2(18.0, 18.0));
    ui.painter().rect_filled(knob, 2.0, egui::Color32::WHITE);
    resp.clicked()
}

fn fmt_bytes(n: u64) -> String {
    if n >= 1_000_000_000 { format!("{:.1} GB", n as f64 / 1e9) }
    else if n >= 1_000_000 { format!("{:.0} MB", n as f64 / 1e6) }
    else if n >= 1_000 { format!("{:.0} KB", n as f64 / 1e3) }
    else { format!("{n} B") }
}

fn dir_size_capped(dir: &std::path::Path, cap: usize) -> u64 {
    let mut total = 0u64;
    let mut seen = 0usize;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else { continue };
        for e in entries.flatten() {
            seen += 1;
            if seen > cap { return total; }
            let Ok(md) = e.metadata() else { continue };
            if md.is_dir() { stack.push(e.path()); }
            else { total += md.len(); }
        }
    }
    total
}

fn draw_qr(ui: &mut egui::Ui, url: &str, size: f32) {
    let Ok(code) = qrcode::QrCode::new(url.as_bytes()) else {
        ui.label("QR unavailable");
        return;
    };
    let modules = code.width();
    let colors = code.to_colors();
    let (rect, _) = ui.allocate_exact_size(
        egui::vec2(size, size), egui::Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, 6.0, egui::Color32::WHITE);
    let quiet = 4.0;
    let cell = size / (modules as f32 + quiet * 2.0);
    for y in 0..modules {
        for x in 0..modules {
            if colors[y * modules + x] == qrcode::Color::Dark {
                let min = rect.min + egui::vec2(
                    (x as f32 + quiet) * cell,
                    (y as f32 + quiet) * cell);
                painter.rect_filled(
                    egui::Rect::from_min_size(min, egui::vec2(cell, cell)),
                    0.0, egui::Color32::BLACK);
            }
        }
    }
}

fn crop_image(img: &egui::ColorImage, rect: egui::Rect,
              ppp: f32) -> Option<egui::ColorImage> {
    let x0 = (rect.min.x * ppp).floor().max(0.0) as usize;
    let y0 = (rect.min.y * ppp).floor().max(0.0) as usize;
    let x1 = ((rect.max.x * ppp).ceil() as usize).min(img.size[0]);
    let y1 = ((rect.max.y * ppp).ceil() as usize).min(img.size[1]);
    if x1 <= x0 || y1 <= y0 { return None; }
    let (w, h) = (x1 - x0, y1 - y0);
    let mut pixels = Vec::with_capacity(w * h);
    for y in y0..y1 {
        pixels.extend_from_slice(
            &img.pixels[y * img.size[0] + x0..y * img.size[0] + x1]);
    }
    Some(egui::ColorImage { size: [w, h],
        source_size: egui::vec2(w as f32, h as f32), pixels })
}
fn concat_images(a: &egui::ColorImage, b: &egui::ColorImage)
    -> egui::ColorImage {
    let width = a.size[0].max(b.size[0]);
    let sep = 8usize;
    let height = a.size[1] + sep + b.size[1];
    let mut pixels = vec![egui::Color32::from_rgb(0x11, 0x11, 0x18);
        width * height];
    for (img, y0) in [(a, 0usize), (b, a.size[1] + sep)] {
        let x0 = (width - img.size[0]) / 2;
        for y in 0..img.size[1] {
            let src = &img.pixels[y * img.size[0]..(y + 1) * img.size[0]];
            pixels[(y0 + y) * width + x0..(y0 + y) * width + x0 + img.size[0]]
                .copy_from_slice(src);
        }
    }
    egui::ColorImage { size: [width, height],
        source_size: egui::vec2(width as f32, height as f32), pixels }
}
fn save_png(img: &egui::ColorImage, path: &PathBuf)
    -> Result<PathBuf, String> {
    let file = std::fs::File::create(path).map_err(|e| e.to_string())?;
    let w = std::io::BufWriter::new(file);
    let mut enc = png::Encoder::new(w, img.size[0] as u32, img.size[1] as u32);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut writer = enc.write_header().map_err(|e| e.to_string())?;
    let bytes: Vec<u8> = img.pixels.iter()
        .flat_map(|p| p.to_array()).collect();
    writer.write_image_data(&bytes).map_err(|e| e.to_string())?;
    Ok(path.clone())
}

/// Orbitron title font, same registration guard as Mastering /
/// Leveling Reality (set_fonts binds next pass).
fn register_fonts(ctx: &egui::Context) {
    let id = egui::Id::unique("lr_orbitron_registered_pass");
    if ctx.data(|d| d.get_temp::<u64>(id)).is_some() { return; }
    let mut fonts = egui::FontDefinitions::default();
    fonts.font_data.insert("orbitron".to_owned(),
        egui::FontData::from_static(
            include_bytes!("../assets/Orbitron.ttf")).into());
    fonts.families.insert(egui::FontFamily::Name("orbitron".into()),
        vec!["orbitron".to_owned()]);
    // egui's default proportional font is Ubuntu-Light: thin at
    // small sizes, and egui rasterizes grayscale AA only (no
    // ClearType/subpixel, no hinting in ab_glyph). The native
    // UI font at regular weight reads far smoother; fall back
    // to the default when it isn't present.
    #[cfg(target_os = "windows")]
    let ui_font = std::fs::read(r"C:\Windows\Fonts\segoeui.ttf").ok();
    #[cfg(target_os = "macos")]
    let ui_font = std::fs::read("/System/Library/Fonts/SFNS.ttf").ok();
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let ui_font: Option<Vec<u8>> = None;
    if let Some(bytes) = ui_font {
        fonts.font_data.insert("ui".to_owned(),
            egui::FontData::from_owned(bytes).into());
        if let Some(family) = fonts.families
            .get_mut(&egui::FontFamily::Proportional) {
            family.insert(0, "ui".to_owned());
        }
        diag::log("fonts: native UI font loaded");
    }
    ctx.set_fonts(fonts);
    // Feathered AA at full strength; native pixels-per-point.
    ctx.options_mut(|o| {
        o.tessellation_options.feathering = true;
        o.tessellation_options.feathering_size_in_pixels = 1.0;
    });
    let pass = ctx.cumulative_pass_nr();
    ctx.data_mut(|d| d.insert_temp(id, pass));
}
fn title_font_id(ctx: &egui::Context) -> egui::FontId {
    let registered = ctx.data(|d| d.get_temp::<u64>(
        egui::Id::unique("lr_orbitron_registered_pass")));
    if registered.map(|p| ctx.cumulative_pass_nr() > p).unwrap_or(false) {
        egui::FontId::new(19.0, egui::FontFamily::Name("orbitron".into()))
    } else {
        egui::FontId::proportional(19.0)
    }
}

// ---- single instance (Windows): a second launch shows the
// running copy instead of starting another tray icon — but
// only when that launch actually wants the window. At sign-in
// the Startup shortcut (--minimized) and Windows' bare-exe
// restartable-apps relaunch can both fire; whichever came
// second used to signal Show unconditionally and pop the
// window open on boot.
#[cfg(target_os = "windows")]
fn single_instance(show_intent: bool) -> bool {
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::System::Threading::{
        CreateEventW, CreateMutexW, SetEvent, WaitForSingleObject,
    };
    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }
    unsafe {
        // Event before mutex: whichever process wins the
        // mutex has necessarily created the event already,
        // so a secondary can always signal it (CreateEventW
        // opens the existing one). The old order raced —
        // a fast second launch found no event to open.
        let event_name = wide("LaunchingReality.ShowWindow");
        let ev = CreateEventW(std::ptr::null(), 0, 0,
                              event_name.as_ptr());
        let mutex_name = wide("LaunchingReality.SingleInstance");
        let mutex = CreateMutexW(std::ptr::null(), 0, mutex_name.as_ptr());
        if GetLastError() == ERROR_ALREADY_EXISTS {
            diag::init();
            if show_intent {
                if !ev.is_null() { SetEvent(ev); }
                diag::log("second launch: signalled running copy \
                           to show, exiting");
            } else {
                diag::log("second launch: hidden intent, running \
                           copy left hidden, exiting");
            }
            if !ev.is_null() { CloseHandle(ev); }
            if !mutex.is_null() { CloseHandle(mutex); }
            return false;
        }
        // Leak both handles on purpose: held for process life.
        let _ = mutex;
        let ev_addr = ev as usize;
        std::thread::spawn(move || {
            let ev = ev_addr as *mut core::ffi::c_void;
            loop {
                if WaitForSingleObject(ev, u32::MAX) == WAIT_OBJECT_0 {
                    dispatch_tray(TrayAction::Show("second-launch"));
                } else { break; }
            }
        });
        true
    }
}
#[cfg(not(target_os = "windows"))]
fn single_instance(_show_intent: bool) -> bool { true }

fn main() -> eframe::Result<()> {
    // Self-update helper mode first: no GUI, no single-instance
    // mutex (the relaunched copy must be able to take it).
    diag::init();
    if engine::run_apply_update_helper_if_requested() {
        return Ok(());
    }
    // Elevated force-update helper likewise: no GUI, no
    // single-instance mutex; it exits with the landed verdict.
    if engine::run_force_update_helper_if_requested() {
        return Ok(());
    }
    diag::install_crash_hook();
    let started = std::time::Instant::now();
    // Startup visibility decision, before the viewport and
    // before single-instance: explicit flag wins, otherwise
    // the saved boot_minimized decides (a bare sign-in
    // relaunch carries no flag). Logged in full so a boot
    // that opens the window names its own cause.
    let args: Vec<String> = std::env::args().collect();
    let (prefs, prefs_source) = engine::load_prefs_with_source();
    let (start_hidden, decision_source) =
        engine::resolve_start_hidden(&args, prefs.boot_minimized);
    diag::log(format!(
        "startup decision: args=[{}] setting_source={prefs_source} \
         boot_minimized={} start_with_windows={} \
         decision={decision_source} initial_hidden={start_hidden} \
         viewport_visible={} first_show={}",
        args.iter().skip(1)
            .map(|a| diag::sanitize_spawn_arg(a))
            .collect::<Vec<_>>().join(" "),
        prefs.boot_minimized, prefs.start_with_windows,
        !start_hidden,
        if start_hidden { "pending" } else { "initial-window" }));
    if !single_instance(!start_hidden) { return Ok(()); }
    diag::log(format!(
        "session start: Launching Reality {} build={} os={} arch={} elevated={} hidden={} pid={} boot={}",
        catalog::VERSION, diag::BUILD_STAMP,
        std::env::consts::OS, std::env::consts::ARCH,
        engine::self_elevated(), start_hidden,
        std::process::id(),
        if start_hidden { "minimized-to-tray" } else { "window" }));
    engine::log_startup_state();
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("Launching Reality")
        .with_inner_size([1280.0, 820.0])
        .with_min_inner_size([900.0, 600.0])
        .with_visible(!start_hidden);
    // Integrated custom title bar: no OS title bar; logo/tabs/
    // search/window controls share one black bar. Mac keeps its
    // traffic lights over the full-size content view.
    #[cfg(target_os = "windows")]
    { viewport = viewport.with_decorations(false); }
    #[cfg(target_os = "macos")]
    {
        viewport = viewport
            // title_shown is separate from titlebar_shown in egui:
            // without it the native title text draws over the tabs.
            .with_title_shown(false)
            .with_titlebar_shown(false)
            .with_titlebar_buttons_shown(true)
            .with_fullsize_content_view(true);
    }
    #[cfg(target_os = "macos")]
    let icon_bytes: &[u8] = include_bytes!("../assets/icon-mac.png");
    #[cfg(target_os = "windows")]
    let icon_bytes: &[u8] = include_bytes!("../assets/icon-windows.png");
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let icon_bytes: &[u8] = include_bytes!("../assets/icon.png");
    if let Some(icon) = eframe::icon_data::from_png_bytes(icon_bytes).ok() {
        viewport = viewport.with_icon(icon);
    }
    let options = eframe::NativeOptions {
        viewport,
        // Wgpu explicit, same as Homestead/Leveling Reality:
        // Glow flashed/stuttered on Windows + NVIDIA.
        renderer: eframe::Renderer::Wgpu,
        ..Default::default()
    };
    let result = eframe::run_native("Launching Reality", options,
        Box::new(move |cc| Ok(Box::new(
            App::new(cc, start_hidden, prefs, prefs_source, started)))));
    if let Err(e) = &result {
        diag::log(format!("startup: window/runtime failed error={e}"));
    }
    diag::log(format!(
        "session end: reason={} uptime={}s result={}",
        diag::session_end_reason(), started.elapsed().as_secs(),
        if result.is_ok() { "ok" } else { "runtime-error" }));
    result
}

#[cfg(test)]
mod click_tests {
    use eframe::egui::{self, *};
    fn frame(ctx: &Context, events: Vec<Event>, maximized: bool,
             clicked: &mut Vec<String>) {
        let mut input = RawInput::default();
        input.screen_rect = Some(Rect::from_min_size(
            pos2(0.0, 0.0), vec2(1280.0, 820.0)));
        input.events = events;
        let mut out = ctx.run_ui(input, |ui| { let ctx = &ui.ctx().clone();
            CentralPanel::default()
                .frame(Frame::new().inner_margin(Margin::same(0)))
                .show(ui, |ui| {
                Frame::new().fill(Color32::BLACK)
                    .inner_margin(Margin::symmetric(16, 10))
                    .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.x = 0.0;
                    ui.horizontal(|ui| {
                        let _logo = ui.add(Label::new("LAUNCHING REALITY")
                            .sense(Sense::click_and_drag()));
                        let (_r, _resp) = ui.allocate_exact_size(
                            vec2(480.0, 32.0), Sense::click_and_drag());
                        ui.add_space(8.0);
                        let mut s = String::new();
                        ui.add_sized(vec2(340.0, 32.0),
                            TextEdit::singleline(&mut s));
                        ui.add_space(8.0);
                        let (_r, gear) = ui.allocate_exact_size(
                            vec2(36.0, 32.0), Sense::click());
                        if gear.clicked() { clicked.push("gear".into()); }
                        ui.add_space(8.0);
                        for kind in ["min", "max", "close"] {
                            let (_r, resp) = ui.allocate_exact_size(
                                vec2(46.0, 32.0), Sense::click());
                            if resp.clicked() {
                                clicked.push(kind.into());
                            }
                        }
                    });
                });
            });
            let _ = maximized;
        });
        out.textures_delta.clear();
    }
    #[test]
    fn footer_shares_never_overlap() {
        // Both strings long (the Dec 30 Mac screenshot):
        // shares plus spacing fit the line at any width.
        for total in [320.0, 640.0, 1100.0, 1600.0] {
            let (left, right) =
                super::footer_widths(total, 900.0, 8.0);
            assert!(left + right + 8.0 <= total + 0.01,
                "total={total} left={left} right={right}");
            assert!(right <= total * 0.6 + 0.01);
            assert!(left > 0.0);
        }
        // Short right status keeps its measured width.
        let (left, right) = super::footer_widths(1100.0, 200.0, 8.0);
        assert_eq!(right, 200.0);
        assert_eq!(left, 892.0);
    }

    #[test]
    fn card_slots_sum_to_fixed_height() {
        // Header + gap + reserved note line + gap + action
        // row + frame margins; identical for every card.
        assert_eq!(super::CARD_INNER_H, 146.0);
        assert_eq!(super::CARD_H, 178.0);
    }

    #[test]
    fn caption_click_windowed() {
        for maximized in [false, true] {
            let ctx = Context::default();
            let mut clicked = Vec::new();
            for _ in 0..3 { frame(&ctx, vec![], maximized, &mut clicked); }
            // Find close button: logo ~?; click far right top bar.
            for x in [1100.0, 1150.0, 1200.0, 1240.0] {
                let pos = pos2(x, 26.0);
                frame(&ctx, vec![Event::PointerMoved(pos)], maximized, &mut clicked);
                frame(&ctx, vec![Event::PointerButton { pos,
                    button: PointerButton::Primary, pressed: true,
                    modifiers: Modifiers::default() }], maximized, &mut clicked);
                frame(&ctx, vec![Event::PointerButton { pos,
                    button: PointerButton::Primary, pressed: false,
                    modifiers: Modifiers::default() }], maximized, &mut clicked);
            }
            println!("maximized={maximized} clicked={clicked:?}");
            assert!(!clicked.is_empty(), "no clicks maximized={maximized}");
        }
    }

    #[test]
    fn render_gate_only_hidden_or_minimized() {
        use super::render_gate;
        assert!(render_gate(true, false, false, false));
        assert!(render_gate(false, true, false, false));
        assert!(render_gate(true, true, false, false));
        assert!(!render_gate(false, false, false, false));
        // Focused = on screen: stale hidden/minimized
        // snapshot on first show never gates painting.
        assert!(!render_gate(true, false, true, false));
        assert!(!render_gate(false, true, true, false));
        // A screenshot armed from the visible window keeps
        // its frames even if the window hides mid-flow.
        assert!(!render_gate(true, false, false, true));
        assert!(!render_gate(false, true, false, true));
    }

    #[test]
    fn os_presented_adopted_except_boot_race() {
        use super::adopt_os_presented;
        // Boot race: never shown, first seconds -> re-hide.
        assert!(!adopt_os_presented(true, true, 2.0, false));
        // Later, or after a real show: user wins.
        assert!(adopt_os_presented(true, true, 60.0, false));
        assert!(adopt_os_presented(true, true, 2.0, true));
        assert!(!adopt_os_presented(false, true, 60.0, true));
        assert!(!adopt_os_presented(true, false, 60.0, true));
    }

    #[test]
    fn show_watchdog_fires_once_after_2s_unpainted() {
        use super::show_watchdog_due;
        assert!(!show_watchdog_due(None, false, false));
        assert!(!show_watchdog_due(Some(500), false, false));
        assert!(show_watchdog_due(Some(2000), false, false));
        assert!(!show_watchdog_due(Some(5000), true, false));
        assert!(!show_watchdog_due(Some(5000), false, true));
    }

    #[test]
    fn resize_edges_and_geometry() {
        use super::{resize_dir_at, resize_geometry};
        let rect = Rect::from_min_size(pos2(0.0, 0.0),
                                       vec2(1280.0, 820.0));
        assert_eq!(resize_dir_at(pos2(640.0, 3.0), rect),
                   Some(ResizeDirection::North));
        assert_eq!(resize_dir_at(pos2(1277.0, 400.0), rect),
                   Some(ResizeDirection::East));
        assert_eq!(resize_dir_at(pos2(5.0, 815.0), rect),
                   Some(ResizeDirection::SouthWest));
        // Caption/gear/search area is never a resize edge.
        assert_eq!(resize_dir_at(pos2(1236.0, 28.0), rect), None);
        assert_eq!(resize_dir_at(pos2(1090.0, 29.0), rect), None);
        assert_eq!(resize_dir_at(pos2(640.0, 400.0), rect), None);
        // East drag grows width, position fixed.
        let outer = Rect::from_min_size(pos2(100.0, 100.0),
                                        vec2(1280.0, 820.0));
        let (pos, size) = resize_geometry(ResizeDirection::East,
            outer, vec2(1280.0, 820.0), vec2(50.0, 0.0));
        assert_eq!(pos, pos2(100.0, 100.0));
        assert_eq!(size, vec2(1330.0, 820.0));
        // West drag moves left edge, right edge fixed.
        let (pos, size) = resize_geometry(ResizeDirection::West,
            outer, vec2(1280.0, 820.0), vec2(-50.0, 0.0));
        assert_eq!(pos, pos2(50.0, 100.0));
        assert_eq!(size, vec2(1330.0, 820.0));
        // Clamp at minimum, outer edge stops at clamp.
        let (pos, size) = resize_geometry(ResizeDirection::West,
            outer, vec2(1280.0, 820.0), vec2(500.0, 0.0));
        assert_eq!(size.x, 900.0);
        assert_eq!(pos.x, 100.0 + 380.0);
    }
}
