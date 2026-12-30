//! Export installed apps' logs as one sanitized zip in
//! Downloads: per-app diagnostics + crash logs, plus a
//! manifest of versions. "Send log" (card menu / Settings)
//! instead opens a prefilled GitHub issue draft in that app's
//! own repo: nothing is uploaded by the app, no token is
//! involved — the user reads the draft, edits it, and submits
//! it (or closes the tab) themselves.

use crate::catalog::AppInfo;
use crate::diag;
use std::collections::HashSet;
use std::path::PathBuf;

const MAX_PER_FILE: usize = 512 * 1024;

/// Redact home paths, usernames, IPs, URLs with credentials,
/// and token-ish values before anything leaves the machine.
pub fn sanitize(text: &str) -> String {
    let mut out = text.to_string();
    for var in ["USERPROFILE", "HOME"] {
        if let Ok(v) = std::env::var(var) {
            if v.len() > 3 {
                out = out.replace(&v, "~");
                out = out.replace(&v.replace('\\', "/"), "~");
            }
        }
    }
    if let Ok(u) = std::env::var("USERNAME") {
        if u.len() > 2 {
            out = out.replace(&format!("\\{u}\\"), "\\<user>\\");
            out = out.replace(&format!("/{u}/"), "/<user>/");
        }
    }
    out.lines().map(|line| {
        let mut l = line.to_string();
        // IPv4 addresses.
        let bytes: Vec<char> = l.chars().collect();
        let mut res = String::new();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i].is_ascii_digit() {
                let mut j = i;
                while j < bytes.len()
                    && (bytes[j].is_ascii_digit() || bytes[j] == '.') {
                    j += 1;
                }
                let tok: String = bytes[i..j].iter().collect();
                let parts: Vec<&str> = tok.split('.').collect();
                if parts.len() == 4 && parts.iter().all(|p|
                    !p.is_empty() && p.len() <= 3
                        && p.parse::<u32>().map(|n| n <= 255)
                            .unwrap_or(false)) {
                    res.push_str("<ip>");
                } else {
                    res.push_str(&tok);
                }
                i = j;
            } else {
                res.push(bytes[i]);
                i += 1;
            }
        }
        l = res;
        for key in ["token", "password", "secret", "api_key",
                    "apikey", "authorization"] {
            let low = l.to_lowercase();
            if let Some(pos) = low.find(key) {
                if let Some(eq) = l[pos..].find(['=', ':']) {
                    let vstart = pos + eq + 1;
                    let vend = l[vstart..].find(char::is_whitespace)
                        .map(|i| vstart + i).unwrap_or(l.len());
                    l = format!("{}<redacted>{}",
                        &l[..vstart], &l[vend..]);
                }
            }
        }
        if let Some(pos) = l.find("://") {
            if let Some(at) = l[pos..].find('@') {
                l = format!("{}://<redacted>@{}",
                    &l[..pos], &l[pos + at + 1..]);
            }
        }
        l
    }).collect::<Vec<_>>().join("\n")
}

fn known_log_names(repo: &str) -> &'static [&'static str] {
    match repo {
        "FileNamerAI" => &["filenamer_diagnostics.log"],
        "PaperTrail" => &["papertrail_diagnostics.log"],
        "UtilityCloset" => &["utilitycloset-diagnostics.log"],
        "MasteringReality" => &["mastering-reality.log"],
        "LevelingReality" => &["leveling-reality.log"],
        "LaunchingReality" => &["launching-reality.log"],
        "Homestead" | "Picket" => &["diagnostics.log"],
        _ => &[],
    }
}

fn search_roots(app: &AppInfo) -> Vec<PathBuf> {
    search_roots_for(app, cfg!(target_os = "macos"))
}

fn search_roots_for(app: &AppInfo, is_macos: bool)
    -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let mut push = |p: PathBuf| {
        if !roots.contains(&p) { roots.push(p); }
    };
    // Flutter app-support lives at %APPDATA%/<company>/<product>;
    // off-Mac, Mastering/Leveling logs sit under Documents
    // (possibly OneDrive-redirected), so scan those roots.
    // On macOS Documents is TCC-protected and is never a
    // scan root — app logs live in Application Support.
    for var in ["APPDATA", "LOCALAPPDATA"] {
        if let Ok(v) = std::env::var(var) { push(PathBuf::from(v)); }
    }
    if let Some(d) = dirs::data_dir() { push(d); }
    if let Some(d) = dirs::data_local_dir() { push(d); }
    if !is_macos {
        if let Some(d) = dirs::document_dir() { push(d); }
    }
    if let Ok(home) = std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME")) {
        if !is_macos {
            push(PathBuf::from(&home).join("Documents"));
            push(PathBuf::from(&home).join("OneDrive")
                .join("Documents"));
        }
        push(PathBuf::from(home).join("Library")
            .join("Application Support"));
    }
    push(std::env::temp_dir());
    if !app.exe_path.is_empty() {
        if let Some(parent) = PathBuf::from(&app.exe_path).parent() {
            push(parent.to_path_buf());
        }
    }
    roots
}

/// Generic folder names that sit between an app-data root
/// and the app's own folder: Flutter's default company
/// folder is literally com.example, and logs usually live
/// in a logs/ subfolder. Neither contains the app name, so
/// the old name-match descent never reached
/// %APPDATA%\\com.example\\<product>\\logs\\*.log.
fn generic_folder(name: &str) -> bool {
    matches!(name, "comexample" | "comshawnrodis" | "logs"
        | "log" | "diagnostics" | "flutter" | "data"
        | "appdata" | "roaming" | "local")
}

fn scan(dir: &PathBuf, depth: usize, app: &AppInfo,
        ours_ancestor: bool,
        seen: &mut HashSet<PathBuf>, files: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let known = known_log_names(&app.repo);
    let repo_low = app.repo.to_lowercase();
    let name_low = app.name.to_lowercase().replace(' ', "");
    let norm = |n: &str| n.to_lowercase()
        .replace([' ', '-', '_', '.'], "");
    for e in entries.flatten() {
        let p = e.path();
        if p.is_dir() {
            if depth < 4 {
                let dn = norm(&p.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default());
                let ours = ours_ancestor
                    || dn.contains(&repo_low)
                    || dn.contains(&name_low)
                    || (repo_low.contains(&dn) && dn.len() > 3);
                // Descend into our folders, generic company/
                // log folders on the way to them, and (at the
                // root) any company folder.
                if depth == 0 || ours || generic_folder(&dn) {
                    scan(&p, depth + 1, app, ours, seen, files);
                }
            }
            continue;
        }
        let base = p.file_name().map(|n|
            n.to_string_lossy().to_lowercase()).unwrap_or_default();
        // Rotated logs (.log.old) are still the app's logs.
        let stem = base.strip_suffix(".old").unwrap_or(&base);
        if !stem.ends_with(".log") { continue; }
        let parent = norm(&p.parent()
            .and_then(|d| d.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default());
        let ours = ours_ancestor
            || known.iter().any(|k| stem == *k
                && (*k != "diagnostics.log"
                    || parent.contains(&repo_low)
                    || parent.contains(&name_low)))
            || (stem.contains("diagnostics")
                && (parent.contains(&repo_low)
                    || parent.contains(&name_low)))
            || ((stem.contains(&repo_low)
                 || stem.replace(['-', '_'], "")
                     .contains(&name_low))
                && depth > 0);
        if ours && seen.insert(p.clone()) {
            files.push(p);
        }
    }
}

/// Log files for one app: known diagnostics names anywhere
/// under app-data/documents roots, plus crash logs in
/// Downloads matching its name.
fn app_log_files(app: &AppInfo) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    let mut files = Vec::new();
    for root in search_roots(app) {
        scan(&root, 0, app, false, &mut seen, &mut files);
    }
    let needle = app.repo.to_lowercase();
    let needle2 = app.name.to_lowercase().replace(' ', "-");
    if let Ok(entries) = std::fs::read_dir(diag::downloads_dir()) {
        for e in entries.flatten() {
            let p = e.path();
            let name = p.file_name().map(|n|
                n.to_string_lossy().to_lowercase()).unwrap_or_default();
            if name.ends_with(".log") && name.contains("crash")
                && (name.contains(&needle) || name.contains(&needle2)
                    || (app.is_self()
                        && name.contains("launching-reality")))
                && seen.insert(p.clone()) {
                files.push(p);
            }
        }
    }
    files.sort();
    files
}

fn tail_text(path: &PathBuf) -> Option<String> {
    let data = std::fs::read(path).ok()?;
    let start = data.len().saturating_sub(MAX_PER_FILE);
    Some(String::from_utf8_lossy(&data[start..]).into_owned())
}

// Minimal stored (uncompressed) zip writer with CRC-32.
fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else { crc >> 1 };
        }
    }
    !crc
}

fn write_zip(path: &PathBuf, entries: &[(String, Vec<u8>)])
    -> Result<(), String> {
    let mut out: Vec<u8> = Vec::new();
    let mut central: Vec<u8> = Vec::new();
    for (name, data) in entries {
        let offset = out.len() as u32;
        let crc = crc32(data);
        let n = name.as_bytes();
        let mut local = Vec::new();
        local.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        local.extend_from_slice(&20u16.to_le_bytes());
        local.extend_from_slice(&0u16.to_le_bytes()); // flags
        local.extend_from_slice(&0u16.to_le_bytes()); // stored
        local.extend_from_slice(&0u16.to_le_bytes()); // time
        local.extend_from_slice(&0x21u16.to_le_bytes()); // date
        local.extend_from_slice(&crc.to_le_bytes());
        local.extend_from_slice(&(data.len() as u32).to_le_bytes());
        local.extend_from_slice(&(data.len() as u32).to_le_bytes());
        local.extend_from_slice(&(n.len() as u16).to_le_bytes());
        local.extend_from_slice(&0u16.to_le_bytes());
        local.extend_from_slice(n);
        out.extend_from_slice(&local);
        out.extend_from_slice(data);

        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0x21u16.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&(data.len() as u32).to_le_bytes());
        central.extend_from_slice(&(data.len() as u32).to_le_bytes());
        central.extend_from_slice(&(n.len() as u16).to_le_bytes());
        central.extend_from_slice(&[0u8; 12]);
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(n);
    }
    let cd_offset = out.len() as u32;
    out.extend_from_slice(&central);
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(central.len() as u32).to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    std::fs::write(path, out).map_err(|e| e.to_string())
}

fn stamp() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs()).unwrap_or(0);
    format!("{secs}")
}

/// Export logs for the given apps (installed only) into one
/// zip in Downloads. Returns the zip path.
pub fn export_logs(apps: &[AppInfo], label: &str)
    -> Result<PathBuf, String> {
    let mut entries: Vec<(String, Vec<u8>)> = Vec::new();
    let own_log = diag::read_log();
    let own_recent: Vec<&str> = own_log.lines().collect();
    let own_recent = &own_recent[own_recent.len()
        .saturating_sub(200)..];
    let mut manifest = format!("{}\nLaunching Reality log export\n",
        diag::health_line(diag::recent_error_count(
            own_recent.iter().copied())));
    manifest.push_str(&format!("exported_at_unix={}\n\n", stamp()));
    for app in apps.iter().filter(|a| a.installed) {
        manifest.push_str(&format!(
            "{} ({}) installed={} latest={} update_needed={}\n",
            app.name, app.repo,
            if app.installed_version.is_empty() { "?" }
                else { &app.installed_version },
            app.version, app.update_needed));
        let files = app_log_files(app);
        if files.is_empty() {
            manifest.push_str("  logs: none found\n");
        }
        for f in files {
            let base = f.file_name().map(|n|
                n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "log.txt".into());
            if let Some(text) = tail_text(&f) {
                // Each shared log starts with a health line:
                // Launching Reality's own carries live state;
                // another app's carries its catalog verdict
                // (uptime/build unknown from here).
                let errors = diag::recent_error_count(
                    text.lines());
                let health = if app.is_self() {
                    diag::health_line(errors)
                } else {
                    diag::health_line_for(&app.repo,
                        if app.installed_version.is_empty() {
                            "unknown"
                        } else { &app.installed_version },
                        "unknown",
                        &format!("{}-{}", std::env::consts::OS,
                                 std::env::consts::ARCH),
                        None,
                        if app.update_needed {
                            "update-available"
                        } else if app.update_unknown {
                            "unknown"
                        } else { "up-to-date" },
                        errors)
                };
                let text = format!("{health}\n{text}");
                manifest.push_str(&format!(
                    "  logs: {base} ({} bytes, sanitized)\n",
                    text.len()));
                entries.push((format!("{}/{base}", app.repo),
                              sanitize(&text).into_bytes()));
            }
        }
    }
    entries.insert(0, ("manifest.txt".into(),
                       sanitize(&manifest).into_bytes()));
    let path = diag::downloads_dir().join(format!(
        "launching-reality-logs-{label}-{}.zip", stamp()));
    write_zip(&path, &entries)?;
    diag::log(format!(
        "log export: {} file(s) -> {}",
        entries.len(), path.display()));
    Ok(path)
}


/// Whole-URL budget for a prefilled issue. GitHub and browsers
/// accept more, but a handler in the chain (rundll32, a browser,
/// a proxy) gets unhappy well before the theoretical limit;
/// 6k is safe everywhere and still holds dozens of log lines.
const MAX_ISSUE_URL_LEN: usize = 6000;

fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9'
            | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// owner/repo for an app's own GitHub repo, from its catalog
/// html_url (the Homestead Companion card points at Homestead,
/// which is where its issues belong). Falls back to
/// shawnrodis/<repo>. None when neither looks like a repo path,
/// so a bad catalog entry can never send a log elsewhere.
fn repo_path(app: &AppInfo) -> Option<String> {
    let valid = |seg: &str| !seg.is_empty() && seg.len() <= 100
        && seg.chars().all(|c| c.is_ascii_alphanumeric()
            || matches!(c, '-' | '_' | '.'));
    if let Some(rest) = app.html_url.trim().trim_end_matches('/')
        .strip_prefix("https://github.com/") {
        let parts: Vec<&str> = rest.split('/').collect();
        if parts.len() == 2 && parts[0] == "shawnrodis"
            && valid(parts[1]) {
            return Some(rest.to_string());
        }
    }
    if app.repo == "HomesteadCompanion" {
        return Some("shawnrodis/Homestead".into());
    }
    if valid(&app.repo) {
        return Some(format!("shawnrodis/{}", app.repo));
    }
    None
}

fn issue_body(name: &str, installed: &str, latest: &str,
              log_tail: &str, truncated: bool) -> String {
    let note = if truncated {
        " (newest lines only — the full log was too long for a \
         link; Export all logs in Launching Reality grabs all of it)"
    } else { "" };
    let health = if name == "Launching Reality" {
        diag::health_line(diag::recent_error_count(
            log_tail.lines()))
    } else {
        diag::health_line_for(name,
            if installed.is_empty() { "unknown" } else { installed },
            "unknown",
            &format!("{}-{}", std::env::consts::OS,
                     std::env::consts::ARCH),
            None,
            if !latest.is_empty() && latest != installed {
                "update-available"
            } else { "up-to-date" },
            diag::recent_error_count(log_tail.lines()))
    };
    format!(
        "{health}\n\nWhat happened:\n\n\n---\n{name} installed={} latest={}\n\
         OS: {} {} ({})\nLaunching Reality {} (build {})\n\n\
         Log{note} (sanitized — review before submitting):\n```\n{log_tail}\n```\n",
        if installed.is_empty() { "?" } else { installed },
        if latest.is_empty() { "?" } else { latest },
        std::env::consts::OS, diag::os_version_string(),
        std::env::consts::ARCH,
        crate::catalog::VERSION, diag::BUILD_STAMP)
}

/// Prefilled new-issue URL carrying the tail of `log`, sanitized
/// again on the way in. At most MAX_ISSUE_URL_LEN characters.
fn build_issue_url(path: &str, name: &str, installed: &str,
                   latest: &str, log: &str) -> String {
    let title = format!("Log report ({name} {})",
        if installed.is_empty() { latest } else { installed });
    let base = format!(
        "https://github.com/{path}/issues/new?title={}&body=",
        percent_encode(&title));
    // Defang code fences so a log line cannot break out of the
    // fenced block in the issue.
    let clean: Vec<String> = sanitize(log).lines()
        .map(|l| l.replace("```", "'''")).collect();
    let clean = if clean.is_empty() {
        vec!["(no log found)".to_string()]
    } else { clean };
    let body = |lines: &[&str], trunc: bool| percent_encode(
        &issue_body(name, installed, latest, &lines.join("\n"), trunc));
    // Grow from the newest line backwards while it still fits;
    // a single over-long line keeps its tail.
    let mut kept: Vec<&str> = Vec::new();
    let mut truncated = false;
    for line in clean.iter().rev() {
        let mut trial: Vec<&str> = vec![line.as_str()];
        trial.extend(kept.iter().copied());
        if base.len() + body(&trial, true).len() <= MAX_ISSUE_URL_LEN {
            kept = trial;
        } else {
            truncated = true;
            if kept.is_empty() {
                let mut lo = 0usize;
                let mut hi = line.len();
                while lo < hi {
                    let mid = (lo + hi + 1) / 2;
                    let start = (line.len() - mid..=line.len())
                        .find(|i| line.is_char_boundary(*i))
                        .unwrap_or(line.len());
                    if base.len() + body(&[&line[start..]], true).len()
                        <= MAX_ISSUE_URL_LEN {
                        lo = mid;
                    } else { hi = mid - 1; }
                }
                let start = (line.len() - lo..=line.len())
                    .find(|i| line.is_char_boundary(*i))
                    .unwrap_or(line.len());
                return format!("{base}{}", body(&[&line[start..]], true));
            }
            break;
        }
    }
    if kept.len() < clean.len() { truncated = true; }
    format!("{base}{}", body(&kept, truncated))
}

/// "Send log" for one app: prefilled issue in its own repo with
/// the newest sanitized lines of its diagnostics + crash logs.
pub fn send_log_url(app: &AppInfo) -> Result<String, String> {
    let path = repo_path(app)
        .ok_or_else(|| format!("no GitHub repo known for {}", app.name))?;
    let mut log = String::new();
    for f in app_log_files(app) {
        if let Some(text) = tail_text(&f) {
            let base = f.file_name().map(|n|
                n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "log".into());
            log.push_str(&format!("== {base} ==\n{text}\n"));
        }
    }
    if app.is_self() && log.is_empty() {
        log = diag::read_log();
    }
    Ok(build_issue_url(&path, &app.name, &app.installed_version,
                       &app.version, &log))
}

/// "Send log" in Settings: Launching Reality's own log (read
/// fresh, so the click itself is in it) to its own repo.
pub fn send_own_log_url() -> String {
    build_issue_url("shawnrodis/LaunchingReality", "Launching Reality",
                    crate::catalog::VERSION, crate::catalog::VERSION,
                    &diag::read_log())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sanitize_redacts() {
        let s = sanitize(
            "ip 192.168.1.50 token=abc123 rtsp://user:pass@host/x v1.2.3");
        assert!(s.contains("<ip>"), "{s}");
        assert!(!s.contains("abc123"), "{s}");
        assert!(!s.contains("user:pass"), "{s}");
        assert!(s.contains("v1.2.3"), "{s}");
    }
    #[test]
    fn exporter_descends_com_example_flutter_logs() {
        // %APPDATA%\com.example\<product>\logs\*.log: the
        // company folder and the logs folder carry no app
        // name, so name-match descent missed these entirely.
        let root = std::env::temp_dir().join(format!(
            "lr-logexport-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let logs = root.join("com.example")
            .join("utility_closet_flutter").join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::write(logs.join("utilitycloset.log"),
                       "hello").unwrap();
        std::fs::write(logs.join("utilitycloset.log.old"),
                       "older").unwrap();
        // Another app's folder must not leak in.
        let other = root.join("com.example")
            .join("someone_else").join("logs");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("theirs.log"), "no").unwrap();
        let app = AppInfo { repo: "UtilityCloset".into(),
            name: "Utility Closet".into(),
            ..Default::default() };
        let mut seen = HashSet::new();
        let mut files = Vec::new();
        scan(&root, 0, &app, false, &mut seen, &mut files);
        let names: Vec<String> = files.iter().map(|f|
            f.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert!(names.contains(&"utilitycloset.log".to_string()),
                "{names:?}");
        assert!(names.contains(
            &"utilitycloset.log.old".to_string()), "{names:?}");
        assert!(!names.contains(&"theirs.log".to_string()),
                "{names:?}");
        let _ = std::fs::remove_dir_all(&root);
    }
    #[test]
    fn zip_roundtrip_header() {
        let dir = std::env::temp_dir().join("lr-zip-test");
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("t.zip");
        write_zip(&p, &[("a.txt".into(), b"hello".to_vec())]).unwrap();
        let data = std::fs::read(&p).unwrap();
        assert_eq!(&data[0..4], b"PK\x03\x04");
        assert!(data.windows(5).any(|w| w == b"hello"));
    }
    #[test]
    fn issue_url_budget_newest_lines_and_redaction() {
        let mut log: String = (0..500).map(|i|
            format!("event number {i} with some detail text"))
            .collect::<Vec<_>>().join("\n");
        log.push_str("\nlogin token=abc123 from 192.168.1.50 ``` fence");
        let url = build_issue_url("shawnrodis/LaunchingReality",
            "Launching Reality", "0.1.0", "0.1.0", &log);
        assert!(url.len() <= MAX_ISSUE_URL_LEN, "{} chars", url.len());
        assert!(url.starts_with(
            "https://github.com/shawnrodis/LaunchingReality/issues/new?title="));
        assert!(url.contains("event%20number%20499"));
        assert!(!url.contains("event%20number%200%20"));
        assert!(url.contains("newest%20lines%20only"));
        assert!(!url.contains("abc123"));
        assert!(!url.contains("192.168"));
        assert_eq!(url.matches("%60%60%60").count(), 2, "only the body fences");
    }
    #[test]
    fn issue_url_short_log_whole_and_huge_line_tail() {
        let url = build_issue_url("shawnrodis/Picket", "Picket",
            "1.3.0", "1.3.0", "started\nready");
        assert!(url.contains("started") && url.contains("ready"));
        assert!(!url.contains("newest%20lines%20only"));
        let huge = format!("{}TAIL-MARKER", "x".repeat(50_000));
        let url = build_issue_url("shawnrodis/Picket", "Picket",
            "1.3.0", "1.3.0", &huge);
        assert!(url.len() <= MAX_ISSUE_URL_LEN);
        assert!(url.contains("TAIL-MARKER"));
        let empty = build_issue_url("shawnrodis/Picket", "Picket",
            "", "", "");
        assert!(empty.contains("no%20log%20found"));
    }
    #[test]
    fn repo_path_own_repo_only() {
        let mut app = AppInfo::default();
        app.repo = "HomesteadCompanion".into();
        app.html_url = "https://github.com/shawnrodis/Homestead".into();
        assert_eq!(repo_path(&app).as_deref(),
                   Some("shawnrodis/Homestead"));
        app.html_url = "https://github.com/someoneelse/Evil".into();
        assert_eq!(repo_path(&app).as_deref(),
                   Some("shawnrodis/Homestead"));
        app.repo = "../evil".into();
        app.html_url = "https://example.com/x".into();
        assert_eq!(repo_path(&app), None);
    }

    #[test]
    fn macos_search_roots_never_documents() {
        // Guard: no macOS log-export scan root may be a
        // Documents path (scanning it TCC-prompts).
        let app = crate::catalog::AppInfo::default();
        for root in search_roots_for(&app, true) {
            assert!(!root.components().any(|c|
                c.as_os_str() == "Documents"),
                "macOS scan root is Documents: {}",
                root.display());
        }
    }

}
