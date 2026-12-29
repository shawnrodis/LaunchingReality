//! Diagnostics log: on by default, toggle + Copy in Settings.
//! Same pattern as the rest of the fleet.

use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

pub fn app_dir() -> PathBuf {
    if let Ok(d) = std::env::var("LAUNCHING_REALITY_DIR") {
        if !d.trim().is_empty() { return PathBuf::from(d); }
    }
    // Known Folder Documents (may be redirected, e.g. OneDrive),
    // not USERPROFILE\Documents.
    let docs = dirs::document_dir()
        .or_else(|| std::env::var("USERPROFILE")
            .map(|p| PathBuf::from(p).join("Documents")).ok())
        .or_else(|| std::env::var("HOME")
            .map(|h| PathBuf::from(h).join("Documents")).ok())
        .unwrap_or_else(|| PathBuf::from("."));
    docs.join("Launching Reality")
}
pub fn log_path() -> PathBuf { app_dir().join("launching-reality.log") }
fn pref_path() -> PathBuf { app_dir().join("diagnostics-logging.txt") }
pub fn fingerprint_path() -> PathBuf { app_dir().join("installed-fingerprint.txt") }

static ENABLED: AtomicBool = AtomicBool::new(true);
static LOCK: Mutex<()> = Mutex::new(());

pub fn init() {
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
    let body = format!(
        "Launching Reality diagnostic ({reason})\n         trigger: {}\n\n{}\n",
        sanitize_spawn_arg(trigger), copy_log_text());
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
    format!("Launching Reality diagnostics (copied {} UTC, \
             newest {} of {} lines)\n{}",
        crate::engine::chrono_stamp(), lines.len() - start,
        lines.len(), lines[start..].join("\n"))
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
            let _ = writeln!(f,
                "[{secs}] CRASH Launching Reality pid={} thread={:?}\n  {payload}\n  at {loc}\n{bt}",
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
    fn transition_logs_only_on_change() {
        assert!(log_transition("test-key", "state=a"));
        assert!(!log_transition("test-key", "state=a"));
        assert!(log_transition("test-key", "state=b"));
    }
}
