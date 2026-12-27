//! Launching Reality: launcher + updater for Shawn's apps.
//! Tray-resident, boots minimized, keeps everything (including
//! itself) updated in the background. Layout: dark card grid,
//! search, filters, Open/Install per card.

#![cfg_attr(all(target_os = "windows", not(debug_assertions)), windows_subsystem = "windows")]

use eframe::egui;
use launching_reality::catalog::{self, AppInfo};
use launching_reality::engine::{self, Cmd, Shared, SharedState};
use launching_reality::diag;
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
enum TrayAction { Show, Check, ToggleServer, Quit }
static TRAY_QUEUE: Mutex<Vec<TrayAction>> = Mutex::new(Vec::new());
static WAKE_CTX: Mutex<Option<egui::Context>> = Mutex::new(None);
#[cfg(target_os = "windows")]
static MAIN_HWND: std::sync::atomic::AtomicIsize =
    std::sync::atomic::AtomicIsize::new(0);

fn dispatch_tray(a: TrayAction) {
    diag::log(format!("tray action: {a:?}"));
    if let Ok(mut q) = TRAY_QUEUE.lock() { q.push(a); }
    #[cfg(target_os = "windows")]
    win32_show_main();
    if let Ok(slot) = WAKE_CTX.lock() {
        if let Some(ctx) = &*slot { ctx.request_repaint(); }
    }
}
#[cfg(target_os = "windows")]
fn win32_show_main() {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        FindWindowW, SetForegroundWindow, ShowWindowAsync,
        SW_RESTORE, SW_SHOW,
    };
    let mut hwnd = MAIN_HWND.load(std::sync::atomic::Ordering::SeqCst);
    if hwnd == 0 {
        let title: Vec<u16> = "Launching Reality".encode_utf16()
            .chain(std::iter::once(0)).collect();
        hwnd = unsafe { FindWindowW(std::ptr::null(), title.as_ptr()) as isize };
    }
    if hwnd != 0 {
        unsafe {
            ShowWindowAsync(hwnd as _, SW_SHOW);
            ShowWindowAsync(hwnd as _, SW_RESTORE);
            SetForegroundWindow(hwnd as _);
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Tab { Apps, History }
#[derive(Clone, Copy, PartialEq)]
enum Filter { All, Installed, Updates, PhoneWeb, Hidden }

struct App {
    shared: SharedState,
    cmd: Sender<Cmd>,
    tab: Tab,
    filter: Filter,
    search: String,
    search_focus: bool,
    detail: Option<String>, // repo
    launch_opts: Option<(String, String)>, // repo, args being edited
    confirm: Option<(String, String, String)>, // repo, action, version
    show_settings: bool,
    show_notifications: bool,
    cleared_notifications: Vec<String>,
    dismissed_notifications: Vec<String>,
    notif_unread_tab: bool,
    status_note: String,
    quitting: bool,
    hidden: bool,
    textures: HashMap<String, (std::time::SystemTime, egui::TextureHandle)>,
    screenshot_arm: bool,
    screenshot_pending: Option<&'static str>,
    screenshot_main: Option<Arc<egui::ColorImage>>,
    screenshot_wait: u32,
    settings_rect: Option<egui::Rect>,
    screenshot_ppp: f32,
    shot_rx: std::sync::mpsc::Receiver<Arc<egui::ColorImage>>,
    shot_tx: Sender<Arc<egui::ColorImage>>,
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    _tray: Option<tray_icon::TrayIcon>,
}


/// Bell announcements: recent releases/patches across apps
/// (release-notes excerpt) + recent failures. History tab
/// remains the full log. Returns (key, title, excerpt).
fn notifications(apps: &[AppInfo], history: &[String])
    -> Vec<(String, String, String)> {
    let mut rel: Vec<&AppInfo> = apps.iter()
        .filter(|a| !a.version.is_empty()).collect();
    rel.sort_by(|a, b| b.release_date.cmp(&a.release_date));
    let mut out = Vec::new();
    for a in rel {
        let excerpt: String = a.notes.lines()
            .map(|l| l.trim().trim_start_matches('#').trim())
            .filter(|l| !l.is_empty())
            .take(3).collect::<Vec<_>>().join(" ");
        let excerpt = if excerpt.chars().count() > 220 {
            excerpt.chars().take(220).collect::<String>() + "…"
        } else { excerpt };
        out.push((
            format!("release:{}:{}", a.repo, a.version),
            format!("{} v{}", a.name, a.version),
            excerpt));
    }
    for line in history.iter().take(50) {
        if line.to_lowercase().contains("failed") {
            out.push((format!("failed:{line}"),
                "Update failed".to_string(), line.clone()));
        }
    }
    out
}

fn save_lines(file: &str, lines: &[String]) {
    let _ = std::fs::create_dir_all(diag::app_dir());
    let _ = std::fs::write(diag::app_dir().join(file),
        lines.join("\n"));
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>, start_hidden: bool) -> Self {
        diag::init();
        diag::log(format!(
            "Launching Reality {} started (os={} arch={} boot={} pid={})",
            catalog::VERSION, std::env::consts::OS, std::env::consts::ARCH,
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
        let prefs = engine::load_prefs();
        diag::log(format!(
            "prefs: start_with_windows={} boot_minimized={} server_mode={} diagnostics={}",
            prefs.start_with_windows, prefs.boot_minimized,
            prefs.server_mode, diag::enabled()));
        engine::reconcile_autostart(&prefs);
        diag::log("autostart registration reconciled");
        let shared: SharedState = Arc::new(Mutex::new(Shared {
            status: "Checking for updates…".into(),
            history: engine::load_history(),
            prefs,
            ..Default::default()
        }));
        let cmd = engine::spawn_engine(shared.clone());
        let (shot_tx, shot_rx) = std::sync::mpsc::channel();
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        let tray = build_tray();
        Self {
            shared, cmd, tab: Tab::Apps, filter: Filter::All,
            search: String::new(), search_focus: false, detail: None, launch_opts: None, confirm: None,
            show_settings: false, show_notifications: false,
            cleared_notifications: std::fs::read_to_string(
                diag::app_dir().join("notifications-cleared.txt"))
                .map(|t| t.lines().map(|l| l.to_string()).collect())
                .unwrap_or_default(),
            dismissed_notifications: std::fs::read_to_string(
                diag::app_dir().join("notifications-dismissed.txt"))
                .map(|t| t.lines().map(|l| l.to_string()).collect())
                .unwrap_or_default(),
            notif_unread_tab: true,
            status_note: String::new(),
            quitting: false, hidden: start_hidden,
            textures: HashMap::new(), screenshot_arm: false,
            screenshot_pending: None, screenshot_main: None,
            screenshot_wait: 0, settings_rect: None, screenshot_ppp: 1.0,
            shot_rx, shot_tx,
            #[cfg(any(target_os = "windows", target_os = "macos"))]
            _tray: tray,
        }
    }

    fn snapshot(&self) -> (Vec<AppInfo>, String, String, bool, Vec<String>,
                           engine::Prefs) {
        match self.shared.lock() {
            Ok(s) => (s.apps.clone(), s.status.clone(),
                      s.last_check.clone(), s.checking,
                      s.history.clone(), s.prefs.clone()),
            Err(_) => (vec![], String::new(), String::new(), false,
                       vec![], engine::Prefs::default()),
        }
    }

    fn icon_texture(&mut self, ctx: &egui::Context, repo: &str)
        -> Option<egui::TextureHandle> {
        let path = if repo == "LaunchingReality" {
            None
        } else {
            Some(catalog::icon_path(
                if repo == "HomesteadCompanion" { "Homestead" } else { repo }))
        };
        let mtime = path.as_ref()
            .and_then(|p| std::fs::metadata(p).ok())
            .and_then(|m| m.modified().ok());
        if let Some((t, tex)) = self.textures.get(repo) {
            if Some(*t) == mtime { return Some(tex.clone()); }
        }
        let image = match &path {
            None => image::load_from_memory(
                include_bytes!("../assets/icon.png")).ok()?,
            Some(p) => image::open(p).ok()?,
        };
        let thumb = image.thumbnail(128, 128).to_rgba8();
        let size = [thumb.width() as usize, thumb.height() as usize];
        let color = egui::ColorImage::from_rgba_unmultiplied(
            size, thumb.as_raw());
        let tex = ctx.load_texture(format!("icon-{repo}"), color,
            egui::TextureOptions::LINEAR);
        self.textures.insert(repo.to_string(),
            (mtime.unwrap_or(std::time::SystemTime::UNIX_EPOCH),
             tex.clone()));
        Some(tex)
    }
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
fn build_tray() -> Option<tray_icon::TrayIcon> {
    use tray_icon::menu::{Menu, MenuItem, PredefinedMenuItem};
    let menu = Menu::new();
    let open = MenuItem::new("Open Launching Reality", true, None);
    let check = MenuItem::new("Check for updates", true, None);
    let server = MenuItem::new("Toggle Server mode", true, None);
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
    let img = image::load_from_memory(icon_bytes).ok()?
        .thumbnail(px, px).to_rgba8();
    let (w, h) = (img.width(), img.height());
    let icon = tray_icon::Icon::from_rgba(img.into_raw(), w, h).ok()?;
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
            return None;
        }
    };
    diag::log("tray icon created (menu bar right side, template)");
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
            if show { dispatch_tray(TrayAction::Show); }
        }
    });
    std::thread::spawn(move || {
        let rx = tray_icon::menu::MenuEvent::receiver();
        while let Ok(ev) = rx.recv() {
            let a = if ev.id() == &open_id { Some(TrayAction::Show) }
                else if ev.id() == &check_id { Some(TrayAction::Check) }
                else if ev.id() == &server_id {
                    Some(TrayAction::ToggleServer)
                } else if ev.id() == &quit_id { Some(TrayAction::Quit) }
                else { None };
            if let Some(a) = a { dispatch_tray(a); }
        }
    });
    Some(tray)
}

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

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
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
                TrayAction::Show => {
                    self.hidden = false;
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
                    self.quitting = true;
                    let _ = self.cmd.send(Cmd::Quit);
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }
        // Close hides to tray; Quit is the only way out.
        if ctx.input(|i| i.viewport().close_requested()) && !self.quitting {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            self.hidden = true;
            diag::log("window hidden to tray (engine keeps updating)");
        }
        if ctx.input(|i| i.focused) { self.hidden = false; }
        // Ctrl+K search, like the reference layout.
        if ctx.input(|i| i.modifiers.command
            && i.key_pressed(egui::Key::K)) {
            self.search_focus = true;
            self.tab = Tab::Apps;
        }

        // Screenshot flow: main, then settings cropped + stitched.
        while let Ok(image) = self.shot_rx.try_recv() {
            match self.screenshot_pending {
                Some("main") => {
                    self.screenshot_main = Some(image);
                    self.screenshot_pending = Some("settings");
                    self.show_settings = true;
                    self.screenshot_wait = 45;
                    diag::log("screenshot: main captured, opening settings");
                }
                Some("settings") => {
                    self.screenshot_pending = None;
                    if let Some(main) = self.screenshot_main.take() {
                        let panel = self.settings_rect
                            .and_then(|r| crop_image(&image, r,
                                self.screenshot_ppp));
                        let tall = match panel {
                            Some(p) => concat_images(&main, &p),
                            None => (*image).clone(),
                        };
                        let path = diag::downloads_dir()
                            .join("launching-reality-screenshots.png");
                        match save_png(&tall, &path) {
                            Ok(p) => {
                                self.status_note = format!(
                                    "Screenshots saved to {}", p.display());
                                diag::log(&self.status_note);
                            }
                            Err(e) => self.status_note =
                                format!("Screenshot failed: {e}"),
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

        let (apps, status, last_check, checking, history, prefs) =
            self.snapshot();
        // Gentle refresh while visible so busy/status land;
        // nothing while hidden (near-zero idle, no GPU work).
        if !self.hidden {
            ctx.request_repaint_after(
                std::time::Duration::from_millis(750));
        }

        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(BG)
                .inner_margin(egui::Margin::same(0)))
            .show(ui, |ui| {
            // ---- top bar: black, logo left, tabs center,
            // search + bell/settings right ----
            egui::Frame::new().fill(egui::Color32::BLACK)
                .inner_margin(egui::Margin::symmetric(16, 10))
                .show(ui, |ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                // Background drag surface for the whole bar:
                // widgets drawn after it take precedence, so any
                // empty area drags and double-click toggles
                // maximize/restore, both OS.
                let bar_rect = egui::Rect::from_min_size(
                    ui.cursor().min,
                    egui::vec2(ui.available_width(), 32.0));
                let bar = ui.interact(bar_rect,
                    ui.id().with("titlebar"),
                    egui::Sense::click_and_drag());
                if bar.drag_started() {
                    ctx.send_viewport_cmd(
                        egui::ViewportCommand::StartDrag);
                }
                if bar.double_clicked() {
                    let max = ctx.input(|i| i.viewport()
                        .maximized.unwrap_or(false));
                    ctx.send_viewport_cmd(
                        egui::ViewportCommand::Maximized(!max));
                }
                ui.horizontal(|ui| {
                    #[cfg(target_os = "macos")]
                    ui.add_space(64.0); // traffic lights
                    let logo = ui.add(egui::Label::new(
                        egui::RichText::new("LAUNCHING REALITY")
                            .font(title_font_id(&ctx))
                            .color(egui::Color32::WHITE))
                        .sense(egui::Sense::click_and_drag()));
                    if logo.drag_started() {
                        ctx.send_viewport_cmd(
                            egui::ViewportCommand::StartDrag);
                    }
                    if logo.double_clicked() {
                        let max = ctx.input(|i| i.viewport()
                            .maximized.unwrap_or(false));
                        ctx.send_viewport_cmd(
                            egui::ViewportCommand::Maximized(!max));
                    }
                    // Center the tabs in the remaining space.
                    let total = ui.available_width();
                    let tabs_w = 92.0 * 2.0 + 8.0;
                    let search_w = 340.0;
                    let right_w = search_w + 40.0 + 40.0 + 24.0;
                    let gap = ((total - tabs_w - right_w) / 2.0).max(12.0);
                    ui.add_space(gap);
                    for (tab, label) in [(Tab::Apps, "Apps"),
                                         (Tab::History, "History")] {
                        let selected = self.tab == tab;
                        let btn = egui::Button::new(
                            egui::RichText::new(label).size(13.0)
                                .color(if selected {
                                    egui::Color32::WHITE } else { MUTED }))
                            .fill(if selected {
                                egui::Color32::from_rgb(0x14, 0x1c, 0x2c)
                            } else { egui::Color32::BLACK })
                            .stroke(egui::Stroke::new(1.0, BORDER))
                            .corner_radius(2.0)
                            .min_size(egui::vec2(92.0, 32.0));
                        if ui.add(btn).clicked() { self.tab = tab; }
                    }
                    ui.add_space(gap);
                    let search = egui::TextEdit::singleline(&mut self.search)
                        .hint_text("Search apps        Ctrl+K")
                        .desired_width(search_w);
                    let resp = ui.add(search);
                    if self.search_focus {
                        resp.request_focus();
                        self.search_focus = false;
                    }
                    if checking { ui.spinner(); }
                    // Bell = notifications (updates available /
                    // failed), badge = uncleared count. History
                    // tab stays the full log.
                    let notif_count = notifications(&apps, &history)
                        .iter()
                        .filter(|(k, _, _)| !self.cleared_notifications
                            .contains(k)
                            && !self.dismissed_notifications.contains(k))
                        .count();
                    let bell = egui::Button::new(
                        egui::RichText::new("🔔").size(14.0))
                        .fill(egui::Color32::BLACK)
                        .stroke(egui::Stroke::new(1.0, BORDER))
                        .corner_radius(2.0)
                        .min_size(egui::vec2(36.0, 32.0));
                    let bell_resp = ui.add(bell)
                        .on_hover_text("Announcements");
                    if notif_count > 0 {
                        let c = bell_resp.rect.right_top()
                            + egui::vec2(-2.0, 2.0);
                        ui.painter().circle_filled(c, 8.0,
                            egui::Color32::from_rgb(0xd8, 0x3a, 0x3a));
                        ui.painter().text(c,
                            egui::Align2::CENTER_CENTER,
                            notif_count.to_string(),
                            egui::FontId::proportional(10.0),
                            egui::Color32::WHITE);
                    }
                    if bell_resp.clicked() {
                        self.show_notifications =
                            !self.show_notifications;
                    }
                    let gear = egui::Button::new(
                        egui::RichText::new("⚙").size(16.0))
                        .fill(egui::Color32::BLACK)
                        .stroke(egui::Stroke::new(1.0, BORDER))
                        .corner_radius(2.0)
                        .min_size(egui::vec2(36.0, 32.0));
                    if ui.add(gear).on_hover_text(format!(
                        "Settings · v{}", catalog::VERSION)).clicked() {
                        self.show_settings = !self.show_settings;
                    }
                    #[cfg(target_os = "windows")]
                    {
                        let maximized = ctx.input(|i| i.viewport()
                            .maximized.unwrap_or(false));
                        for (glyph, hover) in
                            [("─", "Minimize"),
                             (if maximized { "❐" } else { "□" },
                              if maximized { "Restore" } else { "Maximize" }),
                             ("✕", "Close to tray")] {
                            let btn = egui::Button::new(
                                egui::RichText::new(glyph).size(13.0))
                                .fill(egui::Color32::BLACK)
                                .stroke(egui::Stroke::new(0.0,
                                    egui::Color32::TRANSPARENT))
                                .min_size(egui::vec2(44.0, 32.0));
                            if ui.add(btn).on_hover_text(hover).clicked() {
                                match glyph {
                                    "─" => ctx.send_viewport_cmd(
                                        egui::ViewportCommand::Minimized(true)),
                                    "✕" => ctx.send_viewport_cmd(
                                        egui::ViewportCommand::Close),
                                    _ => ctx.send_viewport_cmd(
                                        egui::ViewportCommand::Maximized(
                                            !maximized)),
                                }
                            }
                        }
                    }
                });
            });
            if self.show_notifications {
                let all_notifs = notifications(&apps, &history);
                let visible: Vec<(String, String, String)> =
                    all_notifs.iter()
                    .filter(|(k, _, _)| !self.dismissed_notifications
                        .contains(k))
                    .filter(|(k, _, _)| !self.notif_unread_tab
                        || !self.cleared_notifications.contains(k))
                    .cloned().collect();
                let mut mark_read: Vec<String> = Vec::new();
                let mut dismiss: Option<String> = None;
                let mut close_panel = false;
                egui::Window::new("Announcements")
                    .anchor(egui::Align2::RIGHT_TOP,
                        egui::vec2(-16.0, 64.0))
                    .resizable(false)
                    .collapsible(false)
                    .default_width(420.0)
                    .max_height(520.0)
                    .show(&ctx, |ui| {
                        ui.horizontal(|ui| {
                            if ui.selectable_label(
                                self.notif_unread_tab, "Unread")
                                .clicked() {
                                self.notif_unread_tab = true;
                            }
                            if ui.selectable_label(
                                !self.notif_unread_tab, "All")
                                .clicked() {
                                self.notif_unread_tab = false;
                            }
                            ui.with_layout(egui::Layout::right_to_left(
                                egui::Align::Center), |ui| {
                                if ui.button("Mark all read")
                                    .clicked() {
                                    mark_read = all_notifs.iter()
                                        .map(|(k, _, _)| k.clone())
                                        .collect();
                                }
                            });
                        });
                        ui.separator();
                        egui::ScrollArea::vertical()
                            .max_height(420.0).show(ui, |ui| {
                            if visible.is_empty() {
                                ui.label(egui::RichText::new(
                                    if self.notif_unread_tab {
                                        "No unread announcements"
                                    } else { "No announcements" })
                                    .color(MUTED));
                            }
                            for (key, title, excerpt) in &visible {
                                let unread = !self
                                    .cleared_notifications
                                    .contains(key);
                                ui.horizontal(|ui| {
                                    if unread {
                                        ui.label(egui::RichText::new("●")
                                            .color(egui::Color32::from_rgb(
                                                0x4d, 0xa3, 0xff))
                                            .size(9.0));
                                    }
                                    ui.label(egui::RichText::new(title)
                                        .strong());
                                    ui.with_layout(
                                        egui::Layout::right_to_left(
                                            egui::Align::Center),
                                        |ui| {
                                        if ui.small_button("Dismiss")
                                            .clicked() {
                                            dismiss = Some(key.clone());
                                        }
                                    });
                                });
                                if !excerpt.is_empty() {
                                    ui.label(egui::RichText::new(excerpt)
                                        .color(MUTED).size(12.0));
                                }
                                ui.separator();
                            }
                        });
                        if ui.button("Close").clicked() {
                            close_panel = true;
                        }
                    });
                if !mark_read.is_empty() {
                    for k in mark_read {
                        if !self.cleared_notifications.contains(&k) {
                            self.cleared_notifications.push(k);
                        }
                    }
                    save_lines("notifications-cleared.txt",
                        &self.cleared_notifications);
                }
                if let Some(k) = dismiss {
                    if !self.dismissed_notifications.contains(&k) {
                        self.dismissed_notifications.push(k);
                    }
                    save_lines("notifications-dismissed.txt",
                        &self.dismissed_notifications);
                }
                if close_panel { self.show_notifications = false; }
            }
            ui.separator();
            // ---- filter row ----
            egui::Frame::new().fill(BG)
                .inner_margin(egui::Margin::symmetric(16, 8))
                .show(ui, |ui| {
                ui.horizontal(|ui| {
                    for (f, label) in [(Filter::All, "All apps"),
                                       (Filter::Installed, "Installed"),
                                       (Filter::Updates, "Updates"),
                                       (Filter::PhoneWeb, "Phone & web"),
                                       (Filter::Hidden, "Hidden")] {
                        let selected = self.filter == f;
                        let btn = egui::Button::new(
                            egui::RichText::new(label).size(12.5)
                                .color(if selected {
                                    egui::Color32::WHITE } else { MUTED }))
                            .fill(if selected {
                                egui::Color32::from_rgb(0x14, 0x1c, 0x2c)
                            } else { BG })
                            .stroke(egui::Stroke::new(1.0, BORDER))
                            .min_size(egui::vec2(96.0, 28.0));
                        if ui.add(btn).clicked() { self.filter = f; }
                    }
                    ui.with_layout(egui::Layout::right_to_left(
                        egui::Align::Center), |ui| {
                        let toggle = egui::Button::new(
                            egui::RichText::new(if prefs.list_view {
                                "▦" } else { "☰" }).size(15.0))
                            .fill(BG)
                            .stroke(egui::Stroke::new(1.0, BORDER))
                            .corner_radius(2.0)
                            .min_size(egui::vec2(36.0, 28.0));
                        if ui.add(toggle).on_hover_text(if prefs.list_view {
                            "Grid view" } else { "List view" }).clicked() {
                            self.save_pref(|p| p.list_view = !p.list_view);
                        }
                        let refresh = egui::Button::new(
                            egui::RichText::new("⟳").size(15.0))
                            .fill(BG)
                            .stroke(egui::Stroke::new(1.0, BORDER))
                            .corner_radius(2.0)
                            .min_size(egui::vec2(36.0, 28.0));
                        if ui.add(refresh).on_hover_text("Check now")
                            .clicked() {
                            let _ = self.cmd.send(Cmd::CheckNow);
                        }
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
                        egui::ComboBox::from_id_salt("sort")
                            .selected_text(cur)
                            .show_ui(ui, |ui| {
                                for (key, label) in sorts {
                                    if ui.selectable_label(
                                        prefs.sort == key, label).clicked() {
                                        self.save_pref(|p|
                                            p.sort = key.to_string());
                                        diag::log(format!("sort -> {key}"));
                                    }
                                }
                            });
                    });
                });
            });

            // ---- body ----
            let body_h = (ui.available_height() - 34.0).max(80.0);
            ui.allocate_ui(egui::vec2(ui.available_width(), body_h),
                |ui| {
                match self.tab {
                    Tab::History => {
                        egui::ScrollArea::vertical().auto_shrink([false,false]).show(ui, |ui| {
                            ui.add_space(6.0);
                            if history.is_empty() {
                                ui.label(egui::RichText::new(
                                    "No updates yet.").color(MUTED));
                            }
                            for line in &history {
                                ui.label(egui::RichText::new(line)
                                    .size(12.5));
                            }
                        });
                    }
                    Tab::Apps => self.apps_grid(ui, &ctx, &apps, &prefs),
                }
            });

            // ---- footer ----
            ui.separator();
            egui::Frame::new().fill(BG)
                .inner_margin(egui::Margin::symmetric(16, 6))
                .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let text = if !self.status_note.is_empty() {
                        self.status_note.clone()
                    } else if status.is_empty() {
                        "Ready".to_string()
                    } else { status.clone() };
                    ui.label(egui::RichText::new(text.to_uppercase())
                        .size(10.5).color(MUTED));
                    ui.with_layout(egui::Layout::right_to_left(
                        egui::Align::Center), |ui| {
                        if !last_check.is_empty() {
                            ui.label(egui::RichText::new(format!(
                                "Last check {last_check}"))
                                .size(10.5).color(MUTED));
                        }
                    });
                });
            });
        });

        // Resize edges for the undecorated window (Windows).
        #[cfg(target_os = "windows")]
        {
            let rect = ctx.content_rect();
            let maximized = ctx.input(|i| i.viewport()
                .maximized.unwrap_or(false));
            if !maximized {
                use egui::ResizeDirection::*;
                let t = 6.0;
                let edges = [
                    (North, egui::Rect::from_min_max(rect.min,
                        egui::pos2(rect.max.x, rect.min.y + t))),
                    (South, egui::Rect::from_min_max(
                        egui::pos2(rect.min.x, rect.max.y - t), rect.max)),
                    (West, egui::Rect::from_min_max(rect.min,
                        egui::pos2(rect.min.x + t, rect.max.y))),
                    (East, egui::Rect::from_min_max(
                        egui::pos2(rect.max.x - t, rect.min.y), rect.max)),
                    (NorthWest, egui::Rect::from_min_size(rect.min,
                        egui::vec2(12.0, 12.0))),
                    (NorthEast, egui::Rect::from_min_size(
                        egui::pos2(rect.max.x - 12.0, rect.min.y),
                        egui::vec2(12.0, 12.0))),
                    (SouthWest, egui::Rect::from_min_size(
                        egui::pos2(rect.min.x, rect.max.y - 12.0),
                        egui::vec2(12.0, 12.0))),
                    (SouthEast, egui::Rect::from_min_size(
                        egui::pos2(rect.max.x - 12.0, rect.max.y - 12.0),
                        egui::vec2(12.0, 12.0))),
                ];
                for (dir, r) in edges {
                    let resp = egui::Area::new(egui::Id::new(
                        ("resize", dir as u8)))
                        .fixed_pos(r.min)
                        .order(egui::Order::Foreground)
                        .interactable(true)
                        .show(&ctx, |ui| {
                            ui.allocate_rect(r, egui::Sense::drag())
                        }).inner;
                    if resp.drag_started() {
                        ctx.send_viewport_cmd(
                            egui::ViewportCommand::BeginResize(dir));
                    }
                }
            }
        }
        if let Some(repo) = self.detail.clone() {
            if let Some(app) = apps.iter().find(|a| a.repo == repo) {
                self.detail_window(&ctx, app, &prefs);
            } else {
                self.detail = None;
            }
        }
        if self.show_settings {
            self.settings_window(&ctx, &status);
        }
        self.dialogs(&ctx, &apps);
    }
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
            let (title, body, go) = if action == "uninstall" {
                (format!("Uninstall {name}?"),
                 format!("{name} will be removed from this computer."),
                 "Uninstall")
            } else {
                (format!("Install older {name}?"),
                 format!("v{version} is older than the installed                           version. Downgrading can lose settings or                           data the newer version created."),
                 "Install anyway")
            };
            let mut open = true;
            egui::Window::new(title).open(&mut open).resizable(false)
                .show(ctx, |ui| {
                    ui.label(body);
                    ui.horizontal(|ui| {
                        if ui.button(go).clicked() {
                            if action == "uninstall" {
                                let _ = self.cmd.send(
                                    Cmd::Uninstall(repo.clone()));
                            } else {
                                let _ = self.cmd.send(
                                    Cmd::InstallVersion(
                                        repo.clone(), version.clone()));
                            }
                            self.confirm = None;
                        }
                        if ui.button("Cancel").clicked() {
                            self.confirm = None;
                        }
                    });
                });
            if !open { self.confirm = None; }
        }
    }
    fn apps_grid(&mut self, ui: &mut egui::Ui, ctx: &egui::Context,
                 apps: &[AppInfo], prefs: &engine::Prefs) {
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
                        self.card(ui, ctx, app, prefs, card_w);
                    }
                });
                ui.add_space(12.0);
            }
        });
    }

    fn card(&mut self, ui: &mut egui::Ui, ctx: &egui::Context,
            app: &AppInfo, prefs: &engine::Prefs, width: f32) {
        let tex = self.icon_texture(ctx, &app.repo);
        let inner = width - 32.0;
        ui.allocate_ui_with_layout(egui::vec2(width, 172.0),
            egui::Layout::top_down(egui::Align::Min), |ui| {
        ui.set_max_width(width);
        egui::Frame::new().fill(CARD)
            .stroke(egui::Stroke::new(1.0, BORDER))
            .corner_radius(4.0)
            .inner_margin(egui::Margin::same(16))
            .show(ui, |ui| {
            ui.set_width(inner);
            ui.set_height(140.0);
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
                        ui.label(egui::RichText::new(&app.name)
                            .size(16.0).strong()
                            .color(egui::Color32::WHITE));
                        ui.with_layout(egui::Layout::right_to_left(
                            egui::Align::Center), |ui| {
                            let _ = ui.menu_button("···", |ui| {
                                ui.set_min_width(220.0);
                                let pinned = prefs.pinned.contains(&app.repo);
                                let hidden = prefs.hidden.contains(&app.repo);
                                if app.installed && ui.button("Open").clicked() {
                                    if app.is_self() {
                                        self.detail = Some(app.repo.clone());
                                    } else {
                                        self.open_counted(app, prefs);
                                    }
                                    ui.close();
                                }
                                if ui.button("Release notes").clicked() {
                                    self.detail = Some(app.repo.clone());
                                    ui.close();
                                }
                                ui.menu_button("Choose version", |ui| {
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
                                            } else {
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
                                ui.separator();
                                let mut auto = prefs.auto_for(&app.repo);
                                if ui.checkbox(&mut auto,
                                    "Automatic updates").changed() {
                                    let repo = app.repo.clone();
                                    self.save_pref(|p| {
                                        p.auto_update.insert(repo, auto);
                                    });
                                }
                                if app.platform_asset().is_some()
                                    && ui.button("Reinstall").clicked() {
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
                                ui.separator();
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
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new("By Shawn Rodis")
                            .size(12.0).color(MUTED));
                        ui.with_layout(egui::Layout::right_to_left(
                            egui::Align::Center), |ui| {
                            let (label, color) = if app.update_needed {
                                (format!("Update · {} → {}",
                                    if app.installed_version.is_empty() {
                                        "?".into()
                                    } else { app.installed_version.clone() },
                                    app.version),
                                 egui::Color32::from_rgb(0xf0, 0xb4, 0x29))
                            } else if app.installed {
                                (format!("Current Version · {}",
                                    if app.installed_version.is_empty() {
                                        app.version.clone()
                                    } else { app.installed_version.clone() }),
                                 CYAN)
                            } else if !app.version.is_empty() {
                                (format!("Available Version · {}",
                                    app.version), MUTED)
                            } else { ("No release yet".into(), MUTED) };
                            ui.label(egui::RichText::new(label)
                                .size(12.0).color(color));
                        });
                    });
                });
            });
            ui.add_space(16.0);
            // Bottom action row: download size left of the button
            // (installs only), button fills the rest of the card
            // width exactly — no inset.
            if !app.busy.is_empty() {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.add_space(8.0);
                    ui.label(egui::RichText::new(&app.busy)
                        .size(13.0).color(CYAN));
                });
            } else {
                let (label, fill, show_size) =
                    if app.platform_asset().is_some() {
                        if app.update_needed {
                            ("Update", egui::Color32::from_rgb(0x1d, 0x4e, 0x89), true)
                        } else if app.installed {
                            ("Open", egui::Color32::from_rgb(0x12, 0x1a, 0x2a), false)
                        } else {
                            ("Install", egui::Color32::from_rgb(0x12, 0x1a, 0x2a), true)
                        }
                    } else if app.android.is_some() && !app.web_url.is_empty() {
                        ("Get it on your phone / web",
                         egui::Color32::from_rgb(0x12, 0x1a, 0x2a), true)
                    } else if app.android.is_some() {
                        ("Get it on your phone",
                         egui::Color32::from_rgb(0x12, 0x1a, 0x2a), true)
                    } else {
                        ("Open web version",
                         egui::Color32::from_rgb(0x12, 0x1a, 0x2a), true)
                    };
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 0.0;
                    let size_w = if show_size && !app.size_label().is_empty() {
                        ui.allocate_ui_with_layout(egui::vec2(68.0, 38.0),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                ui.label(egui::RichText::new(format!(
                                    "↓ {}", app.size_label()))
                                    .size(12.0).color(MUTED));
                            });
                        68.0
                    } else { 0.0 };
                    let btn = egui::Button::new(
                        egui::RichText::new(label).size(14.0))
                        .fill(fill)
                        .stroke(egui::Stroke::new(1.0, BORDER))
                        .corner_radius(2.0)
                        .min_size(egui::vec2(inner - size_w, 38.0));
                    if ui.add(btn).clicked() {
                        if app.platform_asset().is_some() {
                            if app.installed && !app.update_needed {
                                if app.is_self() {
                                    self.detail = Some(app.repo.clone());
                                } else {
                                    self.open_counted(app, prefs);
                                }
                            } else {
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
                    let label = if app.update_needed { "Update now" }
                        else if app.installed { "Reinstall / patch" }
                        else { "Install" };
                    if ui.button(label).clicked() {
                        let _ = self.cmd.send(Cmd::Install(app.repo.clone()));
                    }
                    if app.installed && !app.is_self()
                        && ui.button("Uninstall").clicked() {
                        let _ = self.cmd.send(
                            Cmd::Uninstall(app.repo.clone()));
                    }
                }
                if !app.web_url.is_empty()
                    && ui.button("Open web version").clicked() {
                    engine::open_url(&app.web_url);
                }
                if ui.button("View on GitHub").clicked() {
                    engine::open_url(&app.html_url);
                }
                let mut auto = prefs.auto_for(&app.repo);
                if ui.checkbox(&mut auto, "Automatic updates").changed() {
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
                    });
                });
            }
            if !app.notes.trim().is_empty() {
                ui.add_space(10.0);
                ui.label(egui::RichText::new("Release notes")
                    .size(13.0).strong());
                egui::ScrollArea::vertical().max_height(220.0)
                    .show(ui, |ui| {
                        ui.label(egui::RichText::new(
                            app.notes.trim()).size(12.0));
                    });
            }
        });
        if !open { self.detail = None; }
    }

    fn settings_window(&mut self, ctx: &egui::Context, status: &str) {
        let mut open = true;
        let prefs = self.shared.lock().map(|s| s.prefs.clone())
            .unwrap_or_default();
        let mut new_prefs = prefs.clone();
        let resp = egui::Window::new("Settings")
            .open(&mut open)
            .resizable(false)
            .default_width(460.0)
            .frame(egui::Frame::new()
                .fill(egui::Color32::from_rgb(0x12, 0x1a, 0x2a))
                .stroke(egui::Stroke::new(1.0, BORDER))
                .corner_radius(8.0)
                .inner_margin(egui::Margin::same(14)))
            .show(ctx, |ui| {
            ui.horizontal(|ui| {
                if ui.button("Check for updates").clicked() {
                    let _ = self.cmd.send(Cmd::CheckNow);
                }
                if ui.button("Reinstall / patch").clicked() {
                    let _ = self.cmd.send(Cmd::ReinstallSelf);
                }
                ui.label(egui::RichText::new(status)
                    .size(11.5).color(MUTED));
            });
            ui.add_space(8.0);
            ui.checkbox(&mut new_prefs.start_with_windows,
                "Start with Windows");
            ui.checkbox(&mut new_prefs.boot_minimized,
                "Boot minimized to the tray");
            ui.checkbox(&mut new_prefs.server_mode,
                "Server mode (quiet: checks every 30 minutes)");
            ui.label(egui::RichText::new(
                "Closing the window hides to the tray. Updates keep \
                 installing in the background, this launcher included. \
                 Quit lives on the tray icon's right-click menu.")
                .size(11.0).color(MUTED));
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.button("Capture screenshots").clicked() {
                    self.show_settings = false;
                    self.screenshot_arm = true;
                    ctx.request_repaint();
                }
                ui.label(egui::RichText::new(
                    "Saves main + settings as one tall PNG in Downloads.")
                    .color(MUTED).size(11.0));
            });
            ui.add_space(6.0);
            let mut diag_on = diag::enabled();
            if ui.checkbox(&mut diag_on, "Diagnostics logging").changed() {
                diag::set_enabled(diag_on);
            }
            ui.horizontal(|ui| {
                if ui.button("Copy log").clicked() {
                    ctx.copy_text(diag::read_log());
                    self.status_note = "Log copied.".into();
                }
                ui.label(egui::RichText::new(
                    diag::log_path().display().to_string())
                    .color(MUTED).size(11.0));
            });
            ui.add_space(6.0);
            ui.label(egui::RichText::new(format!(
                "Launching Reality v{} — keeps Shawn's apps installed \
                 and up to date.", catalog::VERSION))
                .color(MUTED).size(11.0));
        });
        if new_prefs.start_with_windows != prefs.start_with_windows
            || new_prefs.boot_minimized != prefs.boot_minimized
            || new_prefs.server_mode != prefs.server_mode {
            diag::log(format!(
                "settings: start_with_windows={} boot_minimized={} server_mode={}",
                new_prefs.start_with_windows, new_prefs.boot_minimized,
                new_prefs.server_mode));
            if let Ok(mut s) = self.shared.lock() {
                s.prefs.start_with_windows = new_prefs.start_with_windows;
                s.prefs.boot_minimized = new_prefs.boot_minimized;
                s.prefs.server_mode = new_prefs.server_mode;
                engine::save_prefs(&s.prefs);
            }
            engine::reconcile_autostart(&new_prefs);
        }
        if let Some(resp) = resp {
            self.settings_rect = Some(resp.response.rect);
            self.screenshot_ppp = ctx.pixels_per_point();
        }
        if !open { self.show_settings = false; }
    }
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
// running copy instead of starting another tray icon ----
#[cfg(target_os = "windows")]
fn single_instance() -> bool {
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::System::Threading::{
        CreateEventW, CreateMutexW, OpenEventW, SetEvent,
        WaitForSingleObject, EVENT_MODIFY_STATE,
    };
    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }
    unsafe {
        let mutex_name = wide("LaunchingReality.SingleInstance");
        let mutex = CreateMutexW(std::ptr::null(), 0, mutex_name.as_ptr());
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let event_name = wide("LaunchingReality.ShowWindow");
            let ev = OpenEventW(EVENT_MODIFY_STATE, 0, event_name.as_ptr());
            if !ev.is_null() {
                SetEvent(ev);
                CloseHandle(ev);
            }
            diag::init();
            diag::log("second launch: signalled running copy, exiting");
            return false;
        }
        // Leak the mutex handle on purpose: held for process life.
        let _ = mutex;
        let event_name = wide("LaunchingReality.ShowWindow");
        let ev = CreateEventW(std::ptr::null(), 0, 0, event_name.as_ptr());
        let ev_addr = ev as usize;
        std::thread::spawn(move || {
            let ev = ev_addr as *mut core::ffi::c_void;
            loop {
                if WaitForSingleObject(ev, u32::MAX) == WAIT_OBJECT_0 {
                    dispatch_tray(TrayAction::Show);
                } else { break; }
            }
        });
        true
    }
}
#[cfg(not(target_os = "windows"))]
fn single_instance() -> bool { true }

fn main() -> eframe::Result<()> {
    if !single_instance() { return Ok(()); }
    let start_hidden = std::env::args().any(|a| a == "--minimized");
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
    eframe::run_native("Launching Reality", options,
        Box::new(move |cc| Ok(Box::new(App::new(cc, start_hidden)))))
}
