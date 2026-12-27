//! Export installed apps' logs as one sanitized zip in
//! Downloads: per-app diagnostics + crash logs, plus a
//! manifest of versions. "Send log" on a card does one app.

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
    let mut roots = Vec::new();
    let mut push = |p: PathBuf| {
        if !roots.contains(&p) { roots.push(p); }
    };
    // Flutter app-support lives at %APPDATA%/<company>/<product>,
    // Mastering Reality uses literal USERPROFILE/Documents, and
    // Documents may be OneDrive-redirected: scan all roots.
    for var in ["APPDATA", "LOCALAPPDATA"] {
        if let Ok(v) = std::env::var(var) { push(PathBuf::from(v)); }
    }
    if let Some(d) = dirs::data_dir() { push(d); }
    if let Some(d) = dirs::data_local_dir() { push(d); }
    if let Some(d) = dirs::document_dir() { push(d); }
    if let Ok(home) = std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME")) {
        push(PathBuf::from(&home).join("Documents"));
        push(PathBuf::from(&home).join("OneDrive").join("Documents"));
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

fn scan(dir: &PathBuf, depth: usize, app: &AppInfo,
        seen: &mut HashSet<PathBuf>, files: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let known = known_log_names(&app.repo);
    let repo_low = app.repo.to_lowercase();
    let name_low = app.name.to_lowercase().replace(' ', "");
    for e in entries.flatten() {
        let p = e.path();
        if p.is_dir() {
            // Only descend into plausibly-ours folders past
            // depth 1 (company/product), to stay fast.
            if depth < 3 {
                let dn = p.file_name().map(|n|
                    n.to_string_lossy().to_lowercase()
                        .replace([' ', '-', '_'], ""))
                    .unwrap_or_default();
                if depth == 0 || dn.contains(&repo_low)
                    || dn.contains(&name_low)
                    || repo_low.contains(&dn) && dn.len() > 3 {
                    scan(&p, depth + 1, app, seen, files);
                }
            }
            continue;
        }
        let base = p.file_name().map(|n|
            n.to_string_lossy().to_lowercase()).unwrap_or_default();
        if !base.ends_with(".log") { continue; }
        let parent = p.parent().and_then(|d| d.file_name())
            .map(|n| n.to_string_lossy().to_lowercase()
                .replace([' ', '-', '_'], ""))
            .unwrap_or_default();
        let ours = known.iter().any(|k| base == *k
                && (*k != "diagnostics.log"
                    || parent.contains(&repo_low)
                    || parent.contains(&name_low)))
            || (base.contains("diagnostics")
                && (parent.contains(&repo_low)
                    || parent.contains(&name_low)))
            || ((base.contains(&repo_low)
                 || base.replace(['-', '_'], "").contains(&name_low))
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
        scan(&root, 0, app, &mut seen, &mut files);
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
    let mut manifest = String::from(
        "Launching Reality log export\n");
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
    fn zip_roundtrip_header() {
        let dir = std::env::temp_dir().join("lr-zip-test");
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("t.zip");
        write_zip(&p, &[("a.txt".into(), b"hello".to_vec())]).unwrap();
        let data = std::fs::read(&p).unwrap();
        assert_eq!(&data[0..4], b"PK\x03\x04");
        assert!(data.windows(5).any(|w| w == b"hello"));
    }
}
