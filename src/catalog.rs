//! GitHub catalog: Shawn's app repos (topic `shawnrodis-app`),
//! latest release per app, platform classification, fingerprints.
//! Unauthenticated 304s DO count against GitHub's 60/hr API
//! limit, so a pass is atom-feed-first: the releases API is only
//! hit for repos whose feed changed, and the repo list at most
//! hourly. The cached catalog opens instantly, offline included.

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
    /// delta-manifest.json asset of this release, if any.
    #[serde(default)]
    pub delta_manifest: Option<Asset>,
    /// bsdiff delta assets of this release (never picked
    /// as installers themselves).
    #[serde(default)]
    pub delta_assets: Vec<Asset>,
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
    pub android: Option<Asset>, // APK for QR (universal preferred)
    /// Every .apk asset in the release (universal +
    /// per-ABI variants), name-sorted. The installed
    /// phone copy may be an arm64 variant while the
    /// primary is universal; Companion matches its
    /// digest against any of these, not just primary.
    #[serde(default)]
    pub android_variants: Vec<Asset>,
    /// delta-manifest.json asset of the latest release, if
    /// the release carries one (delta update path).
    #[serde(default)]
    pub delta_manifest: Option<Asset>,
    /// bsdiff delta assets of the latest release.
    #[serde(default)]
    pub delta_assets: Vec<Asset>,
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
    // Installed copy cannot be proven current (first
    // sighting, unknown version, newer than catalog):
    // state/tiles say unknown, never current.
    #[serde(skip)]
    pub update_unknown: bool,
    #[serde(skip)]
    pub busy: String, // "", "Downloading…", "Installing…", "Deferred (in use)"
    #[serde(skip)]
    pub note: String, // last update outcome, e.g. "Updated · relaunch confirmed"
    // Epoch secs the installed patch asset was published
    // (fingerprint asset updated_at); 0 = unknown, never guessed.
    #[serde(skip)]
    pub patch_epoch: u64,
    // Epoch secs Launching Reality last verified an install of
    // this app landed here; 0 = never / unknown.
    #[serde(skip)]
    pub last_updated_epoch: u64,
    // True when last_updated_epoch is the exe/bundle mtime
    // fallback (never updated through the launcher), labeled
    // "Installed" instead of "Updated" on the tile.
    #[serde(skip)]
    pub last_updated_from_mtime: bool,
    // How detection found this install (uninstall-registry,
    // registry-install-dir, known-folder, shortcut,
    // app-bundle, self, none) + the registry traces, for
    // landed-proof instrumentation.
    #[serde(skip)]
    pub detect_source: String,
    #[serde(skip)]
    pub registry_display_version: String,
    #[serde(skip)]
    pub registry_install_location: String,
    // Uninstall registry subkey that matched (often the
    // repo name itself, e.g. "LaunchingReality"), "" when
    // detection found the app some other way.
    #[serde(skip)]
    pub registry_uninstall_subkey: String,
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
    /// Platform verdict for this computer (pure over the
    /// catalog assets): installs here, or the honest
    /// reason it cannot. Picket/Utility Closet are
    /// Windows-only; Toolbox/PhotoCraft/Companion are
    /// phone/web; everything else ships both. Derived
    /// from assets, never hardcoded per app, so a new
    /// platform build flips the verdict by itself.
    pub fn platform_verdict(&self) -> (bool, String) {
        self.platform_verdict_for(
            cfg!(target_os = "macos"))
    }
    pub fn platform_verdict_for(&self, macos: bool)
        -> (bool, String) {
        let here = if macos { self.macos.is_some() }
            else { self.windows.is_some() };
        if here { return (true, String::new()); }
        let os = if macos { "macOS" } else { "Windows" };
        let reason = if self.windows.is_some()
            && self.macos.is_none() {
            format!("Windows only — no {os} build")
        } else if self.macos.is_some()
            && self.windows.is_none() {
            format!("macOS only — no {os} build")
        } else if self.android.is_some()
            || !self.web_url.is_empty() {
            format!("Phone/web only — no {os} build")
        } else {
            format!("No {os} build in the latest release")
        };
        (false, reason)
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

/// "Dec 28, 3:21 PM" in local time (year added when it is
/// not the current local year). Pure core takes an explicit
/// offset so tests pin DST-side conversions exactly.
pub fn fmt_local_epoch(epoch: u64) -> String {
    use chrono::{Local, TimeZone};
    let Some(dt) = Local.timestamp_opt(epoch as i64, 0).single()
        else { return String::new() };
    let now_year = Local::now().format("%Y").to_string();
    if dt.format("%Y").to_string() == now_year {
        dt.format("%b %-d, %-I:%M %p").to_string()
    } else {
        dt.format("%b %-d %Y, %-I:%M %p").to_string()
    }
}
pub fn fmt_epoch_with_offset(epoch: u64, offset_secs: i32,
                             now_epoch: u64) -> String {
    use chrono::{FixedOffset, TimeZone};
    let Some(off) = FixedOffset::east_opt(offset_secs) else {
        return String::new() };
    let Some(dt) = off.timestamp_opt(epoch as i64, 0).single()
        else { return String::new() };
    let now_year = off.timestamp_opt(now_epoch as i64, 0).single()
        .map(|d| d.format("%Y").to_string()).unwrap_or_default();
    if dt.format("%Y").to_string() == now_year {
        dt.format("%b %-d, %-I:%M %p").to_string()
    } else {
        dt.format("%b %-d %Y, %-I:%M %p").to_string()
    }
}
/// Tile line for when this copy was last updated here.
/// Empty when unknown — the tile keeps its byline instead of
/// inventing a time.
pub fn updated_label(epoch: u64, from_mtime: bool) -> String {
    if epoch == 0 { return String::new(); }
    let when = fmt_local_epoch(epoch);
    if when.is_empty() { return String::new(); }
    format!("{} {when}", if from_mtime { "Installed" } else { "Updated" })
}
/// "patch Dec 28, 3:21 PM" for the installed asset's publish
/// time; empty when the installed fingerprint is unknown.
pub fn patch_label(epoch: u64) -> String {
    if epoch == 0 { return String::new(); }
    let when = fmt_local_epoch(epoch);
    if when.is_empty() { String::new() }
    else { format!("patch {when}") }
}

pub fn version_tuple(v: &str) -> (u64, u64, u64) {
    let mut p = v.trim().trim_start_matches('v').split('.')
        .map(|s| s.chars().take_while(|c| c.is_ascii_digit())
            .collect::<String>().parse().unwrap_or(0));
    (p.next().unwrap_or(0), p.next().unwrap_or(0), p.next().unwrap_or(0))
}

/// Epoch secs for a GitHub RFC3339 timestamp; None when
/// unparsable (never guessed).
pub fn rfc3339_epoch(s: &str) -> Option<u64> {
    let (date, time) = s.split_once('T')?;
    let mut d = date.split('-');
    let (y, m, day): (i64, u32, u32) = (
        d.next()?.parse().ok()?, d.next()?.parse().ok()?,
        d.next()?.parse().ok()?);
    let mut t = time.trim_end_matches('Z').split(':');
    let (hh, mm, ss): (i64, i64, i64) = (
        t.next()?.parse().ok()?, t.next()?.parse().ok()?,
        t.next().unwrap_or("0").parse().unwrap_or(0));
    let y_adj = if m <= 2 { y - 1 } else { y };
    let era = if y_adj >= 0 { y_adj } else { y_adj - 399 } / 400;
    let yoe = y_adj - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 } as i64;
    let doy = (153 * mp + 2) / 5 + day as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    let epoch = days * 86400 + hh * 3600 + mm * 60 + ss;
    (epoch > 0).then_some(epoch as u64)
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
    // Windows: prefer a Setup exe, but an asset rename that
    // drops "setup" must not make the app vanish from the
    // catalog (it read as phone/web and current). Any
    // non-uninstaller exe is a candidate; setup/x64 win.
    let mut best_win: Option<(i32, Asset)> = None;
    for a in assets {
        let n = a.name.to_ascii_lowercase();
        if n == crate::delta::MANIFEST_NAME {
            app.delta_manifest = Some(a.clone());
        } else if n.ends_with(".bsdiff") || n.ends_with(".delta")
            || n.contains(".delta.") {
            // Delta payloads are never installers, whatever
            // else their name contains.
            if !app.delta_assets.iter().any(|v| v.name == a.name) {
                app.delta_assets.push(a.clone());
            }
        } else if n.ends_with(".exe") && !n.contains("uninstall") {
            let mut score = 0;
            if n.contains("setup") { score += 4; }
            if n.contains("x64") || n.contains("amd64") { score += 2; }
            if n.contains("arm") { score -= 2; }
            if best_win.as_ref().map(|(s, _)| score > *s)
                .unwrap_or(true) {
                best_win = Some((score, a.clone()));
            }
        } else if n.ends_with(".dmg") {
            let better = match &app.macos {
                None => true,
                Some(cur) => cur.name.to_ascii_lowercase()
                        .contains("arm")
                    && !n.contains("arm"),
            };
            if better { app.macos = Some(a.clone()); }
        } else if n.ends_with(".apk") {
            // Keep every variant; prefer the universal
            // APK over per-ABI splits as the primary.
            if !app.android_variants.iter()
                .any(|v| v.name == a.name) {
                app.android_variants.push(a.clone());
            }
            let better = match &app.android {
                None => true,
                Some(cur) => cur.name.contains("arm64") && !n.contains("arm64"),
            };
            if better { app.android = Some(a.clone()); }
        }
    }
    if let Some((_, a)) = best_win {
        app.windows = Some(a);
    }
    app.android_variants.sort_by(|a, b| a.name.cmp(&b.name));
}

fn release_track(tag: &str, companion: bool) -> bool {
    if companion { tag.starts_with("companion-v") }
    else { tag.starts_with('v')
        && tag[1..].chars().next()
            .map(|c| c.is_ascii_digit()).unwrap_or(false) }
}
fn release_version(tag: &str) -> String {
    tag.trim_start_matches("companion-")
        .trim_start_matches('v').to_string()
}
/// Pick the release that counts for an app: highest stable
/// (non-draft, non-prerelease) version on the track. The
/// old first-in-list pick installed prereleases published
/// ahead of stable, and a hotfix on an old branch published
/// after a newer release masked/downgraded it.
fn pick_release<'a>(releases: &'a [serde_json::Value], companion: bool)
    -> Option<&'a serde_json::Value> {
    releases.iter()
        .filter(|r| {
            !r["draft"].as_bool().unwrap_or(false)
                && (companion
                    || !r["prerelease"].as_bool().unwrap_or(false))
                && release_track(
                    r["tag_name"].as_str().unwrap_or(""), companion)
        })
        .max_by(|a, b| {
            let va = version_tuple(&release_version(
                a["tag_name"].as_str().unwrap_or("")));
            let vb = version_tuple(&release_version(
                b["tag_name"].as_str().unwrap_or("")));
            va.cmp(&vb).then_with(|| {
                a["published_at"].as_str().unwrap_or("")
                    .cmp(b["published_at"].as_str().unwrap_or(""))
            })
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
    let mut track: Vec<&serde_json::Value> = releases.iter()
        .filter(|r| {
            !r["draft"].as_bool().unwrap_or(false)
                && (companion
                    || !r["prerelease"].as_bool().unwrap_or(false))
                && release_track(
                    r["tag_name"].as_str().unwrap_or(""), companion)
        }).collect();
    track.sort_by(|a, b| version_tuple(&release_version(
            b["tag_name"].as_str().unwrap_or("")))
        .cmp(&version_tuple(&release_version(
            a["tag_name"].as_str().unwrap_or("")))));
    for rel in track {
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
            delta_manifest: holder.delta_manifest,
            delta_assets: holder.delta_assets,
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

/// Catalog freshness, persisted across restarts and shared
/// through state.json: when a check last fully succeeded,
/// when one was last attempted, why the catalog is stale
/// (and since when), and when rate-limit backoff ends. A
/// stale catalog must never read as current.
#[derive(Clone, Debug, Default)]
pub struct CatalogMeta {
    pub last_success_at: Option<u64>,
    pub last_attempt_at: Option<u64>,
    pub rate_limit_until: Option<u64>,
    pub stale_reason: Option<String>,
    pub stale_since: Option<u64>,
    pub repo_list_at: Option<u64>,
    /// Last time the GitHub *API* (not the atom feed)
    /// verified catalog data with a 200/304. Feed-unchanged
    /// moves last_success_at; only API verification moves
    /// this, so consumers can tell the two apart.
    pub api_verified_at: Option<u64>,
    /// Last seen x-ratelimit-remaining, when known.
    pub rate_remaining: Option<i64>,
}
impl CatalogMeta {
    pub fn stale(&self) -> bool { self.stale_reason.is_some() }
}
fn meta_stamp(name: &str) -> Option<u64> {
    let v = read_stamp(name);
    (v > 0).then_some(v as u64)
}
/// Newest cached catalog body mtime. Body files are only
/// written on a verified 200 (repo list, releases, atom
/// feed), so their mtime is when that data was last proven
/// current. Used to seed last_success_at when the stamp is
/// missing (installs that predate it, or passes that only
/// ever partially verified): the field state read "last
/// successful catalog check never" while installs were
/// using fingerprints fetched minutes earlier.
fn seeded_last_success() -> Option<u64> {
    let mut newest: Option<u64> = None;
    if let Ok(entries) = std::fs::read_dir(cache_dir()) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            // etags.json is rewritten every pass, verified
            // or not; stamp .txt files are not bodies.
            if !name.ends_with(".json") || name == "etags.json" {
                continue;
            }
            if let Ok(m) = e.metadata() {
                if let Ok(t) = m.modified() {
                    if let Ok(d) = t.duration_since(
                        std::time::UNIX_EPOCH) {
                        let secs = d.as_secs();
                        if secs > 0 {
                            newest = Some(newest
                                .map(|n: u64| n.max(secs))
                                .unwrap_or(secs));
                        }
                    }
                }
            }
        }
    }
    newest
}

pub fn load_catalog_meta() -> CatalogMeta {
    let backoff_until = read_stamp("backoff-until.txt");
    CatalogMeta {
        last_success_at: meta_stamp("last-success.txt")
            .or_else(seeded_last_success),
        last_attempt_at: meta_stamp("last-attempt.txt"),
        rate_limit_until: (backoff_until > now_secs())
            .then_some(backoff_until as u64),
        stale_reason: std::fs::read_to_string(
            stamp_path("stale-reason.txt")).ok()
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty()),
        stale_since: meta_stamp("stale-since.txt"),
        repo_list_at: meta_stamp("last-repos.txt"),
        api_verified_at: meta_stamp("api-verified.txt"),
        rate_remaining: rate_remaining(),
    }
}
fn save_catalog_meta(meta: &CatalogMeta) {
    let stamp = |name: &str, v: Option<u64>| {
        write_stamp(name, v.map(|x| x as i64).unwrap_or(0));
    };
    stamp("last-success.txt", meta.last_success_at);
    stamp("last-attempt.txt", meta.last_attempt_at);
    stamp("stale-since.txt", meta.stale_since);
    stamp("api-verified.txt", meta.api_verified_at);
    write_atomic(&stamp_path("stale-reason.txt"),
                 meta.stale_reason.as_deref().unwrap_or(""));
}

// Rate-limit backoff: unauthenticated 304s still count against
// GitHub's 60/hr, so when remaining runs low (or 403/429 hits)
// stop calling the API until reset and serve cache instead.
// Backoff and the last-pass stamp persist on disk: a self-update
// restart must not lose them and immediately re-burn the quota
// (that restart double-pass is what drove the rate to 0/60).
static BACKOFF_UNTIL: std::sync::atomic::AtomicI64 =
    std::sync::atomic::AtomicI64::new(0);
static RATE_REMAINING: std::sync::atomic::AtomicI64 =
    std::sync::atomic::AtomicI64::new(-1);
static PASS_RUNNING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64).unwrap_or(0)
}
fn stamp_path(name: &str) -> PathBuf { cache_dir().join(name) }
fn read_stamp(name: &str) -> i64 {
    std::fs::read_to_string(stamp_path(name)).ok()
        .and_then(|s| s.trim().parse().ok()).unwrap_or(0)
}
fn write_stamp(name: &str, v: i64) {
    write_atomic(&stamp_path(name), &v.to_string());
}
pub fn backoff_secs() -> i64 {
    let until = BACKOFF_UNTIL.load(std::sync::atomic::Ordering::Relaxed)
        .max(read_stamp("backoff-until.txt"));
    (until - now_secs()).max(0)
}
fn backoff_active() -> bool { backoff_secs() > 0 }
pub fn rate_remaining() -> Option<i64> {
    let r = RATE_REMAINING.load(std::sync::atomic::Ordering::Relaxed);
    if r >= 0 { Some(r) } else { None }
}
/// How long the engine should wait before the next pass.
/// The periodic pass is local detection + atom-feed checks
/// (zero API calls), so it stays ~5 minutes whatever the
/// quota: known-owed installs, busy state, and state.json
/// publishing must not stall behind a low rate limit. Only
/// the API-spending parts stretch (github_api_interval_secs
/// / hourly_api_interval_secs below), and a hard backoff
/// makes the pass serve cache with no GitHub calls at all.
///
/// Window visibility is NOT an input: tray-hidden updates run
/// at the same ~5-minute cadence as foreground ones, installs
/// and self-update included. Only Server mode slows checks to
/// 30 minutes.
pub fn suggested_interval_secs(server_mode: bool,
                               _window_hidden: bool) -> u64 {
    interval_secs(server_mode)
}
fn interval_secs(server_mode: bool) -> u64 {
    if server_mode { 30 * 60 } else { 5 * 60 }
}

/// Minimum spacing for API-spending release passes, by the
/// last seen quota (pure). The unauthenticated budget is
/// 60/hr per IP shared by every machine and app on it, so
/// as remaining falls the API cadence doubles, then
/// quadruples; a hard backoff waits for the reset. Feed
/// checks and local detection are not gated by this, and an
/// explicit check bypasses it (backoff still honored).
pub fn github_api_interval_secs(rate: Option<i64>,
                                backoff: i64) -> u64 {
    if backoff > 0 { return backoff as u64 + 30; }
    match rate {
        Some(r) if r < 15 => 20 * 60,
        Some(r) if r <= 30 => 10 * 60,
        _ => 5 * 60,
    }
}
/// Repo-list / full-releases-refresh cadence (pure): hourly
/// while quota is healthy, stretched with the same bands.
/// The full refresh is ~11 conditional calls a pass; three
/// machines doing it hourly is most of the shared budget.
pub fn hourly_api_interval_secs(rate: Option<i64>) -> i64 {
    match rate {
        Some(r) if r < 15 => 4 * 3600,
        Some(r) if r <= 30 => 2 * 3600,
        _ => 3600,
    }
}
/// Deterministic per-machine phase offset in [0, window)
/// (pure): FNV-1a over the machine identity, so the three
/// machines sharing one IP spread their periodic and hourly
/// API passes across the window instead of aligning.
pub fn machine_offset_secs(identity: &str, window: u64) -> u64 {
    if window == 0 { return 0; }
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in identity.bytes() {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash % window
}
/// Stable identity for staggering: hostname when the OS
/// exposes it, else user + home path (differs per machine
/// in practice). No child processes (Defender hardening).
pub fn machine_identity() -> String {
    for key in ["COMPUTERNAME", "HOSTNAME"] {
        if let Ok(v) = std::env::var(key) {
            if !v.trim().is_empty() { return v; }
        }
    }
    if let Ok(v) = std::fs::read_to_string("/etc/hostname") {
        if !v.trim().is_empty() { return v.trim().to_string(); }
    }
    let user = std::env::var("USERNAME")
        .or_else(|_| std::env::var("USER")).unwrap_or_default();
    let home = std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME")).unwrap_or_default();
    format!("{user}@{home}")
}
pub fn stagger_offset_secs(window: u64) -> u64 {
    machine_offset_secs(&machine_identity(), window)
}
/// Backoff decision (pure): low quota backs off to reset;
/// a 403/429 with no reset header still backs off five
/// minutes instead of hammering a secondary rate limit.
fn backoff_until_for(status: u16, remaining: i64, reset: i64,
                     now: i64) -> i64 {
    if remaining <= 10 && reset > now {
        reset
    } else if status == 403 || status == 429 {
        if reset > now { reset } else { now + 300 }
    } else {
        0
    }
}
/// Quota band (pure): the cadence decisions key off these
/// thresholds, so band crossings are the log-worthy event —
/// not every remaining-count tick.
pub fn rate_band(remaining: i64) -> &'static str {
    if remaining < 15 { "low" }
    else if remaining <= 30 { "stretched" }
    else { "healthy" }
}
fn note_rate(resp: &ureq::Response) {
    let remaining: i64 = resp.header("x-ratelimit-remaining")
        .and_then(|v| v.parse().ok()).unwrap_or(99);
    let reset: i64 = resp.header("x-ratelimit-reset")
        .and_then(|v| v.parse().ok()).unwrap_or(0);
    RATE_REMAINING.store(remaining, std::sync::atomic::Ordering::Relaxed);
    // Band transitions only (deduped): explains cadence
    // changes in the log without a line per API call. The
    // exact remaining count rides the adjacent github: line.
    crate::diag::log_transition("rate-band", format!(
        "catalog: rate band {} (API spacing {}s, hourly work every {}h)",
        rate_band(remaining),
        github_api_interval_secs(Some(remaining), 0),
        hourly_api_interval_secs(Some(remaining)) / 3600));
    let status = resp.status();
    let until = backoff_until_for(status, remaining, reset,
                                  now_secs());
    if until > now_secs() {
        BACKOFF_UNTIL.store(until, std::sync::atomic::Ordering::Relaxed);
        write_stamp("backoff-until.txt", until);
        crate::diag::log_throttled("catalog-rate-limit", format!(
            "catalog: rate limit low ({remaining} left, HTTP {status}), backing off {}s, serving cache",
            until - now_secs()), 300);
    }
}

fn write_atomic(path: &PathBuf, contents: &str) -> bool {
    crate::remote::write_text_atomic(path, contents).is_ok()
}
fn read_cached_json(url: &str) -> Option<serde_json::Value> {
    std::fs::read_to_string(body_path(url)).ok()
        .and_then(|s| serde_json::from_str(&s).ok())
}

/// One conditional GET outcome. `verified` is the honesty
/// bit: a 200 or a 304 proves the value current; serving
/// cache after an error does not, and the pass must say
/// stale instead of claiming everything is current (the
/// old bool conflated 304-unchanged with error-fallback,
/// so rate-limit/offline passes read as fresh checks).
pub struct JsonFetch {
    pub value: serde_json::Value,
    pub fresh_body: bool,
    pub verified: bool,
    pub stale_reason: Option<String>,
}
impl JsonFetch {
    fn verified(value: serde_json::Value, fresh_body: bool)
        -> Self {
        Self { value, fresh_body, verified: true,
               stale_reason: None }
    }
    fn fallback(value: serde_json::Value, reason: String)
        -> Self {
        Self { value, fresh_body: false, verified: false,
               stale_reason: Some(reason) }
    }
}

/// GET JSON with If-None-Match. ureq returns 304 as Ok (only
/// 4xx/5xx are Err), so status is matched explicitly: a 304
/// has an empty body and must reuse the cached body, never
/// be parsed. On any failure with a cache present, the
/// cache wins — a good catalog is never overwritten with an
/// empty one — but it is marked unverified/stale. The ETag
/// is stored only once the body is safely on disk: an ETag
/// paired with an older body would 304-serve stale data as
/// verified current forever.
pub fn get_json_cached(url: &str, etags: &mut HashMap<String, String>)
    -> Result<JsonFetch, String> {
    if backoff_active() {
        if let Some(v) = read_cached_json(url) {
            return Ok(JsonFetch::fallback(v, "rate-limit".into()));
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
                crate::diag::note_server_date(resp.header("date"));
                diag_rate(&resp, url);
                note_rate(&resp);
                match resp.status() {
                    304 => {
                        crate::diag::log_throttled(
                            &format!("catalog-304-{url}"), format!(
                            "catalog: 304 unchanged {url}"), 3600);
                        if let Some(v) = read_cached_json(url) {
                            return Ok(JsonFetch::verified(v, false));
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
                                let persisted = serde_json::to_string(&v)
                                    .map(|text| write_atomic(
                                        &body_path(url), &text))
                                    .unwrap_or(false);
                                if persisted {
                                    if let Some(tag) = tag {
                                        etags.insert(url.to_string(), tag);
                                    }
                                } else {
                                    // Body not on disk: keeping
                                    // the new ETag would pair it
                                    // with the old body.
                                    etags.remove(url);
                                    crate::diag::log(format!(
                                        "catalog: could not persist body for {url}, ETag dropped"));
                                }
                                return Ok(JsonFetch::verified(v, true));
                            }
                            Err(e) => {
                                if let Some(v) = read_cached_json(url) {
                                    crate::diag::log(format!(
                                        "catalog: bad JSON for {url} ({e}), keeping cache"));
                                    return Ok(JsonFetch::fallback(
                                        v, "bad-response".into()));
                                }
                                return Err(e.to_string());
                            }
                        }
                    }
                    other => {
                        if let Some(v) = read_cached_json(url) {
                            crate::diag::log(format!(
                                "catalog: HTTP {other} for {url}, keeping cache"));
                            return Ok(JsonFetch::fallback(
                                v, format!("http-{other}")));
                        }
                        return Err(format!("HTTP {other} for {url}"));
                    }
                }
            }
            Err(ureq::Error::Status(code, resp)) => {
                crate::diag::note_server_date(resp.header("date"));
                diag_rate(&resp, url);
                note_rate(&resp);
                if code == 304 {
                    if let Some(v) = read_cached_json(url) {
                        return Ok(JsonFetch::verified(v, false));
                    }
                    if attempt == 1 { etags.remove(url); continue; }
                }
                if let Some(v) = read_cached_json(url) {
                    crate::diag::log(format!(
                        "catalog: HTTP {code} for {url}, keeping cache"));
                    let reason = if code == 403 || code == 429 {
                        "rate-limit".to_string()
                    } else { format!("http-{code}") };
                    return Ok(JsonFetch::fallback(v, reason));
                }
                return Err(format!("HTTP {code} for {url}"));
            }
            Err(e) => {
                if let Some(v) = read_cached_json(url) {
                    crate::diag::log(format!(
                        "catalog: offline fallback for {url} ({e})"));
                    return Ok(JsonFetch::fallback(
                        v, "offline".into()));
                }
                return Err(e.to_string());
            }
        }
    }
}

/// Atom-feed verdict. Unknown (feed unreachable) is not
/// "unchanged": treating it as unchanged let an offline or
/// rate-limited pass claim the catalog was verified current
/// while a patch sat unseen.
#[derive(Debug, PartialEq)]
enum FeedStatus { Changed, Unchanged, Unknown }

/// Has this repo's releases feed changed since last check?
/// The atom feed lives outside the API rate limit, so a
/// 5-minute pass normally costs zero API calls; the
/// releases API is only hit for repos that actually changed
/// (new release or same-version patch), on manual check, or
/// when no cached releases exist yet.
fn releases_changed(repo: &str, etags: &mut HashMap<String, String>)
    -> FeedStatus {
    let url = format!("https://github.com/{OWNER}/{repo}/releases.atom");
    let mut req = ureq::get(&url).set("User-Agent", "LaunchingReality");
    if let Some(tag) = etags.get(&url) {
        req = req.set("If-None-Match", tag);
    }
    match req.call() {
        Ok(resp) if resp.status() == 304 => FeedStatus::Unchanged,
        Ok(resp) if resp.status() == 200 => {
            let tag = resp.header("etag").map(|t| t.to_string());
            match resp.into_string() {
                Ok(body) => {
                    let old = std::fs::read_to_string(body_path(&url))
                        .unwrap_or_default();
                    let changed = old != body;
                    // ETag only once the body it describes is
                    // on disk (same stale-pairing trap as JSON).
                    if write_atomic(&body_path(&url), &body) {
                        if let Some(tag) = tag {
                            etags.insert(url.clone(), tag);
                        }
                    } else {
                        etags.remove(&url);
                    }
                    if changed { FeedStatus::Changed }
                    else { FeedStatus::Unchanged }
                }
                Err(_) => FeedStatus::Unknown,
            }
        }
        // Feed unreachable: unknown, not unchanged. The
        // caller decides whether to spend an API call or
        // serve cache labeled stale.
        _ => FeedStatus::Unknown,
    }
}

fn diag_rate(resp: &ureq::Response, url: &str) {
    let remaining = resp.header("x-ratelimit-remaining").unwrap_or("?");
    let limit = resp.header("x-ratelimit-limit").unwrap_or("?");
    crate::diag::log(format!(
        "github: {} {url} rate {remaining}/{limit}",
        resp.status()));
}

/// Result of one catalog pass, with freshness. `stale`
/// means the grid is cache, not a verified check — tiles,
/// footer, log, and state.json must say so (with the last
/// successful check and its age) instead of claiming
/// everything is current.
pub struct CatalogFetch {
    pub apps: Vec<AppInfo>,
    pub stale: bool,
    pub network: bool, // a network pass actually ran
    pub note: String,  // why stale / how old, "" when fresh
    pub meta: CatalogMeta,
}

/// Catalog outcome (pure). last_success_at is when catalog
/// data was last verified against GitHub — a pass that
/// verified some repos/releases (200/304/feed-unchanged)
/// moves it even when another repo failed and the catalog
/// stays labeled stale. The old rule moved it only on a
/// fully clean pass, so one rate-limited repo pinned it at
/// "never" while fresh fingerprints were being installed.
/// A pass that verified nothing over the network (cache
/// only) never moves it and is labeled stale
/// ("unverified-cache") even when nothing errored, so
/// consumers deferring to this catalog know not to trust
/// it as fresh. Only a verified clean pass clears stale.
fn apply_catalog_outcome(meta: &mut CatalogMeta,
                         stale_reason: Option<String>,
                         verified_any: bool, now: i64) {
    meta.last_attempt_at = Some(now as u64);
    if verified_any {
        meta.last_success_at = Some(now as u64);
    }
    let stale_reason = match (stale_reason, verified_any) {
        (None, false) => Some("unverified-cache".to_string()),
        (reason, _) => reason,
    };
    match stale_reason {
        None => {
            meta.stale_reason = None;
            meta.stale_since = None;
        }
        Some(reason) => {
            if meta.stale_since.is_none() {
                meta.stale_since = Some(now as u64);
            }
            meta.stale_reason = Some(reason);
        }
    }
}

/// Freshness transition line (pure), or None when the
/// stale/fresh state and reason are unchanged. Recovery
/// carries how long the catalog was stale — the freshness
/// line below repeats every pass, this fires once.
pub fn catalog_transition_line(prev_reason: Option<&str>,
                               prev_since: Option<u64>,
                               new_reason: Option<&str>,
                               now: u64) -> Option<String> {
    match (prev_reason, new_reason) {
        (Some(prev), None) => Some(format!(
            "catalog: recovered fresh after {}s stale (was {prev})",
            prev_since.map(|t| now.saturating_sub(t))
                .unwrap_or(0))),
        (None, Some(new)) => Some(format!(
            "catalog: went stale ({new})")),
        (Some(prev), Some(new)) if prev != new => Some(format!(
            "catalog: stale reason {prev} -> {new} (stale {}s so far)",
            prev_since.map(|t| now.saturating_sub(t))
                .unwrap_or(0))),
        _ => None,
    }
}
fn finish_meta(meta: &mut CatalogMeta, stale_reason: Option<String>,
               verified_any: bool, now: i64) {
    let prev_reason = meta.stale_reason.clone();
    let prev_since = meta.stale_since;
    meta.rate_limit_until = {
        let until = read_stamp("backoff-until.txt");
        (until > now).then_some(until as u64)
    };
    meta.rate_remaining = rate_remaining();
    apply_catalog_outcome(meta, stale_reason, verified_any, now);
    if let Some(line) = catalog_transition_line(
        prev_reason.as_deref(), prev_since,
        meta.stale_reason.as_deref(), now as u64) {
        crate::diag::log(line);
    }
    save_catalog_meta(meta);
    crate::diag::log(format!(
        "catalog freshness: {} last_success_at={:?}          last_attempt_at={:?} stale_reason={:?}          stale_since={:?} rate_limit_until={:?}          api_verified_at={:?} rate_remaining={:?}",
        crate::remote::catalog_age_label(
            meta.last_success_at, now as u64,
            meta.stale_reason.as_deref()),
        meta.last_success_at, meta.last_attempt_at,
        meta.stale_reason, meta.stale_since,
        meta.rate_limit_until, meta.api_verified_at,
        meta.rate_remaining));
}

/// Per-repo epoch of the last API-verified releases fetch
/// (200/304). The hourly full refresh skips repos verified
/// within the hour — a manual check or a just-landed patch
/// already proved them; re-asking spends shared quota.
fn api_verified_path() -> PathBuf {
    cache_dir().join("api-verified.json")
}
pub fn load_api_verified() -> HashMap<String, i64> {
    std::fs::read_to_string(api_verified_path()).ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}
fn save_api_verified(m: &HashMap<String, i64>) {
    if let Ok(s) = serde_json::to_string(m) {
        write_atomic(&api_verified_path(), &s);
    }
}
/// Full-refresh skip decision (pure): API-verified within
/// the last hour needs no fresh conditional call.
fn api_fresh(verified_at: Option<i64>, now: i64) -> bool {
    verified_at.map(|t| now - t < 3600).unwrap_or(false)
}

/// Per-repo epoch of the last completed atom-feed check
/// (Changed or Unchanged verdict; an unreachable feed
/// records nothing). Published per app as
/// catalog_feed_at so a consumer can tell "feed checked
/// 2m ago, API verified 50m ago" apart — an asset-only
/// same-version swap can slip past the feed, so the two
/// stamps must never be conflated.
fn feed_checked_path() -> PathBuf {
    cache_dir().join("feed-checked.json")
}
pub fn load_feed_checked() -> HashMap<String, i64> {
    std::fs::read_to_string(feed_checked_path()).ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}
fn save_feed_checked(m: &HashMap<String, i64>) {
    if let Ok(s) = serde_json::to_string(m) {
        write_atomic(&feed_checked_path(), &s);
    }
}

/// GitHub repo that carries an app id's releases (pure).
/// Companion is a track (companion-v*) of the Homestead
/// repo, not a repo of its own; the phone slugs map to
/// their repos so a targeted check works whichever id a
/// client queued. Anything else is its own repo name.
pub fn repo_for_app_id(app_id: &str) -> String {
    match app_id.trim().to_ascii_lowercase().as_str() {
        "companion" | "homesteadcompanion"
        | "homestead-companion" => "Homestead".into(),
        "toolbox" => "Toolbox".into(),
        "photocraft" | "photocraftexpress"
        | "photocraft-express" => "PhotoCraftExpress".into(),
        _ => app_id.trim().to_string(),
    }
}

/// Catalog app id (AppInfo.repo) for a targeted-check
/// app reference (pure): phone slugs and the Companion
/// track name land on the catalog entry; anything else
/// passes through for repo/name resolution.
pub fn canonical_app_repo(app_id: &str) -> String {
    match app_id.trim().to_ascii_lowercase().as_str() {
        "companion" | "homestead-companion"
            => "HomesteadCompanion".into(),
        "toolbox" => "Toolbox".into(),
        "photocraft" | "photocraft-express"
            => "PhotoCraftExpress".into(),
        _ => app_id.trim().to_string(),
    }
}

/// Per-app verified/feed epoch from a per-repo map (pure):
/// the app's own repo stamp, with Companion reading the
/// Homestead repo stamp. None = never verified (unknown,
/// never dressed as fresh).
pub fn repo_stamp_for_app(app_repo: &str,
                          stamps: &HashMap<String, i64>)
    -> Option<u64> {
    stamps.get(&repo_for_app_id(app_repo))
        .copied().filter(|t| *t > 0).map(|t| t as u64)
}

/// Chosen Android asset fingerprint for state.json
/// (name|size|updated_at|digest), None when the app has
/// no Android asset in the catalog.
pub fn android_fingerprint(app: &AppInfo) -> Option<String> {
    app.android.as_ref().map(|a| a.fingerprint())
}
/// Fingerprints of every Android variant asset
/// (name|size|updated_at|digest each), for state.json.
pub fn android_variant_fingerprints(app: &AppInfo)
    -> Vec<String> {
    app.android_variants.iter()
        .map(|a| a.fingerprint()).collect()
}
/// Publish epoch of the chosen Android asset.
pub fn android_patch_at(app: &AppInfo) -> Option<u64> {
    app.android.as_ref()
        .and_then(|a| rfc3339_epoch(&a.updated_at))
}

/// Targeted re-verify decision (pure): a check-updates
/// naming one app forces that repo's releases API call
/// even when its feed is unchanged and the hourly safety
/// refresh is not due. Every other repo in a targeted
/// pass serves cache — no feed, no API. Rate-limit
/// backoff still wins over the force (checked by the
/// caller before any call is spent).
pub fn targeted_api_needed(targeted_pass: bool,
                           is_target: bool,
                           feed_unchanged: bool,
                           feed_unknown: bool,
                           explicit: bool) -> bool {
    if targeted_pass && !is_target { return false; }
    if is_target { return true; }
    if feed_unchanged { return false; }
    if feed_unknown { return explicit; }
    true
}

fn cached_fetch(note: String, reason: &str) -> CatalogFetch {
    let now = now_secs();
    let mut meta = load_catalog_meta();
    // Serving cache is an attempt that did not verify: the
    // last-success stamp does not move, stale is labeled.
    finish_meta(&mut meta, Some(reason.to_string()), false, now);
    CatalogFetch { apps: cached_catalog(), stale: true,
                   network: false, note, meta }
}

/// One single pass, atom-feed-first:
/// - rate-limit backoff serves cache labeled stale, zero
///   calls, last-success unchanged;
/// - a scheduled pass within 3 minutes of the last one
///   serves cache (restart double-pass guard), but an
///   explicit check (force) always runs a real pass —
///   dedupe must never swallow Shawn pressing refresh;
/// - repo list (1 API call) at most hourly scheduled, every
///   explicit check;
/// - releases API only for repos whose atom feed changed,
///   with no cached releases, when the feed is unreachable
///   on an explicit/full pass, or on the hourly safety
///   refresh (asset-only patch the feed missed) while quota
///   allows. A manual check still does not refetch every
///   repo's releases: that was 12 API calls a click.
pub fn fetch_catalog(force: bool) -> Result<CatalogFetch, String> {
    fetch_catalog_inner_guarded(force, None)
}

/// Targeted re-verify for one app (check-updates with an
/// app): forces that repo's releases API fetch only,
/// bypassing the feed-unchanged and hourly-skip gates;
/// rate-limit backoff is still honored. Other repos
/// serve cached releases untouched.
pub fn fetch_catalog_targeted(app_id: &str)
    -> Result<CatalogFetch, String> {
    fetch_catalog_inner_guarded(true,
        Some(repo_for_app_id(app_id)))
}

fn fetch_catalog_inner_guarded(force: bool,
                               target: Option<String>)
    -> Result<CatalogFetch, String> {
    use std::sync::atomic::Ordering;
    if PASS_RUNNING.swap(true, Ordering::SeqCst) {
        // Serve cache with freshness untouched: marking this
        // stale would clobber a real stale reason (or invent
        // one over a fresh catalog) for a pass that is in
        // fact running and will publish its own outcome.
        crate::diag::log(
            "catalog: pass already running, serving cache");
        let mut meta = load_catalog_meta();
        meta.last_attempt_at = Some(now_secs() as u64);
        let stale = meta.stale();
        return Ok(CatalogFetch {
            apps: cached_catalog(), stale, network: false,
            note: "check already running".into(), meta });
    }
    let result = fetch_catalog_inner(force, target.as_deref());
    PASS_RUNNING.store(false, Ordering::SeqCst);
    result
}

fn fetch_catalog_inner(force: bool, target: Option<&str>)
    -> Result<CatalogFetch, String> {
    let now = now_secs();
    let backoff = backoff_secs();
    if backoff > 0 {
        if let Some(repo) = target {
            crate::diag::log(format!(
                "catalog targeted: repo={repo} reason=check-updates deferred rate-limit backoff {backoff}s, serving cache; api_verified unchanged"));
        }
        crate::diag::log_throttled("catalog-backoff", format!(
            "catalog: GitHub rate-limit backoff {backoff}s, serving cache labeled stale"), 300);
        return Ok(cached_fetch(format!(
            "GitHub rate limit — showing cached catalog, retry in {}m",
            (backoff + 59) / 60), "rate-limit"));
    }
    let last_pass = read_stamp("last-pass.txt");
    if !force && last_pass > 0 && now - last_pass < 180 {
        // Scheduled double-pass guard only. Freshness is
        // whatever the last real pass proved: a recent pass
        // that failed stays stale, it does not turn current
        // by being re-served.
        let mut meta = load_catalog_meta();
        let stale = meta.stale()
            || meta.last_success_at
                .map(|t| now - t as i64 >= 180).unwrap_or(true);
        crate::diag::log(format!(
            "catalog: scheduled pass ran {}s ago, serving cache (stale={stale})",
            now - last_pass));
        meta.last_attempt_at = Some(now as u64);
        save_catalog_meta(&meta);
        return Ok(CatalogFetch {
            apps: cached_catalog(), stale, network: false,
            note: format!("checked {}m ago",
                          ((now - last_pass) / 60).max(1)),
            meta,
        });
    }
    if let Some(repo) = target {
        crate::diag::log(format!(
            "catalog targeted: repo={repo} reason=check-updates forcing releases API for this repo only (feed/hourly gates bypassed, backoff honored)"));
    } else if force {
        crate::diag::log(
            "catalog: explicit check, bypassing pass dedupe");
    }
    // Stamp at pass start so a crash/restart mid-pass can't
    // immediately re-run a scheduled pass.
    write_stamp("last-pass.txt", now);
    let mut meta = load_catalog_meta();
    let mut verified_any = false;
    let mut stale_reason: Option<String> = None;
    let mut note_failure = |reason: String| {
        if stale_reason.is_none() {
            stale_reason = Some(reason);
        }
    };
    let mut etags = load_etags();
    // Pre-pass Android fingerprints, for the targeted
    // transition line (old -> new) after the fetch.
    let old_android: HashMap<String, String> = target
        .map(|_| cached_catalog().iter().filter_map(|a|
            android_fingerprint(a)
                .map(|fp| (a.repo.clone(), fp))).collect())
        .unwrap_or_default();
    let repos_url = format!(
        "https://api.github.com/users/{OWNER}/repos?per_page=100&type=owner");
    let cached_repos = read_cached_json(&repos_url);
    let last_repos = read_stamp("last-repos.txt");
    // Hourly API work is staggered per machine (0-30 min
    // phase) and stretched as quota falls; an explicit
    // check bypasses both. The 5-minute feed/local pass
    // above is never gated by quota.
    let rate = rate_remaining();
    let hourly = hourly_api_interval_secs(rate);
    let phase = stagger_offset_secs(1800) as i64;
    if !force && rate.map(|r| r <= 30).unwrap_or(false) {
        crate::diag::log_throttled("catalog-api-cadence",
            format!("catalog: rate {rate:?} left, API cadence stretched (hourly work every {}h, release-pass spacing {}s); feed/local checks stay ~5min",
                hourly / 3600,
                github_api_interval_secs(rate, backoff)), 3600);
    }
    // Targeted: cached repo list is enough (the target
    // repo is known); only a missing cache spends the
    // repo-list call. Explicit full checks still refetch.
    let repos_due = cached_repos.is_none()
        || (force && target.is_none())
        || (target.is_none() && now - last_repos > hourly + phase);
    let repos = if repos_due {
        match get_json_cached(&repos_url, &mut etags) {
            Ok(fetched) => {
                crate::diag::log(format!("catalog: repo list {}",
                    if fetched.fresh_body { "fetched" }
                    else if fetched.verified {
                        "unchanged (304 verified)" }
                    else { "cache fallback (stale)" }));
                if fetched.verified {
                    verified_any = true;
                    meta.api_verified_at = Some(now as u64);
                    write_stamp("last-repos.txt", now);
                    meta.repo_list_at = Some(now as u64);
                } else if let Some(reason) = fetched.stale_reason {
                    note_failure(reason);
                }
                fetched.value
            }
            Err(e) => match cached_repos {
                Some(v) => {
                    crate::diag::log(format!(
                        "catalog: repo list failed ({e}), keeping cache"));
                    note_failure("offline".into());
                    v
                }
                None => {
                    finish_meta(&mut meta,
                                Some("offline".into()), false, now);
                    return Err(e);
                }
            },
        }
    } else {
        crate::diag::log_throttled("catalog-repo-cache",
            "catalog: repo list from cache (hourly refresh)",
            3600);
        meta.repo_list_at = meta_stamp("last-repos.txt");
        cached_repos.unwrap_or_default()
    };
    // Safety net: full releases refresh hourly while quota
    // allows, even if feeds look unchanged (asset-only
    // same-version swap the feed missed). It is the big
    // spender (~11 calls), so it only runs with healthy
    // quota (>30 left) on this machine's staggered phase;
    // deferred, the stamp stays put and a later tick
    // retries once quota recovers. An explicit check does
    // not force it — changed feeds still fetch per repo.
    let last_full = read_stamp("last-full-check.txt");
    let quota_ok = rate_remaining().map(|r| r > 30)
        .unwrap_or(true);
    let full_due = target.is_none()
        && now - last_full > hourly + phase;
    let full = full_due && quota_ok;
    if full_due && !quota_ok {
        crate::diag::log_throttled("catalog-full-deferred",
            format!("catalog: full releases refresh deferred, rate {:?} left (needs >30); feed checks continue",
                rate_remaining()), 3600);
    }
    let mut api_verified = load_api_verified();
    let mut feed_checked = load_feed_checked();
    let mut releases = HashMap::new();
    let mut api_calls = 0u32;
    let mut feed_unknown = 0u32;
    for repo in repos.as_array().cloned().unwrap_or_default() {
        let topics: Vec<&str> = repo["topics"].as_array().map(|t|
            t.iter().filter_map(|x| x.as_str()).collect()).unwrap_or_default();
        if !topics.contains(&TOPIC) { continue; }
        let name = repo["name"].as_str().unwrap_or("").to_string();
        let url = format!(
            "https://api.github.com/repos/{OWNER}/{name}/releases?per_page=10");
        let cached = read_cached_json(&url);
        let is_target = target == Some(name.as_str());
        if target.is_some() && !is_target {
            // Targeted pass: every other repo serves its
            // cached releases — no feed check, no API call.
            if let Some(v) = cached {
                releases.insert(name, v);
            }
            continue;
        }
        // Full refresh skips repos the API verified within
        // the hour; their feed still gets checked. The
        // targeted repo always gets a real feed check (so
        // catalog_feed_at moves) and then the API anyway.
        let feed = if !is_target && (cached.is_none()
            || (full && !api_fresh(
                api_verified.get(&name).copied(), now))) {
            FeedStatus::Changed
        } else {
            releases_changed(&name, &mut etags)
        };
        if feed != FeedStatus::Unknown {
            feed_checked.insert(name.clone(), now);
        }
        if feed == FeedStatus::Unchanged && !is_target {
            verified_any = true;
        }
        let need_api = targeted_api_needed(target.is_some(),
            is_target,
            feed == FeedStatus::Unchanged,
            feed == FeedStatus::Unknown, force);
        if feed == FeedStatus::Unknown {
            feed_unknown += 1;
        }
        if need_api && !backoff_active() {
            api_calls += 1;
            match get_json_cached(&url, &mut etags) {
                Ok(fetched) => {
                    if fetched.verified {
                        verified_any = true;
                        meta.api_verified_at = Some(now as u64);
                        api_verified.insert(name.clone(), now);
                    }
                    if !fetched.verified {
                        if let Some(reason) =
                            fetched.stale_reason.clone() {
                            note_failure(reason);
                        }
                    }
                    releases.insert(name, fetched.value);
                }
                Err(e) => {
                    note_failure("offline".into());
                    crate::diag::log(format!(
                        "catalog: releases for {name} failed: {e}"));
                    if let Some(v) = cached {
                        releases.insert(name, v);
                    }
                }
            }
        } else if let Some(v) = cached {
            if need_api || feed == FeedStatus::Unknown {
                note_failure(if backoff_active() {
                    "rate-limit".into()
                } else {
                    "feed-unreachable".into()
                });
            }
            releases.insert(name, v);
        } else {
            note_failure("feed-unreachable".into());
        }
    }
    if feed_unknown > 0 {
        crate::diag::log(format!(
            "catalog: {feed_unknown} release feed(s) unreachable this pass"));
    }
    if full && stale_reason.is_none() {
        write_stamp("last-full-check.txt", now);
    }
    save_api_verified(&api_verified);
    save_feed_checked(&feed_checked);
    save_etags(&etags);
    crate::diag::log(format!(
        "catalog: pass done, {api_calls} releases API call(s), verified_any={verified_any}, rate {:?}",
        rate_remaining()));
    let apps = build_catalog(&repos, &releases);
    // Never hand back a gutted catalog when the cache has a
    // good one (e.g. every releases call rate-limited).
    let good = apps.iter().filter(|a| !a.version.is_empty()).count();
    if good == 0 {
        let cached = cached_catalog();
        if cached.iter().any(|a| !a.version.is_empty()) {
            crate::diag::log(
                "catalog: fresh pass empty, keeping cached catalog");
            finish_meta(&mut meta, Some("empty-check".into()),
                        verified_any, now);
            return Ok(CatalogFetch {
                apps: cached, stale: true, network: true,
                note: "check came back empty — showing cached catalog".into(),
                meta });
        }
        if stale_reason.is_none() {
            stale_reason = Some("empty-check".into());
        }
    }
    if let Some(repo) = target {
        // A targeted pass verified one repo, not the whole
        // catalog: a pre-existing stale reason from other
        // repos stands until a full pass clears it. A
        // fresh catalog stays fresh on the target's proof.
        if stale_reason.is_none() {
            stale_reason = meta.stale_reason.clone();
        }
        for a in apps.iter().filter(|a|
            repo_for_app_id(&a.repo) == repo) {
            let new_fp = android_fingerprint(a)
                .unwrap_or_default();
            let old_fp = old_android.get(&a.repo)
                .cloned().unwrap_or_default();
            crate::diag::log(format!(
                "catalog targeted: app={} repo={repo} reason=check-updates android_fp {} -> {} android_variants={} [{}] catalog_verified_at={:?} catalog_feed_at={:?} version={}",
                a.repo,
                crate::diag::fingerprint_short(&old_fp),
                crate::diag::fingerprint_short(&new_fp),
                a.android_variants.len(),
                a.android_variants.iter()
                    .map(|v| v.name.as_str())
                    .collect::<Vec<_>>().join(","),
                repo_stamp_for_app(&a.repo, &api_verified),
                repo_stamp_for_app(&a.repo, &feed_checked),
                a.version));
        }
    }
    let stale = stale_reason.is_some();
    finish_meta(&mut meta, stale_reason, verified_any, now);
    Ok(CatalogFetch {
        apps, stale, network: true,
        note: if stale && target.is_some() && verified_any {
            "targeted repo re-verified; rest of catalog as last known".into()
        } else if stale {
            "some checks failed — showing last known catalog".into()
        } else { String::new() },
        meta,
    })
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

/// Icon cache: raw README icon per repo, ETag-conditional,
/// plus a decoded-thumbnail disk cache. Cards show icons at
/// 72pt, but the source PNGs are typically 1024px: decoding a
/// dozen of those on every cold open is the slow path. The
/// thumbnail cache stores each icon once at display size
/// (72pt x scale, 2x supersampled, bucketed) keyed by the
/// raw bytes' content hash, so a cold open only decodes
/// small PNGs, an upstream icon change produces a new key
/// (old thumbnails are dropped), and the offline catalog
/// still shows icons. Both cache dirs are size-bounded and
/// a corrupt entry deletes itself and regenerates/refetches.
pub fn icon_path(repo: &str) -> PathBuf {
    cache_dir().join("icons").join(format!("{repo}.png"))
}
fn icons_dir() -> PathBuf { cache_dir().join("icons") }

/// Thumbnail edge for a display scale: 72pt card icon,
/// 2x supersampled so it stays crisp and looks the same as
/// the old fixed 128px decode at 1x, bucketed to 36px steps
/// so small scale changes share a cache entry.
pub fn icon_target_px(pixels_per_point: f32) -> u32 {
    if !pixels_per_point.is_finite() || pixels_per_point <= 0.0 {
        return 144;
    }
    let want = 144.0 * pixels_per_point;
    ((want / 36.0).ceil() * 36.0).clamp(144.0, 432.0) as u32
}

fn icon_hash(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(bytes);
    digest[..8].iter().map(|b| format!("{b:02x}")).collect()
}
fn sanitize_repo(repo: &str) -> String {
    repo.chars().map(|c|
        if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c }
        else { '_' }).collect()
}
/// Hash embedded in a thumbnail filename for `repo`, if the
/// name is one of ours: `{repo}-{target}-{hash}.png`.
fn thumb_hash_of(name: &str, repo: &str) -> Option<String> {
    let stem = name.strip_suffix(".png")?;
    let rest = stem.strip_prefix(&format!("{}-", sanitize_repo(repo)))?;
    let (target, hash) = rest.split_once('-')?;
    if target.is_empty() || !target.chars().all(|c| c.is_ascii_digit())
        || hash.len() != 16
        || !hash.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    Some(hash.to_string())
}

fn write_atomic_bytes(path: &PathBuf, bytes: &[u8]) -> bool {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes).is_ok()
        && std::fs::rename(&tmp, path).is_ok()
}

/// Bound a cache dir: oldest files go first until both the
/// byte and file-count caps hold. `keep` is never removed.
fn prune_dir(dir: &std::path::Path, max_bytes: u64,
             max_files: usize, keep: Option<&PathBuf>) {
    let mut files: Vec<(std::time::SystemTime, u64, PathBuf)> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for e in entries.flatten() {
            if let Ok(m) = e.metadata() {
                if m.is_file() {
                    files.push((m.modified()
                        .unwrap_or(std::time::SystemTime::UNIX_EPOCH),
                        m.len(), e.path()));
                }
            }
        }
    }
    files.sort_by_key(|(t, _, _)| *t);
    let mut total: u64 = files.iter().map(|(_, n, _)| n).sum();
    let mut count = files.len();
    for (_, len, path) in files {
        if total <= max_bytes && count <= max_files { break; }
        if keep.map(|k| k == &path).unwrap_or(false) { continue; }
        if std::fs::remove_file(&path).is_ok() {
            total = total.saturating_sub(len);
            count -= 1;
        }
    }
}

pub struct IconThumb {
    pub image: image::RgbaImage,
    pub cache_hit: bool,
    pub hash: String,
    /// Why a miss missed: "no-entry" (first decode, changed
    /// icon, or new display size) vs "healed" (corrupt or
    /// wrong-size entry replaced). "hit" on a hit.
    pub miss_reason: &'static str,
}

/// Decode `raw` at thumbnail size, serving/storing the
/// disk cache under `dir` (the icons dir). A corrupt or
/// wrong-size cached thumbnail is deleted and regenerated
/// from the raw bytes; corrupt raw bytes return None.
fn icon_thumb_in(dir: &std::path::Path, repo: &str,
                 raw: &[u8], target: u32) -> Option<IconThumb> {
    if raw.is_empty() || target == 0 { return None; }
    let hash = icon_hash(raw);
    let thumbs = dir.join("thumbs");
    let path = thumbs.join(format!(
        "{}-{target}-{hash}.png", sanitize_repo(repo)));
    let mut miss_reason = "no-entry";
    if path.exists() {
        if let Ok(img) = image::open(&path) {
            let rgba = img.to_rgba8();
            if rgba.width() > 0 && rgba.height() > 0
                && rgba.width() <= target && rgba.height() <= target {
                return Some(IconThumb {
                    image: rgba, cache_hit: true, hash,
                    miss_reason: "hit" });
            }
        }
        // Corrupt or wrong-size entry: self-heal below.
        miss_reason = "healed";
        let _ = std::fs::remove_file(&path);
    }
    let decoded = image::load_from_memory(raw).ok()?;
    if decoded.width() > 8192 || decoded.height() > 8192 {
        return None;
    }
    // thumbnail() upscales small sources; icons are shown
    // at 72pt either way, so keep small ones as-is.
    let thumb = if decoded.width() > target
        || decoded.height() > target {
        decoded.thumbnail(target, target).to_rgba8()
    } else {
        decoded.to_rgba8()
    };
    let mut png = std::io::Cursor::new(Vec::new());
    if thumb.write_to(&mut png, image::ImageFormat::Png).is_ok() {
        write_atomic_bytes(&path, png.get_ref());
    }
    // Drop this repo's thumbnails of any older icon version
    // (different content hash, any size), then bound the dir.
    if let Ok(entries) = std::fs::read_dir(&thumbs) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if let Some(h) = thumb_hash_of(&name, repo) {
                if h != hash { let _ = std::fs::remove_file(e.path()); }
            }
        }
    }
    prune_dir(&thumbs, 8 * 1024 * 1024, 64, Some(&path));
    Some(IconThumb { image: thumb, cache_hit: false, hash,
                     miss_reason })
}

/// Thumbnail for a repo's raw icon bytes at `target` px.
/// Corrupt raw bytes clear the cached raw file (only if it
/// still holds those exact bytes) so the next refresh
/// refetches unconditionally instead of trusting its ETag.
pub fn icon_thumb(repo: &str, raw: &[u8], target: u32)
    -> Option<IconThumb> {
    let out = icon_thumb_in(&icons_dir(), repo, raw, target);
    if out.is_none() && !raw.is_empty() {
        let path = icon_path(repo);
        if std::fs::read(&path).map(|b| b == raw).unwrap_or(false) {
            let _ = std::fs::remove_file(&path);
            crate::diag::log(format!(
                "icons: {repo} cached icon corrupt, cleared for refetch"));
        }
    }
    out
}

const ICON_FILES: [&str; 4] = ["assets/icon-readme.png",
    "assets/icon.png", "docs/icon-readme.png", "docs/icon.png"];
fn icon_url(repo: &str, file: &str) -> String {
    format!("https://raw.githubusercontent.com/{OWNER}/{repo}/HEAD/{file}")
}
fn valid_icon(bytes: &[u8]) -> bool {
    bytes.len() > 8 && &bytes[1..4] == b"PNG"
        && image::load_from_memory(bytes)
            .map(|i| i.width() <= 4096 && i.height() <= 4096)
            .unwrap_or(false)
}

pub fn refresh_icon(repo: &str, etags: &mut HashMap<String, String>) {
    if repo == "HomesteadCompanion" || repo == "LaunchingReality" {
        return; // companion shares Homestead's; self is embedded
    }
    let path = icon_path(repo);
    let existing = std::fs::read(&path).unwrap_or_default();
    let existing_valid = existing.len() > 8
        && &existing[1..4] == b"PNG";
    for file in ICON_FILES {
        let url = icon_url(repo, file);
        // Only trust the ETag when the cached copy is usable;
        // a missing/corrupt copy must refetch the full icon.
        let mut conditional = existing_valid;
        loop {
            let mut req = ureq::get(&url)
                .set("User-Agent", "LaunchingReality");
            if conditional {
                if let Some(tag) = etags.get(&url) {
                    req = req.set("If-None-Match", tag);
                }
            }
            match req.call() {
                Ok(resp) if resp.status() == 304 => {
                    if existing_valid { return; }
                    if conditional {
                        conditional = false;
                        continue; // retry unconditional
                    }
                    break;
                }
                Ok(resp) if resp.status() == 200 => {
                    let tag = resp.header("etag")
                        .map(|t| t.to_string());
                    let mut bytes = Vec::new();
                    use std::io::Read;
                    let read_ok = resp.into_reader().take(4_000_000)
                        .read_to_end(&mut bytes).is_ok();
                    if !read_ok || !valid_icon(&bytes) {
                        break; // try the next candidate path
                    }
                    if bytes != existing {
                        // Atomic replace; the content-hash key
                        // invalidates old thumbnails on next
                        // display, and unchanged icons keep
                        // their mtime so nothing reloads.
                        write_atomic_bytes(&path, &bytes);
                    }
                    if let Some(tag) = tag {
                        etags.insert(url.clone(), tag);
                    }
                    return;
                }
                Ok(_) => break,
                Err(ureq::Error::Status(304, _)) => {
                    if existing_valid { return; }
                    if conditional {
                        conditional = false;
                        continue;
                    }
                    break;
                }
                Err(_) => break,
            }
        }
    }
}

/// Last icon-check time per repo, so the daily recheck gate
/// doesn't need to touch the raw file (touching changed its
/// mtime and forced a reload every day).
fn icon_checks_path() -> PathBuf {
    cache_dir().join("icon-checks.json")
}
fn load_icon_checks() -> HashMap<String, i64> {
    std::fs::read_to_string(icon_checks_path()).ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// My own icon lives embedded in the binary, so it was
/// never written to the icon cache — anything reading
/// the cache from outside (Homestead's broker serving
/// Companion tile icons) found no LaunchingReality.png
/// and 404'd. Write the embedded icon into the cache
/// like every other repo's. Returns true when written.
fn ensure_self_icon_in(icons: &std::path::Path) -> bool {
    let bytes: &[u8] = include_bytes!("../assets/icon.png");
    let path = icons.join("LaunchingReality.png");
    if std::fs::read(&path).map(|b| b == bytes)
        .unwrap_or(false) {
        return false;
    }
    write_atomic_bytes(&path, bytes)
}

pub fn refresh_icons(repos: &[String]) {
    ensure_self_icon_in(&icons_dir());
    // Icons change rarely: only fetch missing ones, or recheck
    // at most daily — not 11 raw requests on every 5-min pass.
    // A missing/corrupt copy of an icon we once had (ETag on
    // file, or bad PNG signature) refetches immediately.
    let mut etags = load_etags();
    let mut checks = load_icon_checks();
    let now = now_secs();
    let mut attempted = 0u32;
    for r in repos {
        if r == "HomesteadCompanion" || r == "LaunchingReality" {
            continue;
        }
        let path = icon_path(r);
        // Header only: PNG validity needs 8 bytes, not the
        // whole raw icon on every pass.
        let raw = {
            use std::io::Read;
            let mut buf = vec![0u8; 8];
            let n = std::fs::File::open(&path)
                .and_then(|mut f| f.read(&mut buf))
                .unwrap_or(0);
            buf.truncate(n);
            buf
        };
        let had_icon = ICON_FILES.iter()
            .any(|f| etags.contains_key(&icon_url(r, f)));
        let broken = (!raw.is_empty()
                && (raw.len() < 8 || &raw[1..4] != b"PNG"))
            || (raw.is_empty() && had_icon);
        // Fall back to the raw file's mtime for caches from
        // before the check-stamp file existed.
        let last = checks.get(r).copied().unwrap_or_else(||
            std::fs::metadata(&path)
                .and_then(|m| m.modified()).ok()
                .and_then(|t| t.duration_since(
                    std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64).unwrap_or(0));
        if !broken && last > 0 && now - last < 24 * 3600 { continue; }
        attempted += 1;
        refresh_icon(r, &mut etags);
        checks.insert(r.clone(), now);
    }
    // Keep the stamp map to repos still in the catalog.
    if !repos.is_empty() {
        checks.retain(|r, _| repos.contains(r));
    }
    if let Ok(s) = serde_json::to_string(&checks) {
        write_atomic(&icon_checks_path(), &s);
    }
    save_etags(&etags);
    prune_dir(&icons_dir(), 32 * 1024 * 1024, 64, None);
    prune_dir(&icons_dir().join("thumbs"), 8 * 1024 * 1024, 64, None);
    // Deduped outcome summary: a repo whose icon never
    // arrives (no candidate path, offline) was silent
    // before — the card just showed a placeholder.
    let missing: Vec<&str> = repos.iter()
        .filter(|r| *r != "HomesteadCompanion"
            && *r != "LaunchingReality")
        .filter(|r| {
            use std::io::Read;
            let mut buf = [0u8; 8];
            let n = std::fs::File::open(icon_path(r))
                .and_then(|mut f| f.read(&mut buf))
                .unwrap_or(0);
            n < 8 || &buf[1..4] != b"PNG"
        })
        .map(|r| r.as_str()).collect();
    crate::diag::log_transition("icons-refresh", format!(
        "icons: refresh attempted={attempted} missing={}",
        if missing.is_empty() { "none".to_string() }
        else { missing.join(",") }));
}

#[cfg(test)]
mod tests {
    #[test]
    fn platform_verdict_names_incompatible() {
        let asset = |n: &str| Asset {
            name: n.into(), url: String::new(), size: 1,
            digest: String::new(), updated_at: String::new() };
        let mut picket = AppInfo::default();
        picket.windows = Some(asset("Picket-Setup.exe"));
        assert_eq!(picket.platform_verdict_for(true),
            (false, "Windows only \u{2014} no macOS build".into()));
        assert!(picket.platform_verdict_for(false).0);
        let mut toolbox = AppInfo::default();
        toolbox.android = Some(asset("Toolbox.apk"));
        assert_eq!(toolbox.platform_verdict_for(false).1,
            "Phone/web only \u{2014} no Windows build");
        let mut both = AppInfo::default();
        both.windows = Some(asset("a.exe"));
        both.macos = Some(asset("a.dmg"));
        assert!(both.platform_verdict_for(true).0);
        assert!(both.platform_verdict_for(false).0);
    }

    use super::*;
    #[test]
    fn versions_compare() {
        assert!(version_tuple("1.3.0") > version_tuple("v1.2.9"));
        assert_eq!(version_tuple("0.1.0"), (0, 1, 0));
        assert_eq!(version_tuple(""), (0, 0, 0));
    }
    #[test]
    fn server_mode_interval_is_long() {
        assert_eq!(interval_secs(true), 30 * 60);
    }
    #[test]
    fn hidden_window_updates_at_foreground_cadence() {
        // Tray-hidden must check (and install) as often as
        // foreground. The periodic pass is local + feed
        // (zero API calls), so low quota never stretches
        // it; only Server mode does. API-spending cadence
        // stretches separately, by rate band.
        assert_eq!(interval_secs(false), 5 * 60);
        assert_eq!(suggested_interval_secs(false, true),
                   suggested_interval_secs(false, false));
        assert_eq!(github_api_interval_secs(None, 0), 5 * 60);
        assert_eq!(github_api_interval_secs(Some(31), 0), 5 * 60);
        assert_eq!(github_api_interval_secs(Some(30), 0), 10 * 60);
        assert_eq!(github_api_interval_secs(Some(15), 0), 10 * 60);
        assert_eq!(github_api_interval_secs(Some(14), 0), 20 * 60);
        assert_eq!(github_api_interval_secs(Some(0), 0), 20 * 60);
        // Hard backoff honors the reset, whatever the rate.
        assert_eq!(github_api_interval_secs(Some(99), 600), 630);
        assert_eq!(hourly_api_interval_secs(None), 3600);
        assert_eq!(hourly_api_interval_secs(Some(31)), 3600);
        assert_eq!(hourly_api_interval_secs(Some(30)), 7200);
        assert_eq!(hourly_api_interval_secs(Some(15)), 7200);
        assert_eq!(hourly_api_interval_secs(Some(14)), 14400);
    }
    #[test]
    fn rate_bands_match_cadence_thresholds() {
        assert_eq!(rate_band(60), "healthy");
        assert_eq!(rate_band(31), "healthy");
        assert_eq!(rate_band(30), "stretched");
        assert_eq!(rate_band(15), "stretched");
        assert_eq!(rate_band(14), "low");
        assert_eq!(rate_band(0), "low");
    }
    #[test]
    fn catalog_transitions_fire_once() {
        // Recovery carries the stale duration.
        assert_eq!(catalog_transition_line(
            Some("offline"), Some(1000), None, 4600).unwrap(),
            "catalog: recovered fresh after 3600s stale (was offline)");
        assert_eq!(catalog_transition_line(
            None, None, Some("rate-limit"), 100).unwrap(),
            "catalog: went stale (rate-limit)");
        assert!(catalog_transition_line(
            Some("offline"), Some(1000), Some("rate-limit"), 1600)
            .unwrap().contains("offline -> rate-limit"));
        // Unchanged states stay silent.
        assert!(catalog_transition_line(
            Some("offline"), Some(1000), Some("offline"), 2000)
            .is_none());
        assert!(catalog_transition_line(None, None, None, 2000)
            .is_none());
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
            {"tag_name":"companion-v0.12.0","body":"","draft":false,"prerelease":false,"assets":[
                {"name":"Homestead-Companion-v0.12.0.apk","browser_download_url":"uc","size":9,"updated_at":"t","digest":""}]},
            {"tag_name":"companion-v0.14.0","body":"","draft":false,"prerelease":true,"assets":[
                {"name":"Homestead-Companion-v0.14.0.apk","browser_download_url":"uc14","size":9,"updated_at":"t","digest":""}]},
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
        // Companion releases are prerelease-flagged; the
        // newest on its track counts (field: stuck at
        // 0.12.0 while 0.14.0 was published).
        assert_eq!(comp.version, "0.14.0");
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
        let fetched = get_json_cached(&url, &mut etags).unwrap();
        assert!(!fetched.fresh_body);
        assert!(fetched.verified,
                "304 with a cached body is verified current");
        assert_eq!(fetched.value[0]["tag_name"], "v1.0.0");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn catalog_last_success_moves_on_partial_verified_pass() {
        // Field 2026-12-28: installs used fingerprints
        // fetched 21:39-21:48Z while the label read "last
        // successful catalog check never — stale
        // (rate-limit)". One failed repo must not pin
        // last_success when other data verified fresh; the
        // catalog stays labeled stale until a clean pass.
        let mut meta = CatalogMeta::default();
        apply_catalog_outcome(&mut meta,
            Some("rate-limit".into()), true, 1_798_500_000);
        assert_eq!(meta.last_success_at, Some(1_798_500_000));
        assert_eq!(meta.last_attempt_at, Some(1_798_500_000));
        assert!(meta.stale(), "partial pass stays stale-labeled");
        assert_eq!(meta.stale_since, Some(1_798_500_000));
        // A pass that verified nothing (backoff/cache) does
        // not move last_success.
        apply_catalog_outcome(&mut meta,
            Some("rate-limit".into()), false, 1_798_500_600);
        assert_eq!(meta.last_success_at, Some(1_798_500_000));
        assert_eq!(meta.last_attempt_at, Some(1_798_500_600));
        assert_eq!(meta.stale_since, Some(1_798_500_000),
                   "stale_since is the first stale pass");
        // Fully clean pass clears stale and moves success.
        apply_catalog_outcome(&mut meta, None, true, 1_798_501_200);
        assert_eq!(meta.last_success_at, Some(1_798_501_200));
        assert!(!meta.stale());
        assert_eq!(meta.stale_since, None);
        // Cache-only pass (nothing verified, nothing
        // errored) must not move last_success or read
        // fresh: it is labeled unverified-cache.
        apply_catalog_outcome(&mut meta, None, false, 1_798_501_800);
        assert_eq!(meta.last_success_at, Some(1_798_501_200));
        assert_eq!(meta.stale_reason.as_deref(),
                   Some("unverified-cache"));
    }

    #[test]
    fn machine_offset_stable_and_in_range() {
        for window in [300u64, 1800, 3600] {
            let a = machine_offset_secs("DESKTOP-ONE", window);
            assert_eq!(a, machine_offset_secs("DESKTOP-ONE", window),
                       "same machine, same phase");
            assert!(a < window);
        }
        assert_eq!(machine_offset_secs("x", 0), 0);
        // Distinct machines spread: not all one phase.
        let phases: std::collections::HashSet<u64> =
            ["DESKTOP-ONE", "LAPTOP-TWO", "MINI-THREE", "MAC-FOUR"]
                .iter().map(|n| machine_offset_secs(n, 300))
                .collect();
        assert!(phases.len() > 1, "{phases:?}");
        // Full-refresh skip: API-verified within the hour.
        assert!(api_fresh(Some(1000), 1000 + 3599));
        assert!(!api_fresh(Some(1000), 1000 + 3600));
        assert!(!api_fresh(None, 1000));
    }

    fn test_png(w: u32, h: u32, rgba: [u8; 4]) -> Vec<u8> {
        let img = image::RgbaImage::from_pixel(w, h,
            image::Rgba(rgba));
        let mut out = std::io::Cursor::new(Vec::new());
        img.write_to(&mut out, image::ImageFormat::Png).unwrap();
        out.into_inner()
    }
    fn thumb_test_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "lr-icon-test-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
    #[test]
    fn icon_target_scales_with_display() {
        assert_eq!(icon_target_px(1.0), 144);  // 72pt, 2x supersample
        assert_eq!(icon_target_px(1.25), 180);
        assert_eq!(icon_target_px(1.5), 216);
        assert_eq!(icon_target_px(2.0), 288);
        assert_eq!(icon_target_px(4.0), 432);  // capped
        assert_eq!(icon_target_px(0.0), 144);
        assert_eq!(icon_target_px(f32::NAN), 144);
    }
    #[test]
    fn self_icon_written_to_cache() {
        let dir = std::env::temp_dir().join(format!(
            "lr-self-icon-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert!(ensure_self_icon_in(&dir));
        let bytes = std::fs::read(
            dir.join("LaunchingReality.png")).unwrap();
        assert_eq!(&bytes[1..4], b"PNG");
        // Second pass is a no-op (mtime preserved).
        assert!(!ensure_self_icon_in(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn icon_thumb_caches_at_display_size() {
        let dir = thumb_test_dir("cache");
        let raw = test_png(1024, 1024, [200, 30, 30, 255]);
        let first = icon_thumb_in(&dir, "PaperTrail", &raw, 144)
            .unwrap();
        assert!(!first.cache_hit);
        assert_eq!(first.miss_reason, "no-entry");
        assert_eq!((first.image.width(), first.image.height()),
                   (144, 144));
        let second = icon_thumb_in(&dir, "PaperTrail", &raw, 144)
            .unwrap();
        assert!(second.cache_hit);
        assert_eq!(second.image.as_raw(), first.image.as_raw());
        // A different display size is its own cache entry.
        let hidpi = icon_thumb_in(&dir, "PaperTrail", &raw, 288)
            .unwrap();
        assert!(!hidpi.cache_hit);
        assert_eq!(hidpi.image.width(), 288);
        // Changed icon upstream: new hash, miss, old thumbs gone.
        let raw2 = test_png(1024, 1024, [30, 30, 200, 255]);
        let changed = icon_thumb_in(&dir, "PaperTrail", &raw2, 144)
            .unwrap();
        assert!(!changed.cache_hit);
        assert_ne!(changed.hash, first.hash);
        let names: Vec<String> = std::fs::read_dir(dir.join("thumbs"))
            .unwrap().flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert!(names.iter().all(|n|
            thumb_hash_of(n, "PaperTrail").as_deref()
                == Some(changed.hash.as_str())), "{names:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn icon_thumb_self_heals_and_keeps_aspect() {
        let dir = thumb_test_dir("heal");
        // Non-square source keeps its aspect; small sources
        // are never upscaled.
        let raw = test_png(512, 256, [10, 200, 10, 255]);
        let t = icon_thumb_in(&dir, "Picket", &raw, 144).unwrap();
        assert_eq!((t.image.width(), t.image.height()), (144, 72));
        let small = test_png(48, 48, [10, 10, 200, 255]);
        let t = icon_thumb_in(&dir, "Toolbox", &small, 144).unwrap();
        assert_eq!(t.image.width(), 48);
        // Corrupt the cached thumbnail: next call regenerates.
        let cached = dir.join("thumbs").join(format!(
            "Picket-144-{}.png", icon_hash(&raw)));
        std::fs::write(&cached, b"not a png").unwrap();
        let healed = icon_thumb_in(&dir, "Picket", &raw, 144)
            .unwrap();
        assert!(!healed.cache_hit);
        assert_eq!(healed.miss_reason, "healed");
        assert_eq!(healed.image.width(), 144);
        assert!(icon_thumb_in(&dir, "Picket", &raw, 144)
            .unwrap().cache_hit);
        // Corrupt raw bytes yield no icon, not a panic.
        assert!(icon_thumb_in(&dir, "Picket", b"garbage", 144)
            .is_none());
        assert!(icon_thumb_in(&dir, "Picket", b"", 144).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn icon_cache_prune_bounds_size() {
        let dir = thumb_test_dir("prune");
        let mut paths = Vec::new();
        for i in 0..6 {
            let path = dir.join(format!("f{i}.png"));
            std::fs::write(&path, vec![0u8; 1000]).unwrap();
            paths.push(path);
            // Distinct mtimes, oldest first.
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        prune_dir(&dir, 2500, 64, Some(&paths[5]));
        let left: Vec<_> = std::fs::read_dir(&dir).unwrap()
            .flatten().collect();
        assert!(left.len() <= 3, "{} files left", left.len());
        assert!(paths[5].exists(), "kept file must survive");
        assert!(!paths[0].exists(), "oldest goes first");
        prune_dir(&dir, u64::MAX, 1, None);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn prerelease_and_old_hotfix_never_selected() {
        let repos = serde_json::json!([
            {"name":"Picket","description":"","homepage":"",
             "html_url":"","topics":["shawnrodis-app"]}]);
        let mut releases = HashMap::new();
        // Newest first as GitHub returns: a prerelease ahead
        // of stable, then a hotfix on the old branch
        // published after the current stable.
        releases.insert("Picket".into(), serde_json::json!([
            {"tag_name":"v2.0.0","draft":false,"prerelease":true,
             "published_at":"2026-12-28T00:00:00Z","assets":[]},
            {"tag_name":"v1.2.1","draft":false,"prerelease":false,
             "published_at":"2026-12-27T00:00:00Z","assets":[]},
            {"tag_name":"v1.3.0","draft":false,"prerelease":false,
             "published_at":"2026-12-20T00:00:00Z","assets":[
                {"name":"Picket-Setup-v1.3.0.exe",
                 "browser_download_url":"u","size":1,
                 "updated_at":"t","digest":""}]},
            {"tag_name":"v1.4.0","draft":true,"prerelease":false,
             "published_at":"2026-12-28T00:00:00Z","assets":[]}
        ]));
        let apps = build_catalog(&repos, &releases);
        assert_eq!(apps[0].version, "1.3.0");
        assert_eq!(apps[0].releases[0].version, "1.3.0");
        assert!(apps[0].releases.iter()
            .all(|r| r.version != "2.0.0"));
    }
    #[test]
    fn asset_rename_without_setup_still_classifies() {
        // A same-version asset swap that renames the
        // installer must not make the app read as
        // phone/web-only and current.
        let mut app = AppInfo::default();
        classify(&mut app, &[
            Asset { name: "Picket-v1.3.0.exe".into(),
                    url: "u1".into(), size: 1,
                    updated_at: "t2".into(), digest: "sha256:b".into() },
            Asset { name: "Picket-Uninstall.exe".into(),
                    url: "u2".into(), size: 1,
                    updated_at: "t".into(), digest: String::new() },
        ]);
        assert_eq!(app.windows.as_ref().unwrap().url, "u1");
        // Setup still wins when both exist.
        classify(&mut app, &[
            Asset { name: "Picket-v1.3.0.exe".into(),
                    url: "u1".into(), size: 1,
                    updated_at: "t".into(), digest: String::new() },
            Asset { name: "Picket-Setup-v1.3.0.exe".into(),
                    url: "u3".into(), size: 1,
                    updated_at: "t".into(), digest: String::new() },
        ]);
        assert_eq!(app.windows.as_ref().unwrap().url, "u3");
        // Fingerprint changes on a rename alone, so the swap
        // is detected as a patch owed.
        let a = Asset { name: "Picket-Setup.exe".into(),
            url: "u".into(), size: 1, updated_at: "t".into(),
            digest: "sha256:a".into() };
        let b = Asset { name: "Picket-v1.3.0.exe".into(),
            ..a.clone() };
        assert_ne!(a.fingerprint(), b.fingerprint());
    }
    #[test]
    fn delta_assets_never_classify_as_installers() {
        let mut app = AppInfo::default();
        let a = |name: &str| Asset {
            name: name.into(), url: "u".into(), size: 1,
            updated_at: "t".into(), digest: String::new() };
        classify(&mut app, &[
            a("Homestead-Setup-v2.12.0.exe"),
            a("Homestead-Setup-v2.12.0.exe.bsdiff"),
            a("Homestead-macOS-v2.12.0.dmg"),
            a("Homestead-macOS-v2.12.0.dmg.bsdiff"),
            a("Homestead.apk"),
            a("Homestead.apk.bsdiff"),
            a("delta-manifest.json"),
        ]);
        assert_eq!(app.windows.as_ref().unwrap().name,
                   "Homestead-Setup-v2.12.0.exe");
        assert_eq!(app.macos.as_ref().unwrap().name,
                   "Homestead-macOS-v2.12.0.dmg");
        assert_eq!(app.android.as_ref().unwrap().name,
                   "Homestead.apk");
        assert_eq!(app.delta_assets.len(), 3);
        assert_eq!(app.delta_manifest.as_ref().unwrap().name,
                   "delta-manifest.json");
    }
    #[test]
    fn rate_limit_backoff_decision() {
        // Low quota: back off to reset.
        assert_eq!(backoff_until_for(200, 5, 2000, 1000), 2000);
        // 403/429 without a reset: five minutes, not hammering.
        assert_eq!(backoff_until_for(403, 99, 0, 1000), 1300);
        assert_eq!(backoff_until_for(429, 99, 0, 1000), 1300);
        // Healthy: no backoff.
        assert_eq!(backoff_until_for(200, 99, 2000, 1000), 0);
    }
    #[test]
    fn phone_web_catalog_flags() {
        // Field-verified shapes 2026-12-28: PhotoCraft is
        // Android-only, Toolbox Android+web, Lumpiacraft
        // web-only. None may claim a Windows installer.
        let repos = serde_json::json!([
            {"name":"PhotoCraftExpress","description":"",
             "homepage":"","html_url":"",
             "topics":["shawnrodis-app"]},
            {"name":"Toolbox","description":"",
             "homepage":"https://shawnrodis.github.io/Toolbox/",
             "html_url":"","topics":["shawnrodis-app"]},
            {"name":"Lumpiacraft","description":"",
             "homepage":"https://shawnrodis.github.io/Lumpiacraft/",
             "html_url":"","topics":["shawnrodis-app"]}
        ]);
        let mut releases = HashMap::new();
        releases.insert("PhotoCraftExpress".into(),
            serde_json::json!([{"tag_name":"v0.2.11",
                "draft":false,"prerelease":false,"assets":[
                {"name":"PhotoCraftExpress_v0.2.11.apk",
                 "browser_download_url":"u","size":1,
                 "updated_at":"t","digest":""}]}]));
        releases.insert("Toolbox".into(),
            serde_json::json!([{"tag_name":"v1.3.22",
                "draft":false,"prerelease":false,"assets":[
                {"name":"Toolbox_v1.3.22.apk",
                 "browser_download_url":"u","size":1,
                 "updated_at":"t","digest":""},
                {"name":"Toolbox_v1.3.22.html",
                 "browser_download_url":"u2","size":1,
                 "updated_at":"t","digest":""}]}]));
        releases.insert("Lumpiacraft".into(),
            serde_json::json!([{"tag_name":"v1.2.0",
                "draft":false,"prerelease":false,"assets":[
                {"name":"Lumpiacraft-v1.2.0.html",
                 "browser_download_url":"u","size":1,
                 "updated_at":"t","digest":""}]}]));
        let apps = build_catalog(&repos, &releases);
        let get = |repo: &str| apps.iter()
            .find(|a| a.repo == repo).unwrap();
        let photo = get("PhotoCraftExpress");
        assert!(photo.windows.is_none() && photo.macos.is_none());
        assert!(photo.android.is_some());
        assert!(photo.web_url.is_empty());
        let toolbox = get("Toolbox");
        assert!(toolbox.windows.is_none()
            && toolbox.macos.is_none());
        assert!(toolbox.android.is_some());
        assert!(!toolbox.web_url.is_empty());
        let lumpia = get("Lumpiacraft");
        assert!(lumpia.windows.is_none()
            && lumpia.macos.is_none()
            && lumpia.android.is_none());
        assert!(!lumpia.web_url.is_empty());
    }
    #[test]
    fn tile_timestamp_formats_local_cleanly() {
        // 2026-12-28T20:29:00Z at UTC-5 = Dec 28, 3:29 PM.
        let epoch = 1798489740u64;
        assert_eq!(fmt_epoch_with_offset(epoch, -5 * 3600, epoch),
                   "Dec 28, 3:29 PM");
        // Same instant at UTC+14 crosses into Dec 29.
        assert_eq!(fmt_epoch_with_offset(epoch, 14 * 3600, epoch),
                   "Dec 29, 10:29 AM");
        // A different year is shown, not hidden.
        let old = epoch - 400 * 86400;
        assert!(fmt_epoch_with_offset(old, -5 * 3600, epoch)
            .contains("2025"));
        // Unknown never fabricates a label.
        assert_eq!(updated_label(0, false), "");
        assert_eq!(patch_label(0), "");
    }
    #[test]
    fn targeted_repo_mapping_and_decision() {
        // Companion lives on the Homestead repo track;
        // phone slugs map to their repos.
        assert_eq!(repo_for_app_id("companion"), "Homestead");
        assert_eq!(repo_for_app_id("HomesteadCompanion"),
                   "Homestead");
        assert_eq!(repo_for_app_id("toolbox"), "Toolbox");
        assert_eq!(repo_for_app_id("photocraft"),
                   "PhotoCraftExpress");
        assert_eq!(repo_for_app_id("PhotoCraftExpress"),
                   "PhotoCraftExpress");
        assert_eq!(repo_for_app_id("Picket"), "Picket");
        assert_eq!(canonical_app_repo("companion"),
                   "HomesteadCompanion");
        assert_eq!(canonical_app_repo("photocraft"),
                   "PhotoCraftExpress");
        // Target forces the API even feed-unchanged;
        // non-targets in a targeted pass never spend.
        assert!(targeted_api_needed(true, true, true, false, true));
        assert!(targeted_api_needed(true, true, false, true, true));
        assert!(!targeted_api_needed(true, false, false, false, true));
        // Feed unknown: explicit spends, scheduled does not.
        assert!(targeted_api_needed(false, false, false, true, true));
        assert!(!targeted_api_needed(false, false, false, true, false));
        assert!(targeted_api_needed(false, false, false, false, false));
        assert!(!targeted_api_needed(false, false, true, false, true));
    }

    #[test]
    fn android_state_fields_from_asset() {
        let mut app = AppInfo::default();
        app.repo = "Toolbox".into();
        assert_eq!(android_fingerprint(&app), None);
        assert_eq!(android_patch_at(&app), None);
        app.android = Some(Asset {
            name: "Toolbox_v1.3.22.apk".into(),
            url: "https://example.invalid/x.apk".into(),
            size: 123,
            updated_at: "2026-12-30T21:20:00Z".into(),
            digest: "sha256:abc".into(),
        });
        assert_eq!(android_fingerprint(&app).unwrap(),
            "Toolbox_v1.3.22.apk|123|2026-12-30T21:20:00Z|sha256:abc");
        assert_eq!(android_patch_at(&app),
                   rfc3339_epoch("2026-12-30T21:20:00Z"));
        // Per-repo stamps: Companion reads Homestead's.
        let mut stamps = HashMap::new();
        stamps.insert("Homestead".to_string(), 111i64);
        stamps.insert("Toolbox".to_string(), 222i64);
        assert_eq!(repo_stamp_for_app("HomesteadCompanion",
                                      &stamps), Some(111));
        assert_eq!(repo_stamp_for_app("Toolbox", &stamps),
                   Some(222));
        assert_eq!(repo_stamp_for_app("Picket", &stamps), None);
        stamps.insert("Picket".to_string(), 0i64);
        assert_eq!(repo_stamp_for_app("Picket", &stamps), None);
    }
    #[test]
    fn android_variants_keep_every_apk() {
        // Installed phone copy may be the arm64 variant
        // while the primary catalog asset is universal:
        // every .apk must survive classification.
        let repos = serde_json::json!([{
            "name": "PhotoCraftExpress",
            "topics": [TOPIC], "fork": false,
            "archived": false, "description": "",
            "homepage": "", "html_url": "",
        }]);
        let asset = |name: &str, size: u64| serde_json::json!({
            "name": name, "size": size,
            "browser_download_url":
                format!("https://example.invalid/{name}"),
            "updated_at": "2026-12-30T21:20:00Z",
            "digest": format!("sha256:{}", "a".repeat(64)),
        });
        let mut releases = HashMap::new();
        releases.insert("PhotoCraftExpress".to_string(),
            serde_json::json!([{
                "tag_name": "v0.2.11", "draft": false,
                "prerelease": false, "body": "",
                "published_at": "2026-12-30T21:20:00Z",
                "assets": [
                    asset("PhotoCraft-arm64-v0.2.11.apk", 10),
                    asset("PhotoCraft-v0.2.11.apk", 20),
                    asset("PhotoCraft-v0.2.11.apk", 20),
                ],
            }]));
        let apps = build_catalog(&repos, &releases);
        let app = &apps[0];
        assert_eq!(app.android.as_ref().unwrap().name,
                   "PhotoCraft-v0.2.11.apk");
        let fps = android_variant_fingerprints(app);
        assert_eq!(fps.len(), 2, "{fps:?}");
        assert!(fps[0].starts_with(
            "PhotoCraft-arm64-v0.2.11.apk|10|"));
        assert!(fps[1].starts_with("PhotoCraft-v0.2.11.apk|20|"));
    }
}

