//! Diagnostics log: on by default, toggle + Copy in Settings.
//! Same pattern as the rest of the fleet.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

/// macOS home for state/cache/icons/logs/prefs:
/// ~/Library/Application Support/Launching Reality.
/// Documents is TCC-protected on macOS, so living there
/// meant a permission prompt (and a hard failure when
/// denied) for an app that has no business in Documents.
pub fn macos_app_dir(home: &Path) -> PathBuf {
    home.join("Library").join("Application Support")
        .join("Launching Reality")
}

/// Where macOS builds kept everything before the move.
pub fn legacy_macos_app_dir(home: &Path) -> PathBuf {
    home.join("Documents").join("Launching Reality")
}

/// Pure path decision, testable off-Mac. The
/// LAUNCHING_REALITY_DIR override wins everywhere,
/// unchanged. macOS uses Application Support; every
/// other platform keeps Documents exactly as before.
pub fn app_dir_for(is_macos: bool,
                   override_dir: Option<&str>,
                   home: Option<&Path>,
                   documents: Option<&Path>) -> PathBuf {
    if let Some(d) = override_dir {
        if !d.trim().is_empty() { return PathBuf::from(d); }
    }
    if is_macos {
        if let Some(home) = home {
            return macos_app_dir(home);
        }
    }
    documents.map(|d| d.join("Launching Reality"))
        .unwrap_or_else(|| PathBuf::from(".")
            .join("Launching Reality"))
}

pub fn app_dir() -> PathBuf {
    // Known Folder Documents (may be redirected, e.g. OneDrive),
    // not USERPROFILE\Documents. Only consulted off-Mac,
    // so a Mac never even resolves Documents for its
    // own state.
    let documents = if cfg!(target_os = "macos") {
        None
    } else {
        dirs::document_dir()
            .or_else(|| std::env::var("USERPROFILE")
                .map(|p| PathBuf::from(p).join("Documents")).ok())
            .or_else(|| std::env::var("HOME")
                .map(|h| PathBuf::from(h).join("Documents")).ok())
    };
    let home = std::env::var_os("HOME").map(PathBuf::from)
        .filter(|h| !h.as_os_str().is_empty())
        .or_else(dirs::home_dir);
    app_dir_for(cfg!(target_os = "macos"),
        std::env::var("LAUNCHING_REALITY_DIR").ok().as_deref(),
        home.as_deref(), documents.as_deref())
}

/// Marker written into the new macOS dir BEFORE the legacy
/// Documents dir is touched. If the one-time TCC prompt
/// is denied, the marker is already there, so the legacy
/// dir is never touched again and the prompt never
/// repeats. The legacy dir is copied from, never deleted.
pub const MIGRATION_MARKER: &str = ".migrated-from-documents";

/// Known small files carried over from the legacy dir:
/// state, prefs, tracked installs, history, backoffs,
/// notes, fingerprint, logs. Anything not listed (the
/// catalog cache, installer cache) regenerates or already
/// lives in Application Support on Mac.
pub const MIGRATION_FILES: &[&str] = &[
    "state.json",
    "prefs.json",
    "installed.json",
    "update-history.txt",
    "force-backoff.json",
    "rollback-hold.json",
    "install-attempts.json",
    "last-updated.json",
    "pending-self-update.json",
    "card-notes.json",
    "installed-fingerprint.txt",
    "diagnostics-logging.txt",
    "launching-reality.log",
    "launching-reality.log.old",
    "launching-reality-panic.log",
];

/// Copy one file only when the destination is missing;
/// existing new-dir files always win. Best-effort: a
/// denied/unreadable legacy file is skipped, not fatal.
fn copy_if_missing(src: &Path, dst: &Path) -> bool {
    if dst.exists() { return false; }
    if let Some(parent) = dst.parent() {
        if std::fs::create_dir_all(parent).is_err() {
            return false;
        }
    }
    std::fs::copy(src, dst).is_ok()
}

/// Recursive copy (cache/icons) filling in only missing
/// destination files. Symlinks are not followed.
fn copy_tree_if_missing(src: &Path, dst: &Path) -> usize {
    let mut copied = 0;
    let Ok(entries) = std::fs::read_dir(src) else {
        return 0 };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else { continue };
        let target = dst.join(entry.file_name());
        if kind.is_dir() {
            copied += copy_tree_if_missing(
                &entry.path(), &target);
        } else if kind.is_file()
            && copy_if_missing(&entry.path(), &target) {
            copied += 1;
        }
    }
    copied
}

/// One-time legacy Documents -> Application Support
/// migration. Returns how many files were copied, or
/// None when it did not run (marker already present, or
/// the marker could not be written — in which case the
/// legacy dir is left untouched and a later launch may
/// retry writing the marker). The marker is written
/// before any legacy access, so even a denied TCC prompt
/// is asked at most once, ever.
pub fn migrate_legacy_dir(new_dir: &Path, legacy_dir: &Path)
    -> Option<usize> {
    if new_dir == legacy_dir { return None; }
    let marker = new_dir.join(MIGRATION_MARKER);
    if marker.exists() { return None; }
    std::fs::create_dir_all(new_dir).ok()?;
    // Marker first, before touching legacy. create_new so
    // a racing second process that already wrote it wins
    // and this one never touches legacy either.
    let mut f = std::fs::OpenOptions::new()
        .write(true).create_new(true).open(&marker).ok()?;
    let _ = writeln!(f,
        "state moved from ~/Documents/Launching Reality \
         to ~/Library/Application Support/Launching Reality; \
         the old folder is left in place and never read again");
    drop(f);
    let mut copied = 0;
    for name in MIGRATION_FILES {
        if copy_if_missing(&legacy_dir.join(name),
                           &new_dir.join(name)) {
            copied += 1;
        }
    }
    copied += copy_tree_if_missing(
        &legacy_dir.join("cache").join("icons"),
        &new_dir.join("cache").join("icons"));
    Some(copied)
}

/// Run the macOS migration once per process, before any
/// prefs/state/log read. No-op off-Mac and when the
/// LAUNCHING_REALITY_DIR override is set (the override
/// names the dir, unchanged). Returns files copied.
pub fn migrate_macos_legacy_once() -> Option<usize> {
    static ONCE: std::sync::OnceLock<Option<usize>> =
        std::sync::OnceLock::new();
    *ONCE.get_or_init(|| {
        if !cfg!(target_os = "macos") { return None; }
        if std::env::var("LAUNCHING_REALITY_DIR")
            .map(|d| !d.trim().is_empty()).unwrap_or(false) {
            return None;
        }
        let home = std::env::var_os("HOME").map(PathBuf::from)
            .filter(|h| !h.as_os_str().is_empty())
            .or_else(dirs::home_dir)?;
        migrate_legacy_dir(&macos_app_dir(&home),
                           &legacy_macos_app_dir(&home))
    })
}

pub fn log_path() -> PathBuf { app_dir().join("launching-reality.log") }
fn pref_path() -> PathBuf { app_dir().join("diagnostics-logging.txt") }
pub fn fingerprint_path() -> PathBuf { app_dir().join("installed-fingerprint.txt") }

static ENABLED: AtomicBool = AtomicBool::new(true);
static LOCK: Mutex<()> = Mutex::new(());

static STARTED: std::sync::OnceLock<std::time::Instant> =
    std::sync::OnceLock::new();
static UPDATE_STATUS: Mutex<String> = Mutex::new(String::new());

pub fn init() {
    let _ = STARTED.set(std::time::Instant::now());
    // macOS: one-time Documents -> Application Support
    // migration before the first prefs/state/log read.
    let _ = migrate_macos_legacy_once();
    let saved = std::fs::read_to_string(pref_path()).ok();
    ENABLED.store(!matches!(saved.as_deref().map(str::trim),
        Some(t) if t.eq_ignore_ascii_case("off")), Ordering::Relaxed);
}
pub fn enabled() -> bool { ENABLED.load(Ordering::Relaxed) }
pub fn set_enabled(on: bool) {
    ENABLED.store(on, Ordering::Relaxed);
    let _ = std::fs::create_dir_all(app_dir());
    let _ = std::fs::write(pref_path(), if on { "on" } else { "off" });
}

/// Rotate at 1 MB: delete the old .old FIRST, then rename.
/// Renaming over an existing .old fails on Windows, which
/// left the log growing past the cap forever.
pub fn rotate_log_if_needed(path: &PathBuf, max_bytes: u64) {
    if std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
        > max_bytes {
        let old = path.with_extension("log.old");
        let _ = std::fs::remove_file(&old);
        let _ = std::fs::rename(path, &old);
    }
}

pub fn log(msg: impl AsRef<str>) {
    if !enabled() { return; }
    {
        let _guard = LOCK.lock();
        let _ = std::fs::create_dir_all(app_dir());
        let path = log_path();
        rotate_log_if_needed(&path, 1024 * 1024);
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
            let _ = writeln!(f, "[{secs}] {}", msg.as_ref());
        }
    }
    // Downloads diagnostic copy on the events Shawn needs to
    // upload: quarantine suspected, blocked spawns, update
    // failures. Deduped per reason per session, pruned to
    // the newest 10, sanitized log tail only.
    let m = msg.as_ref();
    let reason = if m.contains("quarantine_suspected=true") {
        Some("quarantine-suspected")
    } else if m.contains("blocked_suspected=true") {
        Some("blocked-spawn")
    } else if m.contains("update failed") || m.contains("install failed")
        || m.contains("relaunch failed") {
        Some("update-failure")
    } else { None };
    if let Some(reason) = reason {
        write_downloads_diagnostic(reason, m);
    }
}

static DOWNLOADS_DIAG_SEEN: std::sync::LazyLock<Mutex<
    std::collections::HashSet<String>>> =
    std::sync::LazyLock::new(|| Mutex::new(
        std::collections::HashSet::new()));

/// Timestamped diagnostic copy in the real Downloads known
/// folder: LaunchingReality-diagnostic-<reason>-<epoch>.log
/// with the triggering line + sanitized log tail. One per
/// reason per session; newest 10 kept. Also the manual
/// export path (reason "manual").
pub fn write_downloads_diagnostic(reason: &str, trigger: &str)
    -> Option<PathBuf> {
    if reason != "manual" {
        let Ok(mut seen) = DOWNLOADS_DIAG_SEEN.lock() else {
            return None };
        // Key includes the trigger's app name when present so
        // two different quarantined apps each get a file.
        let key = format!("{reason}:{}",
            trigger.split_whitespace().take(3)
                .collect::<Vec<_>>().join(" "));
        if !seen.insert(key) { return None; }
    }
    let dir = downloads_dir();
    let _ = std::fs::create_dir_all(&dir);
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs()).unwrap_or(0);
    let name = format!(
        "LaunchingReality-diagnostic-{reason}-{secs}.log");
    let path = dir.join(&name);
    // Health line first, then the diagnostic header, then
    // the copied log (its own health line dropped — one only).
    let copy = copy_log_text();
    let (health, rest) = copy.split_once('\n')
        .unwrap_or((copy.as_str(), ""));
    let body = format!(
        "{health}\nLaunching Reality diagnostic ({reason})\n         trigger: {}\n\n{rest}\n",
        sanitize_spawn_arg(trigger));
    if std::fs::write(&path, body).is_err() { return None; }
    // Prune to newest 10 diagnostic copies.
    if let Ok(entries) = std::fs::read_dir(&dir) {
        let mut files: Vec<PathBuf> = entries.flatten()
            .map(|e| e.path())
            .filter(|f| f.file_name().map(|n| n.to_string_lossy()
                .starts_with("LaunchingReality-diagnostic-"))
                .unwrap_or(false))
            .collect();
        files.sort();
        while files.len() > 10 {
            let _ = std::fs::remove_file(files.remove(0));
        }
    }
    log(format!("diagnostic copy written to Downloads: {name}"));
    Some(path)
}

static THROTTLE: std::sync::LazyLock<Mutex<std::collections::HashMap<String,
    (std::time::Instant, u64)>>> =
    std::sync::LazyLock::new(|| Mutex::new(
        std::collections::HashMap::new()));
/// Log at most once per `secs` for a key; repeats are counted
/// and the count rides the next line that does get through,
/// so a stuck loop is visible without flooding the log.
pub fn log_throttled(key: &str, msg: impl AsRef<str>, secs: u64) {
    let now = std::time::Instant::now();
    let suppressed = {
        let Ok(mut map) = THROTTLE.lock() else { return };
        match map.get_mut(key) {
            Some((last, count))
                if now.duration_since(*last).as_secs() < secs => {
                *count += 1;
                return;
            }
            Some((last, count)) => {
                let suppressed = *count;
                *last = now;
                *count = 0;
                suppressed
            }
            None => {
                map.insert(key.to_string(), (now, 0));
                0
            }
        }
    };
    if suppressed > 0 {
        log(format!("{} (+{suppressed} repeats suppressed)",
                    msg.as_ref()));
    } else {
        log(msg);
    }
}

static TRANSITIONS: std::sync::LazyLock<Mutex<std::collections::HashMap<String,
    String>>> = std::sync::LazyLock::new(|| Mutex::new(
        std::collections::HashMap::new()));
/// Log only when the line for a key changes (state
/// transitions), not on every pass that re-observes it.
/// Returns true when it logged.
pub fn log_transition(key: &str, msg: impl AsRef<str>) -> bool {
    let msg = msg.as_ref();
    {
        let Ok(mut map) = TRANSITIONS.lock() else {
            return false };
        if map.get(key).map(|v| v.as_str()) == Some(msg) {
            return false;
        }
        map.insert(key.to_string(), msg.to_string());
    }
    log(msg);
    true
}

/// Sanitize one spawn argument for the log: URLs collapse to
/// their length (a prefilled-issue URL carries log text), the
/// home folder collapses to ~, long args truncate.
pub fn sanitize_spawn_arg(arg: &str) -> String {
    if arg.contains("://") {
        return format!("<url {} chars>", arg.chars().count());
    }
    let mut out = arg.to_string();
    for var in ["USERPROFILE", "HOME"] {
        if let Ok(home) = std::env::var(var) {
            if !home.is_empty() && out.starts_with(&home) {
                out = format!("~{}", &out[home.len()..]);
                break;
            }
        }
    }
    if out.chars().count() > 90 {
        out = format!("{}…",
            out.chars().take(90).collect::<String>());
    }
    out
}

fn exe_basename(program: &str) -> &str {
    program.rsplit(['\\', '/']).next().unwrap_or(program)
}

/// One line per console-capable spawn, so a stray console
/// window can be pinned to the exact launch that made it:
/// when, in what context, child pid, exe basename, sanitized
/// args, and the creation flags it was given. The log line's
/// own [epoch] prefix is the timestamp; ts= repeats it so
/// the line stands alone when copied out.
pub fn log_spawn(context: &str, pid: Option<u32>, program: &str,
                 args: &[String], flags: Option<u32>) {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs()).unwrap_or(0);
    let args: Vec<String> = args.iter()
        .map(|a| sanitize_spawn_arg(a)).collect();
    let line = format!(
        "spawn: ts={secs} context={context} parent_pid={} pid={} exe={} args={args:?} flags={}",
        std::process::id(),
        pid.map(|p| p.to_string()).unwrap_or_else(|| "?".into()),
        exe_basename(program),
        flags.map(|f| format!("0x{f:08x}"))
            .unwrap_or_else(|| "none".into()));
    // Detection spawns repeat every
    // pass per app; throttle those lines to one per kind
    // per 5 minutes (suppressed count rides the next line).
    // Install/helper spawns always log.
    if context.starts_with("detect:") {
        let kind = context.split_whitespace().next()
            .unwrap_or(context);
        log_throttled(&format!("spawn-{kind}"), line, 300);
    } else {
        log(line);
    }
}

/// Matching exit line for spawns we wait on.
pub fn log_spawn_exit(context: &str, pid: Option<u32>,
                      code: Option<i32>) {
    let line = format!(
        "spawn-exit: context={context} pid={} code={code:?}",
        pid.map(|p| p.to_string()).unwrap_or_else(|| "?".into()));
    if context.starts_with("detect:") {
        let kind = context.split_whitespace().next()
            .unwrap_or(context);
        log_throttled(&format!("spawn-exit-{kind}"), line, 300);
    } else {
        log(line);
    }
}


/// Record the self-update verdict for the health line
/// (set by the engine after each catalog pass).
pub fn set_update_status(status: &str) {
    if let Ok(mut slot) = UPDATE_STATUS.lock() {
        *slot = status.to_string();
    }
}
fn update_status() -> String {
    UPDATE_STATUS.lock().ok()
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.clone())
        .unwrap_or_else(|| "unknown".into())
}
pub fn uptime_secs() -> u64 {
    STARTED.get().map(|t| t.elapsed().as_secs()).unwrap_or(0)
}
fn health_slug(v: &str) -> String {
    let slug: String = v.chars().map(|c|
        if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
            c
        } else { '-' }).collect();
    let mut collapsed = String::new();
    for c in slug.chars() {
        if c == '-' && collapsed.ends_with('-') { continue; }
        collapsed.push(c);
    }
    let slug = collapsed.trim_matches('-');
    if slug.is_empty() { "unknown".into() }
    else { slug.chars().take(60).collect() }
}
/// Error-ish lines in a log tail (cheap scan, no parsing).
pub fn recent_error_count<'a>(
    lines: impl Iterator<Item = &'a str>) -> usize {
    lines.filter(|l| {
        let low = l.to_ascii_lowercase();
        low.contains("error") || low.contains("failed")
            || low.contains("crash")
    }).count()
}
/// One-line health summary: first line of every copied or
/// shared log, so a pasted tail identifies itself even when
/// the session-start line has scrolled out of the budget.
pub fn health_line(errors_recent: usize) -> String {
    health_line_for("LaunchingReality",
        crate::catalog::VERSION, BUILD_STAMP,
        &format!("{}-{}", std::env::consts::OS,
                 std::env::consts::ARCH),
        Some(uptime_secs()), &update_status(), errors_recent)
}
pub fn health_line_for(app: &str, version: &str, build: &str,
                       os: &str, uptime_s: Option<u64>,
                       update: &str, errors_recent: usize)
    -> String {
    format!("health: app={} version={} build={} os={} \
             uptime_s={} update={} errors_recent={errors_recent}",
        health_slug(app), health_slug(version),
        health_slug(build), health_slug(os),
        uptime_s.map(|u| u.to_string())
            .unwrap_or_else(|| "unknown".into()),
        health_slug(update))
}

/// Parse an HTTP Date header (IMF-fixdate, GMT) to epoch
/// seconds. Manual: no date-parser dependency for one header.
pub fn parse_http_date_epoch(v: &str) -> Option<i64> {
    // "Wed, 30 Dec 2026 16:49:15 GMT"
    let parts: Vec<&str> = v.split_whitespace().collect();
    if parts.len() != 6 { return None; }
    let day: i64 = parts[1].parse().ok()?;
    let month: i64 = match parts[2] {
        "Jan" => 1, "Feb" => 2, "Mar" => 3, "Apr" => 4,
        "May" => 5, "Jun" => 6, "Jul" => 7, "Aug" => 8,
        "Sep" => 9, "Oct" => 10, "Nov" => 11, "Dec" => 12,
        _ => return None,
    };
    let year: i64 = parts[3].parse().ok()?;
    let hms: Vec<i64> = parts[4].split(':')
        .map(|p| p.parse().ok()).collect::<Option<Vec<_>>>()?;
    if hms.len() != 3 { return None; }
    // Days since epoch (Howard Hinnant's civil algorithm).
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some(days * 86400 + hms[0] * 3600 + hms[1] * 60 + hms[2])
}
fn now_epoch() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64).unwrap_or(0)
}
static SERVER_CLOCK_OFFSET: Mutex<Option<i64>> = Mutex::new(None);
/// Remember the GitHub Date header from any response (no log
/// line per response — the offset is logged once, before an
/// update download/install, by log_update_preflight).
pub fn note_server_date(date: Option<&str>) {
    if let Some(server) = date.and_then(parse_http_date_epoch) {
        if let Ok(mut slot) = SERVER_CLOCK_OFFSET.lock() {
            *slot = Some(now_epoch() - server);
        }
    }
}
/// Log clock skew vs the server Date header. Logging only —
/// a skewed clock never blocks an update; it just explains
/// TLS/rate-limit weirdness in the log. Warns past 5 minutes.
pub fn log_clock_skew(date: Option<&str>) {
    note_server_date(date);
    let offset = SERVER_CLOCK_OFFSET.lock().ok()
        .and_then(|slot| *slot);
    match offset {
        Some(off) if off.abs() > 300 => log(format!(
            "update preflight WARNING clock skew: \
             clock_offset_s={off} vs GitHub Date header \
             (>5 min — check the system clock; proceeding)")),
        Some(off) => log(format!(
            "update preflight: clock_offset_s={off} \
             vs GitHub Date header")),
        None => log(
            "update preflight: clock_offset_s=unknown \
             (no GitHub Date header seen yet)"),
    }
}
/// Before an update download/install: free space on the
/// target volume vs asset + margin (64 MiB + a quarter of
/// the asset for installer staging), and clock skew.
/// Warns only; the download/install still proceeds.
pub fn log_update_preflight(asset_name: &str, asset_size: u64,
                            target_dir: &std::path::Path) {
    // available_space needs an existing path: walk up.
    let mut dir = target_dir;
    while !dir.exists() {
        match dir.parent() {
            Some(parent) => dir = parent,
            None => break,
        }
    }
    let need = asset_size + 64 * 1024 * 1024 + asset_size / 4;
    match fs2::available_space(dir) {
        Ok(free) if free < need => log(format!(
            "update preflight WARNING disk space: {asset_name} \
             free_bytes={free} need_bytes={need} \
             (asset {asset_size} + margin) on {} — \
             download/install may fail",
            sanitize_spawn_arg(&dir.to_string_lossy()))),
        Ok(free) => log(format!(
            "update preflight: {asset_name} free_bytes={free} \
             need_bytes={need} (asset {asset_size} + margin)")),
        Err(e) => log(format!(
            "update preflight: {asset_name} free space \
             unknown ({e})")),
    }
    log_clock_skew(None);
}

/// UI freeze watchdog verdict (pure): a stall is a frame gap
/// past 2 s beyond the repaint cadence the previous frame
/// actually requested (idle visible repaints every 5 s by
/// design — that gap is not a freeze), capped at the 10 s
/// wake-from-sleep line. Returns the stall seconds to log.
pub fn ui_stall_secs(gap_s: f32, expected_s: f32,
                     hidden: bool) -> Option<f32> {
    if hidden || gap_s <= 2.0 || gap_s > 10.0 { return None; }
    (gap_s > expected_s + 2.0).then_some(gap_s)
}
static LAST_UI_STALL: Mutex<Option<std::time::Instant>> =
    Mutex::new(None);
/// Log a UI stall once, deduped to one line per minute so a
/// wedged UI cannot spam the log when frames resume.
pub fn log_ui_stall(gap_s: f32, expected_s: f32, hidden: bool) {
    let Some(stall) = ui_stall_secs(gap_s, expected_s, hidden)
    else { return };
    {
        let Ok(mut last) = LAST_UI_STALL.lock() else { return };
        if last.map(|t| t.elapsed().as_secs() < 60)
            .unwrap_or(false) {
            return;
        }
        *last = Some(std::time::Instant::now());
    }
    log(format!(
        "ui stall: frame gap {stall:.1}s \
         (expected repaint ~{expected_s:.1}s)"));
}
/// A single ui() pass that itself ran past 2 s is a freeze
/// regardless of cadence; same dedupe as log_ui_stall.
pub fn log_ui_pass_duration(dur: std::time::Duration) {
    if dur.as_secs_f32() <= 2.0 { return; }
    {
        let Ok(mut last) = LAST_UI_STALL.lock() else { return };
        if last.map(|t| t.elapsed().as_secs() < 60)
            .unwrap_or(false) {
            return;
        }
        *last = Some(std::time::Instant::now());
    }
    log(format!("ui stall: frame pass took {:.1}s",
                dur.as_secs_f32()));
}

pub fn read_log() -> String {
    std::fs::read_to_string(log_path()).unwrap_or_else(|_| "(no log yet)".into())
}

/// Newest ~24k chars for Copy log, whole lines, copied-at
/// header. Whole-log copy put newest lines at the tail where
/// paste targets truncate, showing only the oldest head.
pub fn copy_log_text() -> String {
    let all = read_log();
    let lines: Vec<&str> = all.lines().collect();
    let mut start = lines.len();
    let mut chars = 0usize;
    while start > 0 && chars + lines[start - 1].len() + 1 <= 24000 {
        start -= 1;
        chars += lines[start].len() + 1;
    }
    let kept = &lines[start..];
    format!("{}\nLaunching Reality diagnostics (copied {} UTC, \
             newest {} of {} lines)\n{}",
        health_line(recent_error_count(kept.iter().copied())),
        crate::engine::chrono_stamp(), kept.len(),
        lines.len(), kept.join("\n"))
}

/// Real Downloads folder via the OS Known Folder API
/// (SHGetKnownFolderPath FOLDERID_Downloads on Windows via
/// `dirs`), so a relocated/OneDrive Downloads matches
/// Explorer and the browser. USERPROFILE\Downloads was wrong
/// when Downloads is redirected (Shawn, 2026-12-25).
pub fn downloads_dir() -> PathBuf { downloads_dir_with_source().0 }
pub fn downloads_dir_with_source() -> (PathBuf, &'static str) {
    if let Some(d) = dirs::download_dir() {
        return (d, "known-folder");
    }
    if let Ok(p) = std::env::var("USERPROFILE") {
        return (PathBuf::from(p).join("Downloads"), "USERPROFILE fallback");
    }
    if let Ok(h) = std::env::var("HOME") {
        return (PathBuf::from(h).join("Downloads"), "HOME fallback");
    }
    (PathBuf::from("."), "cwd fallback")
}

/// Crash log in the real Downloads folder, so a crash is
/// findable without digging through Documents. Appends panic
/// message, location, and backtrace; also notes it in the
/// diagnostics log. Installed first thing in main.
pub fn install_crash_hook() {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs()).unwrap_or(0);
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            s.to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else { "(non-string panic payload)".into() };
        let loc = info.location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "unknown location".into());
        let bt = std::backtrace::Backtrace::force_capture();
        let path = downloads_dir().join("launching-reality-crash.log");
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true).append(true).open(&path) {
            let tail = read_log();
            let tail_lines: Vec<&str> = tail.lines().collect();
            let recent = &tail_lines[tail_lines.len()
                .saturating_sub(200)..];
            let _ = writeln!(f,
                "{}\n[{secs}] CRASH Launching Reality pid={} thread={:?}\n  {payload}\n  at {loc}\n{bt}",
                health_line(recent_error_count(
                    recent.iter().copied())),
                std::process::id(),
                std::thread::current().name().unwrap_or("unnamed"));
        }
        // Disk panic log beside state.json as well as in
        // Downloads: Companion's crash badge reads the app
        // dir, and it must exist even if Downloads moved.
        let _ = std::fs::create_dir_all(app_dir());
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true).append(true)
            .open(app_dir().join("launching-reality-panic.log")) {
            let _ = writeln!(f,
                "[{secs}] CRASH Launching Reality pid={} {payload} at {loc}",
                std::process::id());
        }
        log(format!("CRASH: {payload} at {loc} (crash log in Downloads)"));
        prev(info);
    }));
}

pub const BUILD_STAMP: &str = match option_env!("LAUNCHING_REALITY_BUILD_STAMP") {
    Some(s) => s,
    None => "unknown",
};

/// Why this session is ending, for the session-end log line:
/// set by the quit/update paths, "window-closed" otherwise.
/// A missing session-end after a session-start is itself the
/// signal (crash, kill, power loss).
static SESSION_END_REASON: Mutex<&'static str> = Mutex::new("window-closed");
pub fn note_session_end_reason(reason: &'static str) {
    if let Ok(mut slot) = SESSION_END_REASON.lock() { *slot = reason; }
}
pub fn session_end_reason() -> &'static str {
    SESSION_END_REASON.lock().map(|g| *g).unwrap_or("window-closed")
}

/// OS name + version/build for the startup line (consts::OS only
/// says "windows", not which build). Cached, best-effort.
pub fn os_version_string() -> String {
    static CACHE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| {
        #[cfg(target_os = "windows")]
        {
            // Registry API, never a reg.exe child: a tray app
            // spawning reg.exe at startup is a Defender
            // false-positive shape (quarantined 2026-12-28).
            let read = |name: &str| -> Option<String> {
                use windows::core::HSTRING;
                use windows::Win32::System::Registry::{
                    RegCloseKey, RegOpenKeyExW, RegQueryValueExW,
                    HKEY_LOCAL_MACHINE, KEY_QUERY_VALUE,
                    REG_VALUE_TYPE,
                };
                unsafe {
                    let mut key = Default::default();
                    let sub = HSTRING::from(
                        r"SOFTWARE\Microsoft\Windows NT\CurrentVersion");
                    if RegOpenKeyExW(HKEY_LOCAL_MACHINE, &sub,
                                     Some(0), KEY_QUERY_VALUE,
                                     &mut key).0 != 0 {
                        return None;
                    }
                    let mut ty = REG_VALUE_TYPE(0);
                    let mut buf = vec![0u8; 512];
                    let mut len = buf.len() as u32;
                    let rc = RegQueryValueExW(
                        key, &HSTRING::from(name), None,
                        Some(&mut ty), Some(buf.as_mut_ptr()),
                        Some(&mut len));
                    let _ = RegCloseKey(key);
                    if rc.0 != 0 { return None; }
                    buf.truncate(len as usize);
                    // REG_DWORD (UBR) is 4 raw bytes.
                    if ty.0 == 4 && buf.len() >= 4 {
                        return Some(u32::from_le_bytes(
                            [buf[0], buf[1], buf[2], buf[3]])
                            .to_string());
                    }
                    let units: Vec<u16> = buf.chunks_exact(2)
                        .map(|c| u16::from_le_bytes([c[0], c[1]]))
                        .take_while(|u| *u != 0).collect();
                    let s = String::from_utf16_lossy(&units)
                        .trim().to_string();
                    (!s.is_empty()).then_some(s)
                }
            };
            let product = read("ProductName").unwrap_or_else(|| "Windows".into());
            let build = read("CurrentBuild").unwrap_or_default();
            let ubr = read("UBR").unwrap_or_default();
            let display = read("DisplayVersion").unwrap_or_default();
            return format!("{product} {display} build {build}.{ubr}")
                .split_whitespace().collect::<Vec<_>>().join(" ");
        }
        #[cfg(target_os = "macos")]
        {
            let read = |arg: &str| -> String {
                let mut cmd = std::process::Command::new("sw_vers");
                cmd.arg(arg)
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped());
                match cmd.spawn() {
                    Ok(child) => {
                        log_spawn("startup:os-version",
                            Some(child.id()), "sw_vers",
                            &[arg.to_string()], None);
                        child.wait_with_output()
                            .map(|o| String::from_utf8_lossy(&o.stdout)
                                .trim().to_string())
                            .unwrap_or_default()
                    }
                    Err(_) => String::new(),
                }
            };
            return format!("{} {} ({})", read("-productName"),
                read("-productVersion"), read("-buildVersion"))
                .split_whitespace().collect::<Vec<_>>().join(" ");
        }
        #[allow(unreachable_code)]
        {
            std::fs::read_to_string("/etc/os-release").ok()
                .and_then(|t| t.lines().find_map(|l| {
                    l.strip_prefix("PRETTY_NAME=")
                        .map(|v| v.trim_matches('"').to_string())
                })).unwrap_or_else(|| "unknown".into())
        }
    }).clone()
}

/// Short form of an update fingerprint (name|size|updated|digest).
pub fn fingerprint_short(fp: &str) -> String {
    let parts: Vec<&str> = fp.split('|').collect();
    if parts.len() == 4 {
        let digest = parts[3].trim_start_matches("sha256:");
        format!("{}@{} size={} digest={}", parts[0], parts[2], parts[1],
            &digest[..digest.len().min(12)])
    } else if fp.is_empty() {
        "none recorded".to_string()
    } else {
        fp.chars().take(80).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn spawn_args_sanitized() {
        // URLs (prefilled issue drafts carry log text) never
        // land in the spawn line.
        assert_eq!(
            sanitize_spawn_arg("https://example.com/x?body=secret"),
            "<url 33 chars>");
        // Long args truncate.
        let long = "a".repeat(200);
        assert_eq!(sanitize_spawn_arg(&long).chars().count(), 91);
        // Short plain args pass through.
        assert_eq!(sanitize_spawn_arg("/S"), "/S");
        assert_eq!(exe_basename(r"C:\Windows\System32\explorer.exe"),
                   "explorer.exe");
        assert_eq!(exe_basename("/usr/bin/open"), "open");
    }
    #[test]
    fn rotation_deletes_old_first() {
        let dir = std::env::temp_dir().join(format!(
            "lr-diag-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("launching-reality.log");
        std::fs::write(&path, vec![b'x'; 2000]).unwrap();
        std::fs::write(dir.join("launching-reality.log.old"),
                       b"previous").unwrap();
        rotate_log_if_needed(&path, 1024);
        // The new .old is the rotated log, not the stale one,
        // and the live log is gone (recreated on next write).
        assert_eq!(std::fs::metadata(
            dir.join("launching-reality.log.old")).unwrap().len(),
            2000);
        assert!(!path.exists());
        // Under the cap: untouched.
        std::fs::write(&path, b"small").unwrap();
        rotate_log_if_needed(&path, 1024);
        assert!(path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn app_dir_paths_by_platform() {
        let home = Path::new("/home/example");
        let docs = Path::new("/home/example/Documents");
        // macOS: Application Support, never Documents.
        assert_eq!(app_dir_for(true, None, Some(home),
                               Some(docs)),
            PathBuf::from("/home/example/Library/\
                Application Support/Launching Reality"));
        // Windows/other: Documents, unchanged.
        assert_eq!(app_dir_for(false, None, Some(home),
                               Some(docs)),
            PathBuf::from(
                "/home/example/Documents/Launching Reality"));
        // Override wins on both, unchanged; blank override
        // is ignored.
        assert_eq!(app_dir_for(true, Some("/tmp/lr"),
                               Some(home), Some(docs)),
            PathBuf::from("/tmp/lr"));
        assert_eq!(app_dir_for(false, Some("/tmp/lr"),
                               Some(home), Some(docs)),
            PathBuf::from("/tmp/lr"));
        assert_eq!(app_dir_for(true, Some("  "),
                               Some(home), Some(docs)),
            macos_app_dir(home));
        assert_eq!(legacy_macos_app_dir(home),
            PathBuf::from(
                "/home/example/Documents/Launching Reality"));
    }
    #[test]
    fn migration_copies_once_and_never_deletes() {
        let dir = std::env::temp_dir().join(format!(
            "lr-migrate-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let legacy = dir.join("Documents")
            .join("Launching Reality");
        let new = dir.join("Library")
            .join("Application Support")
            .join("Launching Reality");
        let icons = legacy.join("cache").join("icons");
        std::fs::create_dir_all(icons.join("thumbs")).unwrap();
        std::fs::write(legacy.join("state.json"), "state")
            .unwrap();
        std::fs::write(legacy.join("prefs.json"), "prefs")
            .unwrap();
        std::fs::write(legacy.join("card-notes.json"),
            "notes").unwrap();
        std::fs::write(legacy.join("launching-reality.log"),
            "log").unwrap();
        std::fs::write(icons.join("Picket.png"), "icon")
            .unwrap();
        std::fs::write(icons.join("thumbs")
            .join("Picket-144-x.png"), "thumb").unwrap();
        // Unknown legacy files are not carried over.
        std::fs::write(legacy.join("mystery.bin"), "no")
            .unwrap();
        // A file already in the new dir wins.
        std::fs::create_dir_all(&new).unwrap();
        std::fs::write(new.join("prefs.json"), "new prefs")
            .unwrap();

        let copied = migrate_legacy_dir(&new, &legacy)
            .expect("first migration runs");
        assert_eq!(copied, 5, "state, notes, log, icon, thumb");
        assert!(new.join(MIGRATION_MARKER).exists());
        assert_eq!(std::fs::read_to_string(
            new.join("state.json")).unwrap(), "state");
        assert_eq!(std::fs::read_to_string(
            new.join("prefs.json")).unwrap(), "new prefs");
        assert_eq!(std::fs::read_to_string(new.join("cache")
            .join("icons").join("thumbs")
            .join("Picket-144-x.png")).unwrap(), "thumb");
        assert!(!new.join("mystery.bin").exists());
        // Legacy left in place, untouched.
        assert_eq!(std::fs::read_to_string(
            legacy.join("state.json")).unwrap(), "state");

        // Marker present: never touches legacy again, even
        // if legacy changes afterwards (the denied-TCC
        // case: prompt asked at most once).
        std::fs::write(legacy.join("state.json"), "changed")
            .unwrap();
        std::fs::remove_file(new.join("card-notes.json"))
            .unwrap();
        assert_eq!(migrate_legacy_dir(&new, &legacy), None);
        assert_eq!(std::fs::read_to_string(
            new.join("state.json")).unwrap(), "state");
        assert!(!new.join("card-notes.json").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn migration_marker_written_even_without_legacy() {
        // Fresh Mac / legacy denied or absent: marker still
        // lands first, so no later launch goes looking in
        // Documents.
        let dir = std::env::temp_dir().join(format!(
            "lr-migrate-empty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let new = dir.join("new");
        let legacy = dir.join("missing-legacy");
        assert_eq!(migrate_legacy_dir(&new, &legacy), Some(0));
        assert!(new.join(MIGRATION_MARKER).exists());
        assert_eq!(migrate_legacy_dir(&new, &legacy), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn health_line_and_http_date() {
        let h = health_line_for("LaunchingReality", "0.1.0",
            "abc123", "windows-x86_64", Some(42),
            "up-to-date (installed v0.1.0)", 3);
        assert_eq!(h, "health: app=LaunchingReality \
            version=0.1.0 build=abc123 os=windows-x86_64 \
            uptime_s=42 update=up-to-date-installed-v0.1.0 \
            errors_recent=3");
        assert_eq!(parse_http_date_epoch(
            "Wed, 30 Dec 2026 16:49:15 GMT"),
            Some(1798649355));
        assert_eq!(parse_http_date_epoch("junk"), None);
        assert_eq!(recent_error_count(
            ["ok", "x failed", "ERROR y"].into_iter()), 2);
    }
    #[test]
    fn ui_stall_ignores_idle_cadence_and_sleep() {
        assert_eq!(ui_stall_secs(5.0, 5.0, false), None);
        assert_eq!(ui_stall_secs(3.0, 0.5, false), Some(3.0));
        assert_eq!(ui_stall_secs(3.0, 0.5, true), None);
        assert_eq!(ui_stall_secs(60.0, 0.5, false), None);
        assert_eq!(ui_stall_secs(1.0, 0.5, false), None);
    }
    #[test]
    fn transition_logs_only_on_change() {
        assert!(log_transition("test-key", "state=a"));
        assert!(!log_transition("test-key", "state=a"));
        assert!(log_transition("test-key", "state=b"));
    }
}
