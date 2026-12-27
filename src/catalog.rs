//! GitHub catalog: Shawn's app repos (topic `shawnrodis-app`),
//! latest release per app, platform classification, fingerprints.
//! Every request is ETag-conditional; 304s cost no rate limit and
//! the cached catalog opens instantly, offline included.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;

pub const OWNER: &str = "shawnrodis";
pub const TOPIC: &str = "shawnrodis-app";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Asset {
    pub name: String,
    pub url: String,
    pub size: u64,
    pub updated_at: String,
    pub digest: String,
}
impl Asset {
    pub fn fingerprint(&self) -> String {
        format!("{}|{}|{}|{}", self.name, self.size, self.updated_at, self.digest)
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ReleaseOption {
    pub version: String,
    pub windows: Option<Asset>,
    pub macos: Option<Asset>,
    pub android: Option<Asset>,
}
impl ReleaseOption {
    pub fn platform_asset(&self) -> Option<&Asset> {
        #[cfg(target_os = "windows")]
        { self.windows.as_ref() }
        #[cfg(target_os = "macos")]
        { self.macos.as_ref() }
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        { self.windows.as_ref().or(self.macos.as_ref()) }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AppInfo {
    pub repo: String,          // e.g. "LevelingReality"
    pub name: String,          // display name
    pub description: String,
    pub homepage: String,
    pub html_url: String,
    pub version: String,       // latest release version, "" if none
    pub notes: String,         // release notes (markdown, shown plain)
    #[serde(default)]
    pub release_date: String,  // published_at, for Recently updated sort
    pub windows: Option<Asset>,
    pub macos: Option<Asset>,
    pub android: Option<Asset>, // APK for QR
    pub web_url: String,        // web version, "" if none
    #[serde(default)]
    pub releases: Vec<ReleaseOption>, // for Choose version
    // Filled by installed detection (engine), not persisted in cache.
    #[serde(skip)]
    pub installed: bool,
    #[serde(skip)]
    pub installed_version: String,
    #[serde(skip)]
    pub exe_path: String,
    #[serde(skip)]
    pub update_needed: bool,
    #[serde(skip)]
    pub busy: String, // "", "Downloading…", "Installing…", "Deferred (in use)"
}
impl AppInfo {
    pub fn is_self(&self) -> bool { self.repo == "LaunchingReality" }
    /// Asset for this OS, if the app installs here.
    pub fn platform_asset(&self) -> Option<&Asset> {
        #[cfg(target_os = "windows")]
        { self.windows.as_ref() }
        #[cfg(target_os = "macos")]
        { self.macos.as_ref() }
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        { self.windows.as_ref().or(self.macos.as_ref()) }
    }
    pub fn qr_url(&self) -> String {
        if let Some(a) = &self.android { return a.url.clone(); }
        if !self.web_url.is_empty() { return self.web_url.clone(); }
        self.html_url.clone()
    }
    pub fn size_label(&self) -> String {
        match self.platform_asset().or(self.android.as_ref()) {
            Some(a) => fmt_size(a.size),
            None => String::new(),
        }
    }
}

pub fn fmt_size(bytes: u64) -> String {
    if bytes >= 1_000_000 { format!("{:.1} MB", bytes as f64 / 1_000_000.0) }
    else if bytes >= 1_000 { format!("{:.0} KB", bytes as f64 / 1_000.0) }
    else { format!("{bytes} B") }
}

pub fn version_tuple(v: &str) -> (u64, u64, u64) {
    let mut p = v.trim().trim_start_matches('v').split('.')
        .map(|s| s.chars().take_while(|c| c.is_ascii_digit())
            .collect::<String>().parse().unwrap_or(0));
    (p.next().unwrap_or(0), p.next().unwrap_or(0), p.next().unwrap_or(0))
}

/// Display names for known repos; new apps get a spaced-out name.
pub fn display_name(repo: &str) -> String {
    match repo {
        "Homestead" => "Homestead".into(),
        "HomesteadCompanion" => "Homestead Companion".into(),
        "PaperTrail" => "PaperTrail".into(),
        "Picket" => "Picket".into(),
        "LevelingReality" => "Leveling Reality".into(),
        "MasteringReality" => "Mastering Reality".into(),
        "PhotoCraftExpress" => "PhotoCraft Express".into(),
        "UtilityCloset" => "Utility Closet".into(),
        "Toolbox" => "Toolbox".into(),
        "FileNamerAI" => "File Namer AI".into(),
        "Lumpiacraft" => "Lumpiacraft".into(),
        "LaunchingReality" => "Launching Reality".into(),
        other => {
            let mut out = String::new();
            for (i, c) in other.chars().enumerate() {
                if i > 0 && c.is_uppercase()
                    && !other.chars().nth(i - 1).map(|p| p.is_uppercase()).unwrap_or(false) {
                    out.push(' ');
                }
                out.push(c);
            }
            out
        }
    }
}

fn classify(app: &mut AppInfo, assets: &[Asset]) {
    for a in assets {
        let n = a.name.to_ascii_lowercase();
        if n.ends_with(".exe") && n.contains("setup") {
            app.windows = Some(a.clone());
        } else if n.ends_with(".dmg") {
            app.macos = Some(a.clone());
        } else if n.ends_with(".apk") {
            // Prefer the universal APK over per-ABI splits for QR.
            let better = match &app.android {
                None => true,
                Some(cur) => cur.name.contains("arm64") && !n.contains("arm64"),
            };
            if better { app.android = Some(a.clone()); }
        }
    }
}

/// Pick the release that counts for an app: newest non-draft
/// `vX.Y.Z` (Homestead's companion-* track is its own card).
fn pick_release<'a>(releases: &'a [serde_json::Value], companion: bool)
    -> Option<&'a serde_json::Value> {
    releases.iter().find(|r| {
        if r["draft"].as_bool().unwrap_or(false) { return false; }
        let tag = r["tag_name"].as_str().unwrap_or("");
        if companion { tag.starts_with("companion-v") }
        else { tag.starts_with('v')
            && tag[1..].chars().next().map(|c| c.is_ascii_digit()).unwrap_or(false) }
    })
}

fn app_from(repo: &serde_json::Value, releases: &[serde_json::Value],
            companion: bool) -> AppInfo {
    let repo_name = repo["name"].as_str().unwrap_or("").to_string();
    let mut app = AppInfo {
        name: display_name(if companion { "HomesteadCompanion" } else { &repo_name }),
        repo: if companion { "HomesteadCompanion".into() } else { repo_name.clone() },
        description: if companion {
            "Android companion for Homestead: widgets, PC stats and wattage, Wake/Hibernate/Reboot, Find My Phone.".into()
        } else {
            repo["description"].as_str().unwrap_or("").to_string()
        },
        homepage: repo["homepage"].as_str().unwrap_or("").to_string(),
        html_url: repo["html_url"].as_str().unwrap_or("").to_string(),
        ..Default::default()
    };
    if !app.homepage.is_empty() && app.homepage.contains("github.io") {
        app.web_url = app.homepage.clone();
    }
    if let Some(rel) = pick_release(releases, companion) {
        let tag = rel["tag_name"].as_str().unwrap_or("");
        app.version = tag.trim_start_matches("companion-")
            .trim_start_matches('v').to_string();
        app.notes = rel["body"].as_str().unwrap_or("").to_string();
        app.release_date = rel["published_at"].as_str()
            .unwrap_or("").to_string();
        let assets: Vec<Asset> = rel["assets"].as_array().cloned()
            .unwrap_or_default().iter().map(|a| Asset {
                name: a["name"].as_str().unwrap_or("").into(),
                url: a["browser_download_url"].as_str().unwrap_or("").into(),
                size: a["size"].as_u64().unwrap_or(0),
                updated_at: a["updated_at"].as_str().unwrap_or("").into(),
                digest: a["digest"].as_str().unwrap_or("").into(),
            }).collect();
        classify(&mut app, &assets);
    }
    // Every release on this track, newest first (Choose version).
    for rel in releases.iter().filter(|r| {
        if r["draft"].as_bool().unwrap_or(false) { return false; }
        let tag = r["tag_name"].as_str().unwrap_or("");
        if companion { tag.starts_with("companion-v") }
        else { tag.starts_with('v')
            && tag[1..].chars().next().map(|c| c.is_ascii_digit()).unwrap_or(false) }
    }) {
        let tag = rel["tag_name"].as_str().unwrap_or("");
        let assets: Vec<Asset> = rel["assets"].as_array().cloned()
            .unwrap_or_default().iter().map(|a| Asset {
                name: a["name"].as_str().unwrap_or("").into(),
                url: a["browser_download_url"].as_str().unwrap_or("").into(),
                size: a["size"].as_u64().unwrap_or(0),
                updated_at: a["updated_at"].as_str().unwrap_or("").into(),
                digest: a["digest"].as_str().unwrap_or("").into(),
            }).collect();
        let mut holder = AppInfo::default();
        classify(&mut holder, &assets);
        app.releases.push(ReleaseOption {
            version: tag.trim_start_matches("companion-")
                .trim_start_matches('v').to_string(),
            windows: holder.windows,
            macos: holder.macos,
            android: holder.android,
        });
    }
    app
}

/// Build the catalog from raw API JSON (also used for the cache).
pub fn build_catalog(repos: &serde_json::Value,
                     releases: &HashMap<String, serde_json::Value>) -> Vec<AppInfo> {
    let mut apps = Vec::new();
    for repo in repos.as_array().cloned().unwrap_or_default() {
        let topics: Vec<&str> = repo["topics"].as_array().map(|t|
            t.iter().filter_map(|x| x.as_str()).collect()).unwrap_or_default();
        if !topics.contains(&TOPIC) { continue; }
        if repo["fork"].as_bool().unwrap_or(false)
            || repo["archived"].as_bool().unwrap_or(false) { continue; }
        let name = repo["name"].as_str().unwrap_or("").to_string();
        let rels: Vec<serde_json::Value> = releases.get(&name)
            .and_then(|v| v.as_array().cloned()).unwrap_or_default();
        apps.push(app_from(&repo, &rels, false));
        if name == "Homestead" && pick_release(&rels, true).is_some() {
            apps.push(app_from(&repo, &rels, true));
        }
    }
    // Self first, then alphabetical.
    apps.sort_by(|a, b| b.is_self().cmp(&a.is_self())
        .then(a.name.to_lowercase().cmp(&b.name.to_lowercase())));
    apps
}

// ---- ETag-conditional fetching with on-disk cache ----

fn cache_dir() -> PathBuf { crate::diag::app_dir().join("cache") }
fn etags_path() -> PathBuf { cache_dir().join("etags.json") }
fn body_path(url: &str) -> PathBuf {
    let key: String = url.chars().map(|c|
        if c.is_ascii_alphanumeric() { c } else { '_' }).collect();
    cache_dir().join(format!("{key}.json"))
}

fn load_etags() -> HashMap<String, String> {
    std::fs::read_to_string(etags_path()).ok()
        .and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}
fn save_etags(m: &HashMap<String, String>) {
    let _ = std::fs::create_dir_all(cache_dir());
    if let Ok(s) = serde_json::to_string(m) {
        write_atomic(&etags_path(), &s);
    }
}

// Rate-limit backoff: unauthenticated 304s still count against
// GitHub's 60/hr, so when remaining runs low (or 403/429 hits)
// stop calling the API until reset and serve cache instead.
static BACKOFF_UNTIL: std::sync::atomic::AtomicI64 =
    std::sync::atomic::AtomicI64::new(0);
fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64).unwrap_or(0)
}
fn backoff_active() -> bool {
    now_secs() < BACKOFF_UNTIL.load(std::sync::atomic::Ordering::Relaxed)
}
fn note_rate(resp: &ureq::Response) {
    let remaining: i64 = resp.header("x-ratelimit-remaining")
        .and_then(|v| v.parse().ok()).unwrap_or(99);
    let reset: i64 = resp.header("x-ratelimit-reset")
        .and_then(|v| v.parse().ok()).unwrap_or(0);
    if (remaining <= 5 || resp.status() == 403 || resp.status() == 429)
        && reset > now_secs() {
        BACKOFF_UNTIL.store(reset, std::sync::atomic::Ordering::Relaxed);
        crate::diag::log(format!(
            "catalog: rate limit low ({remaining} left), backing off {}s, serving cache",
            reset - now_secs()));
    }
}

fn write_atomic(path: &PathBuf, contents: &str) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = path.with_extension("tmp");
    if std::fs::write(&tmp, contents).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}
fn read_cached_json(url: &str) -> Option<serde_json::Value> {
    std::fs::read_to_string(body_path(url)).ok()
        .and_then(|s| serde_json::from_str(&s).ok())
}

/// GET JSON with If-None-Match. ureq returns 304 as Ok (only
/// 4xx/5xx are Err), so status is matched explicitly: a 304 has
/// an empty body and must reuse the cached body, never be parsed.
/// On any failure with a cache present, the cache wins — a good
/// catalog is never overwritten with an empty one.
pub fn get_json_cached(url: &str, etags: &mut HashMap<String, String>)
    -> Result<(serde_json::Value, bool), String> {
    if backoff_active() {
        if let Some(v) = read_cached_json(url) {
            return Ok((v, false));
        }
        return Err("GitHub rate limit, backing off".into());
    }
    let mut attempt = 0;
    loop {
        attempt += 1;
        let mut req = ureq::get(url).set("User-Agent", "LaunchingReality")
            .set("Accept", "application/vnd.github+json");
        if attempt == 1 {
            if let Some(tag) = etags.get(url) {
                req = req.set("If-None-Match", tag);
            }
        }
        match req.call() {
            Ok(resp) => {
                diag_rate(&resp, url);
                note_rate(&resp);
                match resp.status() {
                    304 => {
                        crate::diag::log(format!(
                            "catalog: 304 unchanged {url}"));
                        if let Some(v) = read_cached_json(url) {
                            return Ok((v, false));
                        }
                        // ETag without a body (cache lost): retry
                        // once unconditional to rebuild it.
                        if attempt == 1 {
                            etags.remove(url);
                            continue;
                        }
                        return Err("304 without cache".into());
                    }
                    200 => {
                        let tag = resp.header("etag").map(|t| t.to_string());
                        match resp.into_json::<serde_json::Value>() {
                            Ok(v) => {
                                // Body first, ETag only once the
                                // body is safely on disk.
                                if let Ok(text) = serde_json::to_string(&v) {
                                    write_atomic(&body_path(url), &text);
                                }
                                if let Some(tag) = tag {
                                    etags.insert(url.to_string(), tag);
                                }
                                return Ok((v, true));
                            }
                            Err(e) => {
                                if let Some(v) = read_cached_json(url) {
                                    crate::diag::log(format!(
                                        "catalog: bad JSON for {url} ({e}), keeping cache"));
                                    return Ok((v, false));
                                }
                                return Err(e.to_string());
                            }
                        }
                    }
                    other => {
                        if let Some(v) = read_cached_json(url) {
                            crate::diag::log(format!(
                                "catalog: HTTP {other} for {url}, keeping cache"));
                            return Ok((v, false));
                        }
                        return Err(format!("HTTP {other} for {url}"));
                    }
                }
            }
            Err(ureq::Error::Status(code, resp)) => {
                diag_rate(&resp, url);
                note_rate(&resp);
                if code == 304 {
                    if let Some(v) = read_cached_json(url) {
                        return Ok((v, false));
                    }
                    if attempt == 1 { etags.remove(url); continue; }
                }
                if let Some(v) = read_cached_json(url) {
                    crate::diag::log(format!(
                        "catalog: HTTP {code} for {url}, keeping cache"));
                    return Ok((v, false));
                }
                return Err(format!("HTTP {code} for {url}"));
            }
            Err(e) => {
                if let Some(v) = read_cached_json(url) {
                    crate::diag::log(format!(
                        "catalog: offline fallback for {url} ({e})"));
                    return Ok((v, false));
                }
                return Err(e.to_string());
            }
        }
    }
}

/// Has this repo's releases feed changed since last check? The
/// atom feed lives outside the API rate limit, so a 5-minute
/// pass costs one API call (repo list) plus atom 304s; the
/// releases API is only hit for repos that actually changed
/// (new release or same-version patch), on manual check, or
/// when no cached releases exist yet.
fn releases_changed(repo: &str, etags: &mut HashMap<String, String>) -> bool {
    let url = format!("https://github.com/{OWNER}/{repo}/releases.atom");
    let mut req = ureq::get(&url).set("User-Agent", "LaunchingReality");
    if let Some(tag) = etags.get(&url) {
        req = req.set("If-None-Match", tag);
    }
    match req.call() {
        Ok(resp) if resp.status() == 304 => false,
        Ok(resp) if resp.status() == 200 => {
            let tag = resp.header("etag").map(|t| t.to_string());
            match resp.into_string() {
                Ok(body) => {
                    let old = std::fs::read_to_string(body_path(&url))
                        .unwrap_or_default();
                    let changed = old != body;
                    write_atomic(&body_path(&url), &body);
                    if let Some(tag) = tag {
                        etags.insert(url.clone(), tag);
                    }
                    changed
                }
                Err(_) => true,
            }
        }
        // Feed unreachable: don't burn API calls guessing.
        _ => false,
    }
}

fn diag_rate(resp: &ureq::Response, url: &str) {
    let remaining = resp.header("x-ratelimit-remaining").unwrap_or("?");
    let limit = resp.header("x-ratelimit-limit").unwrap_or("?");
    crate::diag::log(format!(
        "github: {} {url} rate {remaining}/{limit}",
        resp.status()));
}

/// One batched pass: repo list (conditional), then releases
/// only for repos whose feed changed. `force` (manual check)
/// refetches every repo's releases. A repo whose releases
/// can't be fetched keeps its cached releases, so cards never
/// lose their version/installer and Companion never vanishes.
pub fn fetch_catalog(force: bool) -> Result<Vec<AppInfo>, String> {
    let mut etags = load_etags();
    let repos_url = format!(
        "https://api.github.com/users/{OWNER}/repos?per_page=100&type=owner");
    let (repos, fresh) = get_json_cached(&repos_url, &mut etags)?;
    crate::diag::log(format!("catalog: repo list {}",
        if fresh { "fetched" } else { "unchanged (304/cache)" }));
    // Safety net: full releases refresh every 6 hours even if
    // feeds look unchanged.
    let stamp_path = cache_dir().join("last-full-check.txt");
    let last_full: i64 = std::fs::read_to_string(&stamp_path).ok()
        .and_then(|s| s.trim().parse().ok()).unwrap_or(0);
    let full = force || now_secs() - last_full > 6 * 3600;
    let mut releases = HashMap::new();
    for repo in repos.as_array().cloned().unwrap_or_default() {
        let topics: Vec<&str> = repo["topics"].as_array().map(|t|
            t.iter().filter_map(|x| x.as_str()).collect()).unwrap_or_default();
        if !topics.contains(&TOPIC) { continue; }
        let name = repo["name"].as_str().unwrap_or("").to_string();
        let url = format!(
            "https://api.github.com/repos/{OWNER}/{name}/releases?per_page=10");
        let cached = read_cached_json(&url);
        let need = full || cached.is_none()
            || releases_changed(&name, &mut etags);
        if need {
            match get_json_cached(&url, &mut etags) {
                Ok((v, _)) => { releases.insert(name, v); }
                Err(e) => {
                    crate::diag::log(format!(
                        "catalog: releases for {name} failed: {e}"));
                    if let Some(v) = cached { releases.insert(name, v); }
                }
            }
        } else if let Some(v) = cached {
            releases.insert(name, v);
        }
    }
    if full && !backoff_active() {
        write_atomic(&stamp_path, &now_secs().to_string());
    }
    save_etags(&etags);
    let apps = build_catalog(&repos, &releases);
    // Never hand back a gutted catalog when the cache has a
    // good one (e.g. every releases call rate-limited).
    let good = apps.iter().filter(|a| !a.version.is_empty()).count();
    if good == 0 {
        let cached = cached_catalog();
        if cached.iter().any(|a| !a.version.is_empty()) {
            crate::diag::log(
                "catalog: fresh pass empty, keeping cached catalog");
            return Ok(cached);
        }
    }
    Ok(apps)
}

/// Catalog from cache only (instant open, no network).
pub fn cached_catalog() -> Vec<AppInfo> {
    let repos_url = format!(
        "https://api.github.com/users/{OWNER}/repos?per_page=100&type=owner");
    let repos: serde_json::Value = std::fs::read_to_string(body_path(&repos_url))
        .ok().and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(serde_json::Value::Array(vec![]));
    let mut releases = HashMap::new();
    for repo in repos.as_array().cloned().unwrap_or_default() {
        let name = repo["name"].as_str().unwrap_or("").to_string();
        let url = format!(
            "https://api.github.com/repos/{OWNER}/{name}/releases?per_page=10");
        if let Ok(s) = std::fs::read_to_string(body_path(&url)) {
            if let Ok(v) = serde_json::from_str(&s) {
                releases.insert(name, v);
            }
        }
    }
    build_catalog(&repos, &releases)
}

/// Icon cache: raw README icon per repo, ETag-conditional.
/// Returns the local file path when present.
pub fn icon_path(repo: &str) -> PathBuf {
    cache_dir().join("icons").join(format!("{repo}.png"))
}
pub fn refresh_icon(repo: &str, etags: &mut HashMap<String, String>) {
    if repo == "HomesteadCompanion" { return; }
    for file in ["assets/icon-readme.png", "assets/icon.png",
                 "docs/icon-readme.png", "docs/icon.png"] {
        let url = format!(
            "https://raw.githubusercontent.com/{OWNER}/{repo}/HEAD/{file}");
        let mut req = ureq::get(&url).set("User-Agent", "LaunchingReality");
        if let Some(tag) = etags.get(&url) {
            req = req.set("If-None-Match", tag);
        }
        match req.call() {
            Ok(resp) => {
                if let Some(tag) = resp.header("etag") {
                    etags.insert(url.clone(), tag.to_string());
                }
                let mut bytes = Vec::new();
                use std::io::Read;
                if resp.into_reader().take(4_000_000)
                    .read_to_end(&mut bytes).is_ok()
                    && bytes.len() > 8 && &bytes[1..4] == b"PNG" {
                    let path = icon_path(repo);
                    if let Some(parent) = path.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    let _ = std::fs::write(&path, &bytes);
                }
                return;
            }
            Err(ureq::Error::Status(304, _)) => return,
            Err(_) => continue,
        }
    }
}
pub fn refresh_icons(repos: &[String]) {
    let mut etags = load_etags();
    for r in repos { refresh_icon(r, &mut etags); }
    save_etags(&etags);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn versions_compare() {
        assert!(version_tuple("1.3.0") > version_tuple("v1.2.9"));
        assert_eq!(version_tuple("0.1.0"), (0, 1, 0));
        assert_eq!(version_tuple(""), (0, 0, 0));
    }
    #[test]
    fn names_prettify() {
        assert_eq!(display_name("LevelingReality"), "Leveling Reality");
        assert_eq!(display_name("SomeNewApp"), "Some New App");
        assert_eq!(display_name("Picket"), "Picket");
    }
    #[test]
    fn catalog_filters_topic_and_classifies() {
        let repos = serde_json::json!([
            {"name":"Toolbox","description":"tools","homepage":"https://shawnrodis.github.io/Toolbox/",
             "html_url":"https://github.com/shawnrodis/Toolbox","topics":["shawnrodis-app"]},
            {"name":"Random","description":"x","homepage":"","html_url":"","topics":[]},
            {"name":"Homestead","description":"home","homepage":"","html_url":"",
             "topics":["shawnrodis-app"]}
        ]);
        let mut releases = HashMap::new();
        releases.insert("Toolbox".into(), serde_json::json!([
            {"tag_name":"v1.0.0","body":"notes","draft":false,"assets":[
                {"name":"Toolbox_v1.0.0_arm64-v8a.apk","browser_download_url":"u1","size":10,"updated_at":"t","digest":"sha256:a"},
                {"name":"Toolbox_v1.0.0.apk","browser_download_url":"u2","size":20,"updated_at":"t","digest":"sha256:b"},
                {"name":"Toolbox_v1.0.0.html","browser_download_url":"u3","size":5,"updated_at":"t","digest":""}
            ]}]));
        releases.insert("Homestead".into(), serde_json::json!([
            {"tag_name":"companion-v0.12.0","body":"","draft":false,"assets":[
                {"name":"Homestead-Companion-v0.12.0.apk","browser_download_url":"uc","size":9,"updated_at":"t","digest":""}]},
            {"tag_name":"v2.9.0","body":"","draft":false,"assets":[
                {"name":"Homestead-Setup-v2.9.0.exe","browser_download_url":"uw","size":9,"updated_at":"t","digest":""}]}
        ]));
        let apps = build_catalog(&repos, &releases);
        assert_eq!(apps.len(), 3); // Toolbox, Homestead, Companion
        let tb = apps.iter().find(|a| a.repo == "Toolbox").unwrap();
        assert_eq!(tb.android.as_ref().unwrap().url, "u2"); // universal preferred
        assert_eq!(tb.web_url, "https://shawnrodis.github.io/Toolbox/");
        let hs = apps.iter().find(|a| a.repo == "Homestead").unwrap();
        assert_eq!(hs.version, "2.9.0");
        assert!(hs.windows.is_some());
        let comp = apps.iter().find(|a| a.repo == "HomesteadCompanion").unwrap();
        assert_eq!(comp.version, "0.12.0");
        assert!(comp.android.is_some());
    }
    #[test]
    fn http_304_reuses_cached_body() {
        // Regression: ureq returns 304 as Ok with an empty body;
        // parsing it gave "unexpected end of file" and gutted
        // the catalog. A 304 must serve the cached body.
        use std::io::{Read, Write};
        let dir = std::env::temp_dir()
            .join(format!("lr-test-{}", std::process::id()));
        std::env::set_var("LAUNCHING_REALITY_DIR", &dir);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("http://{addr}/releases");
        // Seed cache + etag as a previous 200 would have.
        write_atomic(&body_path(&url), "[{\"tag_name\":\"v1.0.0\"}]");
        let mut etags = HashMap::new();
        etags.insert(url.clone(), "\"abc\"".to_string());
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(
                    b"HTTP/1.1 304 Not Modified\r\nETag: \"abc\"\r\nContent-Length: 0\r\n\r\n");
            }
        });
        let (v, fresh) = get_json_cached(&url, &mut etags).unwrap();
        assert!(!fresh);
        assert_eq!(v[0]["tag_name"], "v1.0.0");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
