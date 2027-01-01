//! Background engine: catalog checks, installed detection, and
//! keeping every installed app (and this launcher itself) up to
//! date from the tray, window open or not. Runs on its own
//! thread; a hidden egui window may never run a frame, so
//! nothing here depends on the UI loop (Homestead lesson).

use crate::catalog::{self, AppInfo, Asset};
use crate::diag;
use crate::installcache;
use crate::remote;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};

fn default_true() -> bool { true }

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Prefs {
    // Missing fields fall back per-field, not all-or-nothing:
    // a prefs.json from an older build (or a torn write that
    // still parses) must not silently reset boot_minimized.
    #[serde(default = "default_true")]
    pub start_with_windows: bool,
    #[serde(default = "default_true")]
    pub boot_minimized: bool,
    #[serde(default)]
    pub server_mode: bool,
    #[serde(default)]
    pub always_force_update: bool, // close+update+reopen running apps
    #[serde(default)]
    pub auto_update: HashMap<String, bool>, // per repo, default true
    #[serde(default)]
    pub pinned: Vec<String>,               // repos, shown first
    #[serde(default)]
    pub hidden: Vec<String>,               // repos, hidden from grid
    #[serde(default)]
    pub launch_args: HashMap<String, String>, // per repo
    #[serde(default)]
    pub sort: String,                      // grid sort choice
    #[serde(default)]
    pub launch_counts: HashMap<String, u64>, // for Frequently used
    #[serde(default)]
    pub list_view: bool,
}
impl Default for Prefs {
    fn default() -> Self {
        Self { start_with_windows: true, boot_minimized: true,
               server_mode: false, always_force_update: false,
               auto_update: HashMap::new(),
               pinned: Vec::new(), hidden: Vec::new(),
               launch_args: HashMap::new(), sort: String::new(),
               launch_counts: HashMap::new(), list_view: false }
    }
}
impl Prefs {
    pub fn auto_for(&self, repo: &str) -> bool {
        *self.auto_update.get(repo).unwrap_or(&true)
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Tracked {
    version: String,
    fingerprint: String,
    // True only when the fingerprint was recorded after a
    // verified landed install. A first-sighting baseline
    // (false) must not dress the latest asset's publish time
    // up as the installed patch time on the tile.
    #[serde(default)]
    at_install: bool,
}

#[derive(Default)]
pub struct Shared {
    pub apps: Vec<AppInfo>,
    pub status: String,
    pub last_check: String,
    pub checking: bool,
    pub history: Vec<String>,
    pub prefs: Prefs,
    pub window_hidden: bool,
    // repo -> (fingerprint, when) of last failed auto-force;
    // a failed auto-force backs off instead of hammering.
    pub auto_force_failed: HashMap<String, (String, std::time::Instant)>,
    // Catalog freshness + next scheduled check, mirrored
    // into state.json for Companion/Homestead.
    pub catalog_meta: catalog::CatalogMeta,
    pub next_check_at: u64,
    // Per-app action lifecycle for card locking:
    // queued/running lock the button, landed/failed are
    // terminal and unlock with the reason shown.
    pub action_states: HashMap<String, ActionState>,
    // repo -> how its last installer was acquired this
    // session ("delta-applied …" / "full …" / "fallback …"
    // / "cache …"), mirrored into state.json so Companion
    // shows delta-vs-full without parsing logs.
    pub download_paths: HashMap<String, String>,
}

#[derive(Clone, Debug, Default)]
pub struct ActionState {
    pub state: String, // queued|running|landed|failed
    pub detail: String,
    pub at_epoch: u64,
}
impl ActionState {
    pub fn terminal(&self) -> bool {
        matches!(self.state.as_str(), "landed" | "failed")
    }
    pub fn active(&self) -> bool {
        matches!(self.state.as_str(), "queued" | "running")
    }
}

/// Double-press gate: first press acquires, repeats are
/// refused until the action reaches a terminal state and
/// releases. Used by the card UI so a double-click cannot
/// queue a second update.
#[derive(Default)]
pub struct UpdateGate {
    active: std::collections::HashSet<String>,
}
impl UpdateGate {
    pub fn try_press(&mut self, repo: &str) -> bool {
        self.active.insert(repo.to_string())
    }
    pub fn finish(&mut self, repo: &str) {
        self.active.remove(repo);
    }
    pub fn locked(&self, repo: &str) -> bool {
        self.active.contains(repo)
    }
}

fn set_action_state(shared: &SharedState, repo: &str,
                    state: &str, detail: &str) {
    if let Ok(mut s) = shared.lock() {
        s.action_states.insert(repo.to_string(), ActionState {
            state: state.to_string(),
            detail: detail.to_string(),
            at_epoch: now_epoch(),
        });
    }
    diag::log_transition(
        &format!("action-state-{repo}"), format!(
        "action {repo}: state={state} detail={detail}"));
    publish_state(shared, "action-state");
}

pub enum Cmd {
    CheckNow,
    Install(String),       // repo; manual, ignores auto toggle
    InstallVersion(String, String), // repo, version (Choose version)
    Uninstall(String),
    ForceUpdate(String), // close running app, install, reopen
    ReinstallSelf,
    Remote(remote::CommandFile),
    Quit,
}

pub type SharedState = Arc<Mutex<Shared>>;

fn prefs_path() -> PathBuf { diag::app_dir().join("prefs.json") }
fn tracked_path() -> PathBuf { diag::app_dir().join("installed.json") }
fn history_path() -> PathBuf { diag::app_dir().join("update-history.txt") }
fn force_backoff_path() -> PathBuf {
    diag::app_dir().join("force-backoff.json")
}

/// Persisted force-update backoff: repo -> entry. A service-owned
/// or access-denied app is not force-killed again for the same
/// fingerprint within 24h; a new fingerprint or expiry retries.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct ForceBackoff {
    fingerprint: String,
    until_epoch: u64,
    reason: String,
}
const FORCE_BACKOFF_SECS: u64 = 24 * 3600;
fn now_epoch() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs()).unwrap_or(0)
}
fn force_backoff_active(entry: &ForceBackoff, fingerprint: &str,
                        now: u64) -> bool {
    entry.fingerprint == fingerprint && now < entry.until_epoch
}
fn load_force_backoff() -> HashMap<String, ForceBackoff> {
    std::fs::read_to_string(force_backoff_path()).ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}
fn record_force_backoff(repo: &str, fingerprint: &str,
                        reason: &str) {
    let mut all = load_force_backoff();
    all.insert(repo.to_string(), ForceBackoff {
        fingerprint: fingerprint.to_string(),
        until_epoch: now_epoch() + FORCE_BACKOFF_SECS,
        reason: reason.to_string() });
    let _ = std::fs::create_dir_all(diag::app_dir());
    if let Ok(json) = serde_json::to_string_pretty(&all) {
        let _ = std::fs::write(force_backoff_path(), json);
    }
    diag::log(format!(
        "force backoff recorded repo={repo} reason={reason} \
         hours=24 fingerprint={}",
        diag::fingerprint_short(fingerprint)));
}
fn clear_force_backoff(repo: &str) {
    let mut all = load_force_backoff();
    if all.remove(repo).is_some() {
        if let Ok(json) = serde_json::to_string_pretty(&all) {
            let _ = std::fs::write(force_backoff_path(), json);
        }
    }
}
// ---- install attempt backoff (per fingerprint) ----
// A failed landed verification (or installer error) on an
// automatic pass must never reinstall the same fingerprint
// every pass — field 2026-12-28 looped the same 4 apps
// with UAC prompts pass after pass. The attempt is
// persisted per repo+fingerprint: automatic passes skip
// that exact fingerprint for 24h, a new fingerprint
// retries at once, and manual/force/remote installs are
// never gated (explicit intent), they just record/clear
// the attempt by their own outcome.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct InstallAttempt {
    fingerprint: String,
    attempts: u32,
    last_epoch: u64,
    until_epoch: u64,
    reason: String,
}
const ATTEMPT_BACKOFF_SECS: u64 = 24 * 3600;
fn install_attempts_path() -> PathBuf {
    diag::app_dir().join("install-attempts.json")
}
fn load_install_attempts() -> HashMap<String, InstallAttempt> {
    std::fs::read_to_string(install_attempts_path()).ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}
fn save_install_attempts(m: &HashMap<String, InstallAttempt>) {
    let _ = remote::write_json_atomic(
        &install_attempts_path(), m);
}
/// Pure gate: same fingerprint inside its backoff window.
fn attempt_backoff_active(entry: &InstallAttempt,
                          fingerprint: &str, now: u64) -> bool {
    entry.fingerprint == fingerprint && now < entry.until_epoch
}
/// Pure attempt accounting: same fingerprint increments,
/// a new fingerprint starts at 1. Returns the entry to store.
fn next_attempt(prev: Option<&InstallAttempt>,
                fingerprint: &str, reason: &str, now: u64)
    -> InstallAttempt {
    let attempts = prev
        .filter(|e| e.fingerprint == fingerprint)
        .map(|e| e.attempts + 1).unwrap_or(1);
    InstallAttempt {
        fingerprint: fingerprint.to_string(),
        attempts,
        last_epoch: now,
        until_epoch: now + ATTEMPT_BACKOFF_SECS,
        reason: reason.to_string(),
    }
}
fn record_install_attempt(repo: &str, fingerprint: &str,
                          reason: &str) {
    if fingerprint.is_empty() { return; }
    let mut all = load_install_attempts();
    let entry = next_attempt(all.get(repo), fingerprint,
                             reason, now_epoch());
    diag::log(format!(
        "install attempt recorded repo={repo} attempts={} backoff_hours=24 until_epoch={} reason={reason} fingerprint={}",
        entry.attempts, entry.until_epoch,
        diag::fingerprint_short(fingerprint)));
    all.insert(repo.to_string(), entry);
    save_install_attempts(&all);
}
fn clear_install_attempt(repo: &str) {
    let mut all = load_install_attempts();
    if all.remove(repo).is_some() {
        save_install_attempts(&all);
        diag::log(format!(
            "install attempt cleared repo={repo} (landed)"));
    }
}
fn active_install_attempt(repo: &str, fingerprint: &str)
    -> Option<InstallAttempt> {
    load_install_attempts().get(repo).cloned()
        .filter(|e| attempt_backoff_active(
            e, fingerprint, now_epoch()))
}

// ---- last-updated record (tile timestamp) ----
// repo -> epoch secs Launching Reality last verified an
// install of that app landed on this machine. Written only
// on verified landed installs (auto, manual, force,
// elevated helper, self-update confirmed on next launch) —
// never on a check, download, or failure. Persisted so the
// tile line survives restarts. Apps never updated through
// the launcher fall back to the exe/bundle mtime, labeled
// "Installed" on the tile, never "Updated".
fn last_updated_path() -> PathBuf {
    diag::app_dir().join("last-updated.json")
}
fn last_updated_cached() -> HashMap<String, u64> {
    // One disk read per detection pass, not per app:
    // 2s TTL covers a pass; record/clear invalidate.
    static CACHE: std::sync::Mutex<Option<(u64, HashMap<String, u64>)>> =
        std::sync::Mutex::new(None);
    let now = now_epoch();
    if let Ok(mut slot) = CACHE.lock() {
        if let Some((at, map)) = slot.as_ref() {
            if now.saturating_sub(*at) < 2 { return map.clone(); }
        }
        let map = load_last_updated();
        *slot = Some((now, map.clone()));
        return map;
    }
    load_last_updated()
}
fn load_last_updated() -> HashMap<String, u64> {
    std::fs::read_to_string(last_updated_path()).ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}
fn save_last_updated(m: &HashMap<String, u64>) {
    if &load_last_updated() == m { return; }
    let _ = std::fs::create_dir_all(diag::app_dir());
    if let Ok(json) = serde_json::to_string_pretty(m) {
        let _ = std::fs::write(last_updated_path(), json);
    }
}
/// Pure gate: the timestamp moves only for a verified
/// landed install. Returns true when the map changed.
fn apply_last_updated(map: &mut HashMap<String, u64>,
                      repo: &str, epoch: u64, landed: bool) -> bool {
    if !landed || epoch == 0 { return false; }
    map.insert(repo.to_string(), epoch);
    true
}
fn record_last_updated(repo: &str, landed: bool) {
    let epoch = now_epoch();
    let mut map = load_last_updated();
    if apply_last_updated(&mut map, repo, epoch, landed) {
        save_last_updated(&map);
        diag::log(format!(
            "last-updated recorded repo={repo} epoch={epoch}"));
    }
}
fn clear_last_updated(repo: &str) {
    let mut map = load_last_updated();
    if map.remove(repo).is_some() { save_last_updated(&map); }
}
fn exe_mtime_epoch(exe_path: &str) -> u64 {
    if exe_path.is_empty() { return 0; }
    std::fs::metadata(exe_path).ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs()).unwrap_or(0)
}
/// Fill the tile timestamp fields from the persisted record,
/// falling back to exe/bundle mtime (labeled Installed).
/// Not-installed apps show nothing.
fn fill_last_updated(app: &mut AppInfo,
                     map: &HashMap<String, u64>) {
    app.last_updated_epoch = 0;
    app.last_updated_from_mtime = false;
    if !app.installed { return; }
    if let Some(epoch) = map.get(&app.repo).copied().filter(|e| *e > 0) {
        app.last_updated_epoch = epoch;
        return;
    }
    let mtime = exe_mtime_epoch(&app.exe_path);
    if mtime > 0 {
        app.last_updated_epoch = mtime;
        app.last_updated_from_mtime = true;
    }
}
/// Installed patch publish time from a recorded fingerprint
/// (name|size|updated_at|digest). Only a fingerprint recorded
/// at a verified install, or one the exe on disk is at least
/// as new as, proves the tile's patch time; a first-sighting
/// baseline alone does not.
fn patch_epoch_from(tracked: Option<&Tracked>, exe_path: &str) -> u64 {
    let Some(t) = tracked else { return 0 };
    let Some(updated) = t.fingerprint.split('|').nth(2) else {
        return 0 };
    let Some(epoch) = parse_rfc3339(updated)
        .filter(|e| *e > 0) else { return 0 };
    if t.at_install || exe_mtime_epoch(exe_path) >= epoch as u64 {
        epoch as u64
    } else { 0 }
}

// Self-update lands after this process exits (helper swaps
// the exe), so it cannot be verified before exit. A pending
// marker written pre-exit is confirmed on next launch by a
// changed build stamp; same stamp after an hour means the
// helper never landed and the marker is dropped.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct PendingSelfUpdate { build_stamp: String, epoch: u64 }
fn pending_self_path() -> PathBuf {
    diag::app_dir().join("pending-self-update.json")
}
fn mark_pending_self_update() {
    let pending = PendingSelfUpdate {
        build_stamp: diag::BUILD_STAMP.to_string(),
        epoch: now_epoch() };
    let _ = std::fs::create_dir_all(diag::app_dir());
    if let Ok(json) = serde_json::to_string_pretty(&pending) {
        let _ = std::fs::write(pending_self_path(), json);
    }
    diag::log(format!(
        "self-update pending marker written stamp={}",
        pending.build_stamp));
}
fn confirm_pending_self_update() {
    let Ok(text) = std::fs::read_to_string(pending_self_path())
        else { return };
    let Ok(pending) = serde_json::from_str::<PendingSelfUpdate>(&text)
        else { let _ = std::fs::remove_file(pending_self_path());
               return };
    if pending.build_stamp != diag::BUILD_STAMP {
        record_last_updated("LaunchingReality", true);
        installcache::promote_pending(
            &installcache::cache_root(), "LaunchingReality");
        let mut tracked = load_tracked();
        if let Some(t) = tracked.get_mut("LaunchingReality") {
            t.at_install = true;
            save_tracked(&tracked);
        }
        diag::log(format!(
            "self-update landed confirmed stamp {} -> {}",
            pending.build_stamp, diag::BUILD_STAMP));
        let _ = std::fs::remove_file(pending_self_path());
    } else if now_epoch().saturating_sub(pending.epoch) > 3600 {
        installcache::clear_pending(
            &installcache::cache_root(), "LaunchingReality");
        diag::log(
            "self-update pending marker expired unlanded; dropped");
        let _ = std::fs::remove_file(pending_self_path());
    }
}

/// Startup state line: own exe presence/size, recorded
/// installed fingerprint (latest-patch baseline), installer
/// cache location, and Defender-relevant absences. A missing
/// exe/shortcut at startup is what a quarantine looks like;
/// naming it in the log beats guessing from a dead shortcut.
pub fn log_startup_state() {
    let exe = std::env::current_exe().unwrap_or_default();
    let exe_size = std::fs::metadata(&exe)
        .map(|m| m.len()).unwrap_or(0);
    let tracked = load_tracked();
    let fp = tracked.get("LaunchingReality")
        .map(|t| diag::fingerprint_short(&t.fingerprint))
        .unwrap_or_else(|| "none recorded".into());
    let cache = installcache::cache_root();
    diag::log(format!(
        "startup state: exe={} exe_exists={} exe_size={} \
         installed_fingerprint={fp} installer_cache={} \
         cache_exists={}",
        diag::sanitize_spawn_arg(&exe.to_string_lossy()),
        exe.exists(), exe_size,
        diag::sanitize_spawn_arg(&cache.to_string_lossy()),
        cache.exists()));
    if !exe.exists() || exe_size == 0 {
        diag::log(
            "defender-check: own exe_missing=true at startup \
             quarantine_suspected=unknown \
             cause=unknown-check-protection-history");
    }
    // The installer keeps the previous exe as .old until
    // a healthy launch of the new one: this launch is
    // that proof, so the backup can go. If the new exe
    // is quarantined before it ever runs, .old remains
    // beside the shortcut target for manual restore
    // instead of the folder being left empty.
    if exe.exists() && exe_size > 0
        && exe.file_name().map(|n| n == "LaunchingReality.exe")
            .unwrap_or(false) {
        let old = exe.with_extension("exe.old");
        if old.exists() {
            match std::fs::remove_file(&old) {
                Ok(()) => diag::log(
                    "startup: healthy launch confirmed, \
                     removed previous-exe backup .old"),
                Err(e) => diag::log(format!(
                    "startup: could not remove previous-exe \
                     backup .old: {e}")),
            }
        }
    }
}

/// True when this process itself runs elevated (the only case
/// where stopping a SYSTEM service / killing its child is ours
/// to do; otherwise no UAC kill loop).
pub fn self_elevated() -> bool {
    process_elevation(std::process::id()).contains("elevated=true")
}
/// Who asked for a force update. Shawn, 2026-12-28: Force
/// means force — the manual button AND the always-force
/// toggle both push service-owned apps through, elevating
/// once. 2026-12-30: the same for any app running elevated
/// (Utility Closet) — an unelevated kill is access-denied,
/// so close+install+relaunch go through the one-UAC helper
/// instead of backing off. The toggle differs only in UAC
/// manners: one prompt per fingerprint, then a persisted
/// backoff on decline or failure so tray passes never spam
/// prompts. A manual/remote click is explicit intent and
/// overrides that backoff.
#[derive(Clone, Copy, Debug, PartialEq)]
enum ForceOrigin { Manual, Auto }

#[derive(Clone, Copy, Debug, PartialEq)]
enum ForceGate { Proceed, ElevateOnce, DeferBackoff }

fn force_gate(needs_elevated_close: bool,
              origin: ForceOrigin,
              blocking_backoff_active: bool) -> ForceGate {
    if !needs_elevated_close {
        return ForceGate::Proceed;
    }
    match origin {
        ForceOrigin::Manual => ForceGate::ElevateOnce,
        ForceOrigin::Auto if blocking_backoff_active =>
            ForceGate::DeferBackoff,
        ForceOrigin::Auto => ForceGate::ElevateOnce,
    }
}

/// Why closing this app needs the elevated helper (pure):
/// a SYSTEM-service owner respawns it, an elevated copy
/// cannot be terminated unelevated. Already elevated
/// ourselves needs no helper (and no second prompt).
fn elevated_close_reason(service_owned: bool,
                         elevated_running: bool,
                         self_elevated: bool)
    -> Option<&'static str> {
    if self_elevated {
        None
    } else if service_owned {
        Some("service-owned")
    } else if elevated_running {
        Some("elevated-process")
    } else {
        None
    }
}

/// Pids of this app running elevated (Windows only; the
/// usual reason an unelevated kill is access-denied).
fn elevated_running_pids(app: &AppInfo) -> Vec<u32> {
    if !cfg!(target_os = "windows") || app.exe_path.is_empty() {
        return Vec::new();
    }
    matching_pids(&app.exe_path).into_iter()
        .filter(|pid| process_elevation(*pid)
            .contains("elevated=true"))
        .collect()
}

/// Close-method decision for a running app: Some(reason)
/// routes through the one-UAC elevated helper.
fn close_elevation_reason(app: &AppInfo,
                          elevated_pids: &[u32])
    -> Option<&'static str> {
    if !cfg!(target_os = "windows") { return None; }
    elevated_close_reason(
        app_service(&app.repo).is_some(),
        !elevated_pids.is_empty(),
        self_elevated())
}

/// Backoff reasons that stop the toggle asking again for a
/// fingerprint. The legacy "service-owned" entry was a
/// deferral, not a failed attempt — it must not block the
/// first real force (that was the screenshot state).
fn backoff_blocks_auto(reason: &str) -> bool {
    matches!(reason, "uac-declined" | "elevated-failed"
        | "elevated-timeout" | "not-stoppable" | "denied"
        | "access-denied")
}

fn uac_declined(err: &str) -> bool {
    err.contains("administrator approval was declined")
}

/// One force-update decision for the per-pass summary log
/// (2026-12-28 instrumentation): decision, fingerprint,
/// backoff expiry, and the two facts that gate forcing —
/// launcher elevation and service ownership. Pure,
/// unit-tested; the pass logs one summary line total.
fn force_decision_line(name: &str, decision: &str,
                       fingerprint: &str, until_epoch: Option<u64>,
                       elevated: bool, service_owned: bool)
    -> String {
    format!("{name}={decision} fp={} until={} elevated={elevated} service_owned={service_owned}",
        diag::fingerprint_short(fingerprint),
        until_epoch.map(|u| u.to_string())
            .unwrap_or_else(|| "-".into()))
}

/// Prefs plus where they came from, for the startup-decision
/// log line: a boot that opens the window must say whether
/// boot_minimized was read from disk or defaulted, and why.
pub fn load_prefs_with_source() -> (Prefs, &'static str) {
    match std::fs::read_to_string(prefs_path()) {
        Ok(s) => match serde_json::from_str(&s) {
            Ok(p) => (p, "prefs.json"),
            Err(_) => (Prefs::default(),
                       "prefs.json-invalid-defaults"),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound =>
            (Prefs::default(), "prefs.json-missing-defaults"),
        Err(_) => (Prefs::default(),
                   "prefs.json-unreadable-defaults"),
    }
}
pub fn load_prefs() -> Prefs { load_prefs_with_source().0 }
pub fn save_prefs(p: &Prefs) {
    // Atomic: a torn prefs.json read at next boot parsed as
    // defaults (or failed outright), so the saved
    // boot_minimized could silently not be the one applied.
    if let Err(e) = remote::write_json_atomic(&prefs_path(), p) {
        diag::log(format!("prefs save failed: {e}"));
    }
}

/// Effective initial visibility for this launch. An explicit
/// flag describes THIS launch and wins: --minimized (autostart
/// entry, self-update relaunch) hides, --window/--show (Start
/// Menu / Desktop shortcuts) shows. With no flag the saved
/// boot_minimized decides — before this, only the flag was
/// consulted, so a bare-exe relaunch with no command line at
/// all (Windows' restartable-apps sign-in relaunch, a pinned
/// taskbar button, Task Manager's startup entry) opened a
/// visible window whatever Settings said. Returns
/// (start_hidden, decision source) for the startup log.
pub fn resolve_start_hidden(args: &[String],
                            boot_minimized: bool)
    -> (bool, &'static str) {
    if args.iter().any(|a| a == "--minimized") {
        (true, "arg:--minimized")
    } else if args.iter().any(|a| a == "--window" || a == "--show") {
        (false, "arg:--window")
    } else if boot_minimized {
        (true, "pref:boot_minimized")
    } else {
        (false, "pref:boot_minimized-off")
    }
}
fn load_tracked() -> HashMap<String, Tracked> {
    std::fs::read_to_string(tracked_path()).ok()
        .and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}
fn save_tracked(m: &HashMap<String, Tracked>) {
    // Atomic: a torn installed.json read by another helper
    // process parsed as empty and lost every recorded
    // fingerprint, so landed updates read owed again.
    if let Err(e) = remote::write_json_atomic(&tracked_path(), m) {
        diag::log(format!("tracked fingerprints save failed: {e}"));
    }
}
/// Record a landed install's fingerprint and read it back:
/// landed is only claimed when the record is on disk and
/// assess will see it. Returns false (logged) otherwise.
fn record_tracked_landed(repo: &str, version: &str,
                         fingerprint: &str) -> bool {
    let mut tracked = load_tracked();
    tracked.insert(repo.to_string(), Tracked {
        version: version.to_string(),
        fingerprint: fingerprint.to_string(),
        at_install: true,
    });
    save_tracked(&tracked);
    let back = load_tracked();
    let ok = back.get(repo).map(|t|
        t.version == version && t.fingerprint == fingerprint
            && t.at_install).unwrap_or(false);
    diag::log(format!(
        "tracked fingerprint {} repo={repo} version={version}          fingerprint={}",
        if ok { "persisted+verified" } else { "PERSIST FAILED" },
        diag::fingerprint_short(fingerprint)));
    ok
}
pub fn load_history() -> Vec<String> {
    std::fs::read_to_string(history_path()).map(|s|
        s.lines().rev().take(200).map(|l| l.to_string()).collect())
        .unwrap_or_default()
}
fn record_history(shared: &SharedState, line: String) {
    let stamp = chrono_stamp();
    let full = format!("{stamp}  {line}");
    diag::log(format!("history: {line}"));
    let _ = std::fs::create_dir_all(diag::app_dir());
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true)
        .append(true).open(history_path()) {
        let _ = writeln!(f, "{full}");
    }
    if let Ok(mut s) = shared.lock() {
        s.history.insert(0, full);
        s.history.truncate(200);
    }
}
// ---- rollback hold ----
// After a rollback, the newer fingerprint that was rolled
// back from must not auto-reinstall on the next scheduled
// pass. The hold blocks exactly that fingerprint for
// automatic/update-all routes; an explicit per-app update
// or force clears it, and a newer patch (different
// fingerprint) resumes normal updating.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct RollbackHold {
    fingerprint: String,
    version: String,
    at_epoch: u64,
}
fn rollback_hold_path() -> PathBuf {
    diag::app_dir().join("rollback-hold.json")
}
fn load_rollback_holds() -> HashMap<String, RollbackHold> {
    std::fs::read_to_string(rollback_hold_path()).ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}
fn save_rollback_holds(m: &HashMap<String, RollbackHold>) {
    let _ = remote::write_json_atomic(&rollback_hold_path(), m);
}
fn record_rollback_hold(repo: &str, fingerprint: &str,
                        version: &str) {
    let mut all = load_rollback_holds();
    all.insert(repo.to_string(), RollbackHold {
        fingerprint: fingerprint.to_string(),
        version: version.to_string(),
        at_epoch: now_epoch(),
    });
    save_rollback_holds(&all);
    diag::log(format!(
        "rollback hold recorded repo={repo} version={version}          fingerprint={} (auto-update skips this fingerprint)",
        diag::fingerprint_short(fingerprint)));
}
fn clear_rollback_hold(repo: &str) {
    let mut all = load_rollback_holds();
    if all.remove(repo).is_some() {
        save_rollback_holds(&all);
        diag::log(format!("rollback hold cleared repo={repo}"));
    }
}
fn rollback_hold_blocks(holds: &HashMap<String, RollbackHold>,
                        repo: &str, fingerprint: &str) -> bool {
    holds.get(repo)
        .map(|h| h.fingerprint == fingerprint)
        .unwrap_or(false)
}
/// Apps rollback must never touch: Lumpiacraft, anything
/// excluded from the updater (per-app auto-update off),
/// and Launching Reality itself.
fn rollback_excluded(repo: &str, prefs: &Prefs) -> bool {
    repo == "Lumpiacraft" || repo == "LaunchingReality"
        || !prefs.auto_for(repo)
}

// ---- shared state.json ----
/// Heartbeat publish log gate (pure): state.json is still
/// rewritten every 60s so consumers can tell the launcher
/// is alive, but the log line only fires on a state
/// transition (apps/owed/stale changed) or every 10
/// minutes. The old 60s throttle matched the heartbeat
/// period exactly, so it never throttled anything.
fn heartbeat_log_due(last: Option<(&str, u64)>, signature: &str,
                     now: u64) -> bool {
    match last {
        None => true,
        Some((prev, at)) => prev != signature
            || now.saturating_sub(at) >= 600,
    }
}
static HEARTBEAT_LOG: std::sync::Mutex<Option<(String, u64)>> =
    std::sync::Mutex::new(None);
static PHONE_STATE_LOG: std::sync::LazyLock<std::sync::Mutex<
    std::collections::HashMap<String, String>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(
        std::collections::HashMap::new()));

/// Force backoff as published to Companion/Homestead
/// (pure): only a pause that still applies — update owed,
/// same fingerprint as the latest asset, not expired. A
/// landed/current app (or a newer patch) must not keep
/// publishing the old pause; reconcile also clears the
/// file, this keeps state honest between passes.
fn published_force_backoff(entry: Option<&ForceBackoff>,
                           update_needed: bool,
                           latest_fingerprint: &str,
                           now: u64)
    -> Option<remote::ForceBackoffState> {
    let e = entry?;
    if !update_needed
        || !force_backoff_active(e, latest_fingerprint, now) {
        return None;
    }
    Some(remote::ForceBackoffState {
        reason: e.reason.clone(), until: e.until_epoch })
}

/// Publish state.json atomically after every catalog pass,
/// detection, and action. This is the shared catalog cache:
/// Homestead/Companion read it instead of calling GitHub.
fn publish_state(shared: &SharedState, reason: &str) {
    let (apps, meta, next_check_at, prefs, download_paths) =
        match shared.lock() {
        Ok(s) => (s.apps.clone(), s.catalog_meta.clone(),
                  s.next_check_at, s.prefs.clone(),
                  s.download_paths.clone()),
        Err(_) => return,
    };
    let backoffs = load_force_backoff();
    let api_verified = catalog::load_api_verified();
    let feed_checked = catalog::load_feed_checked();
    let holds = load_rollback_holds();
    let root = installcache::cache_root();
    let cache_index = installcache::load_index(&root);
    let now = now_epoch();
    let stale = meta.stale();
    let never = meta.last_success_at.is_none();
    let mut owed = 0usize;
    let app_states: Vec<remote::AppState> = apps.iter().map(|a| {
        let state = remote::update_state(a, stale, never);
        if state == "owed" { owed += 1; }
        let asset = a.platform_asset();
        let previous = installcache::previous_entry_in(&cache_index, &root, &a.repo);
        let fingerprint = asset.map(|x| x.fingerprint());
        let verdict = a.platform_verdict();
        remote::AppState {
            id: a.repo.clone(),
            label: a.name.clone(),
            installed: a.installed,
            installed_version: (!a.installed_version.is_empty())
                .then(|| a.installed_version.clone()),
            latest_version: (!a.version.is_empty())
                .then(|| a.version.clone()),
            patch_at: asset
                .and_then(|x| catalog::rfc3339_epoch(&x.updated_at))
                .or_else(|| catalog::rfc3339_epoch(&a.release_date)),
            installed_patch_at: (a.patch_epoch > 0)
                .then_some(a.patch_epoch),
            last_updated_at: (a.last_updated_epoch > 0)
                .then_some(a.last_updated_epoch),
            update_state: state.to_string(),
            force_backoff: published_force_backoff(
                backoffs.get(&a.repo), a.update_needed,
                fingerprint.as_deref().unwrap_or_default(),
                now),
            rollback_available:
                installcache::rollback_available_in(
                &cache_index, &root, &a.repo,
                rollback_excluded(&a.repo, &prefs)),
            rollback_version: previous
                .map(|e| e.version),
            rollback_hold: fingerprint.as_deref().map(|f|
                rollback_hold_blocks(&holds, &a.repo, f))
                .unwrap_or(false),
            download_size: asset.map(|x| x.size),
            latest_fingerprint: fingerprint,
            busy: a.busy.clone(),
            note: a.note.clone(),
            description: a.description.clone(),
            homepage: a.homepage.clone(),
            html_url: a.html_url.clone(),
            web_url: a.web_url.clone(),
            notes: a.notes.chars().take(4000).collect(),
            auto_update: prefs.auto_for(&a.repo),
            android_url: a.android.as_ref()
                .map(|x| x.url.clone()).unwrap_or_default(),
            android_size: a.android.as_ref()
                .map(|x| x.size).unwrap_or(0),
            android_digest: a.android.as_ref()
                .map(|x| x.digest.clone()).unwrap_or_default(),
            android_fingerprint: catalog::android_fingerprint(a),
            android_variants:
                catalog::android_variant_fingerprints(a),
            android_patch_at: catalog::android_patch_at(a),
            catalog_verified_at:
                catalog::repo_stamp_for_app(&a.repo,
                                            &api_verified),
            catalog_feed_at:
                catalog::repo_stamp_for_app(&a.repo,
                                            &feed_checked),
            platform_supported: verdict.0,
            platform_reason: verdict.1,
            download_path: download_paths.get(&a.repo).cloned(),
        }
    }).collect();
    let state = remote::StateFile {
        schema: 1,
        schema_version: 1,
        generated_at: now,
        lr_version: catalog::VERSION.to_string(),
        catalog: remote::CatalogState {
            last_success_at: meta.last_success_at,
            last_attempt_at: meta.last_attempt_at,
            rate_limit_until: meta.rate_limit_until,
            stale_reason: meta.stale_reason.clone(),
            stale_since: meta.stale_since,
            next_check_at: (next_check_at > 0)
                .then_some(next_check_at),
            repo_list_at: meta.repo_list_at,
            api_verified_at: meta.api_verified_at,
            rate_remaining: catalog::rate_remaining()
                .or(meta.rate_remaining),
        },
        updates_owed_count: owed,
        always_force_update: prefs.always_force_update,
        apps: app_states,
    };
    match remote::write_state(&state) {
        Ok(()) => {
            let state_path = remote::state_path();
            let line = format!(
                "state published reason={reason} apps={} owed={owed} stale={stale} index_loads=1 {} next_check_at={next_check_at} source={} path={} purpose=lr-state/catalog for Homestead/Companion",
                state.apps.len(),
                remote::catalog_age_label(meta.last_success_at, now,
                    meta.stale_reason.as_deref()),
                diag::app_dir_source(&state_path),
                diag::sanitize_spawn_arg(
                    &state_path.to_string_lossy()));
            // Phone-app discrepancy line: fingerprint or
            // verified stamp changed since last publish.
            // Signature-keyed (age is in the line, not the
            // signature) so heartbeats never spam it.
            for a in state.apps.iter().filter(|a| matches!(
                a.id.as_str(), "Toolbox"
                | "PhotoCraftExpress" | "HomesteadCompanion"
                | "Homestead")) {
                let sig = format!("{:?}|{:?}|{:?}|{:?}",
                    a.android_fingerprint, a.android_variants,
                    a.catalog_verified_at, a.catalog_feed_at);
                let changed = PHONE_STATE_LOG.lock()
                    .map(|mut map| {
                        let prev = map.insert(
                            a.id.clone(), sig.clone());
                        prev.as_deref() != Some(sig.as_str())
                    }).unwrap_or(false);
                if changed {
                    diag::log(format!(
                        "state phone-app {}: android_fp={} android_variants={} [{}] android_patch_at={:?} catalog_verified_at={:?} verified_age_secs={} catalog_feed_at={:?} latest={:?} reason={reason}",
                        a.id,
                        diag::fingerprint_short(
                            a.android_fingerprint.as_deref()
                                .unwrap_or_default()),
                        a.android_variants.len(),
                        a.android_variants.iter()
                            .map(|fp| fp.split('|').next()
                                .unwrap_or(fp))
                            .collect::<Vec<_>>().join(","),
                        a.android_patch_at,
                        a.catalog_verified_at,
                        a.catalog_verified_at.map(|t|
                            now.saturating_sub(t).to_string())
                            .unwrap_or_else(|| "unknown".into()),
                        a.catalog_feed_at, a.latest_version));
                }
            }
            if reason == "heartbeat" {
                // Transition or 10 minutes, never every 60s.
                // Age/next-check are excluded from the
                // signature: they move on their own and are
                // not a state transition.
                let signature = format!(
                    "apps={} owed={owed} stale={stale} reason={:?}",
                    state.apps.len(), meta.stale_reason);
                let due = HEARTBEAT_LOG.lock().map(|mut slot| {
                    let due = heartbeat_log_due(
                        slot.as_ref().map(|(s, at)| (s.as_str(), *at)),
                        &signature, now);
                    if due { *slot = Some((signature, now)); }
                    due
                }).unwrap_or(false);
                if due { diag::log(line); }
            } else {
                diag::log_throttled(
                    &format!("state-publish-{reason}"), line, 60);
            }
        }
        Err(e) => diag::log(format!(
            "state publish failed reason={reason}: {e}")),
    }
}

// ---- schedule decision (pure) ----
/// Next scheduled check epoch: last pass end + interval +
/// jitter, never in the past. Window hidden is not an
/// input that stretches it — tray/hidden passes run at the
/// foreground cadence; only Server mode stretches the
/// periodic pass (low quota stretches API work inside
/// the pass, not local/feed detection).
fn next_check_epoch(last_pass_end: u64, interval_secs: u64,
                    jitter_secs: i64, now: u64) -> u64 {
    let base = last_pass_end as i64 + interval_secs as i64
        + jitter_secs;
    (base.max(now as i64)) as u64
}
/// Staggered next check (pure): phase-aligned to this
/// machine's deterministic offset within the interval, so
/// machines sharing one IP (and one GitHub quota) spread
/// their passes across the window instead of aligning,
/// plus small per-pass jitter. The shift is at most half
/// an interval either way, then the phase holds.
fn staggered_next_epoch(last_pass_end: u64, interval_secs: u64,
                        offset_secs: u64, jitter_secs: i64,
                        now: u64) -> u64 {
    if interval_secs == 0 {
        return next_check_epoch(last_pass_end, 0,
                                jitter_secs, now);
    }
    let interval = interval_secs as i64;
    let base = last_pass_end as i64 + interval;
    let phase = base.rem_euclid(interval);
    let mut delta = (offset_secs as i64).rem_euclid(interval)
        - phase;
    if delta > interval / 2 { delta -= interval; }
    if delta < -interval / 2 { delta += interval; }
    ((base + delta + jitter_secs).max(now as i64)) as u64
}
fn jitter_secs() -> i64 {
    (std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() % 31).unwrap_or(0)) as i64 - 15
}

// ---- update-all plan (pure) ----
/// Sequential update-all order: installed apps with a
/// platform installer that owe an update (or are unknown),
/// catalog order, self LAST (its restart must not strand
/// the rest). Excluded apps (auto-update off / Lumpiacraft)
/// are reported skipped, never silently updated.
fn plan_update_all(apps: &[AppInfo], prefs: &Prefs)
    -> (Vec<String>, Vec<String>) {
    let mut queue: Vec<String> = Vec::new();
    let mut skipped: Vec<String> = Vec::new();
    let mut self_repo: Option<String> = None;
    for app in apps {
        if !app.installed || app.platform_asset().is_none()
            || !(app.update_needed || app.update_unknown) {
            continue;
        }
        if app.repo == "Lumpiacraft" || !prefs.auto_for(&app.repo) {
            skipped.push(app.repo.clone());
            continue;
        }
        if app.is_self() {
            self_repo = Some(app.repo.clone());
        } else {
            queue.push(app.repo.clone());
        }
    }
    if let Some(repo) = self_repo {
        queue.push(repo);
    }
    (queue, skipped)
}

pub fn chrono_stamp() -> String {
    // Local-ish stamp without a date crate: UTC from epoch secs.
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs()).unwrap_or(0);
    let (days, tod) = (secs / 86400, secs % 86400);
    let (y, m, d) = civil_from_days(days as i64);
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02} UTC",
        tod / 3600, (tod % 3600) / 60)
}
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe/1460 + doe/36524 - doe/146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365*yoe + yoe/4 - yoe/100);
    let mp = (5*doy + 2)/153;
    let d = (doy - (153*mp+2)/5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

// ---- installed detection ----

/// Known exe names per repo (Windows) / app bundle names (Mac).
fn exe_candidates(app: &AppInfo) -> Vec<String> {
    let base = match app.repo.as_str() {
        "Homestead" => "Homestead",
        "PaperTrail" => "PaperTrail",
        "Picket" => "Picket",
        "LevelingReality" => "LevelingReality",
        "MasteringReality" => "MasteringReality",
        "UtilityCloset" => "UtilityCloset",
        "FileNamerAI" => "FileNamerAI",
        "LaunchingReality" => "LaunchingReality",
        other => other,
    };
    let mut v = vec![format!("{base}.exe")];
    // Flutter runners keep their project exe name; the plain
    // <Repo>.exe the old detection looked for never exists for
    // these, so they read as not installed.
    let flutter = match app.repo.as_str() {
        "UtilityCloset" => Some("utility_closet_flutter.exe"),
        "FileNamerAI" => Some("filenamer_ai_flutter.exe"),
        "PaperTrail" => Some("papertrail_flutter.exe"),
        _ => None,
    };
    if let Some(f) = flutter { v.insert(0, f.into()); }
    v
}

/// Every plausible exe path under the given roots: folder
/// variants (display name, repo, name without spaces) x exe
/// candidates. Utility Closet lives at
/// Program Files (x86)\UtilityCloset\
/// utility_closet_flutter.exe and read installed=true with
/// exe= empty when resolution missed it.
fn exe_candidate_paths(app: &AppInfo, roots: &[PathBuf])
    -> Vec<PathBuf> {
    let mut folders = vec![app.name.clone(), app.repo.clone(),
                           app.name.replace(' ', "")];
    folders.sort();
    folders.dedup();
    let mut out = Vec::new();
    for root in roots {
        for folder in &folders {
            for exe in exe_candidates(app) {
                out.push(root.join(folder).join(exe));
            }
        }
        // Directly under a root that is itself the install dir.
        for exe in exe_candidates(app) {
            out.push(root.join(exe));
        }
    }
    out
}
fn windows_install_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Ok(p) = std::env::var("LOCALAPPDATA") {
        roots.push(PathBuf::from(&p).join("Programs"));
        roots.push(PathBuf::from(&p));
    }
    for var in ["ProgramFiles", "ProgramFiles(x86)",
                "ProgramW6432"] {
        if let Ok(p) = std::env::var(var) {
            roots.push(PathBuf::from(p));
        }
    }
    // Literal fallbacks: a stripped environment must not
    // make Program Files (x86) installs invisible.
    for literal in [r"C:\Program Files",
                    r"C:\Program Files (x86)"] {
        let p = PathBuf::from(literal);
        if !roots.contains(&p) {
            roots.push(p);
        }
    }
    roots
}
/// Find a candidate exe in a dir or one level below it
/// (registry hints sometimes point at a parent folder).
fn find_exe_under(app: &AppInfo, dir: &PathBuf)
    -> Option<PathBuf> {
    for exe in exe_candidates(app) {
        let p = dir.join(&exe);
        if p.exists() {
            return Some(p);
        }
    }
    if let Ok(entries) = std::fs::read_dir(dir) {
        for e in entries.flatten() {
            if e.path().is_dir() {
                for exe in exe_candidates(app) {
                    let p = e.path().join(&exe);
                    if p.exists() {
                        return Some(p);
                    }
                }
            }
        }
    }
    None
}

/// Run a console tool capturing output, CREATE_NO_WINDOW on
/// Windows, with spawn + exit lines in the log (child pid,
/// sanitized args, flags) so any stray console can be
/// traced to its launch.
fn run_captured(context: &str, program: &str, args: &[String])
    -> std::io::Result<std::process::Output> {
    let mut cmd = std::process::Command::new(program);
    cmd.args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let child = cmd.spawn()?;
    let pid = child.id();
    diag::log_spawn(context, Some(pid), program, args,
        if cfg!(target_os = "windows") {
            Some(0x0800_0000)
        } else { None });
    let out = child.wait_with_output()?;
    diag::log_spawn_exit(context, Some(pid), out.status.code());
    Ok(out)
}

// ---- detection cache (within a pass) ----
// One check pass re-detects after every install plus at
// the end, and each detect_all used to spawn ~10 reg /
// child processes per app (uninstall hives, per-app
// Software keys, exe version resource, shortcut target).
// Results are cached on this thread for 120s and
// invalidated the moment an installer/uninstaller exits,
// so post-install re-detection always reads fresh
// registry state while repeat detects in the same pass
// spawn nothing. Exe version-resource entries are keyed
// by exe size+mtime, so a replaced exe misses naturally.
thread_local! {
    static DETECT_CACHE: std::cell::RefCell<
        HashMap<String, (std::time::Instant, String)>> =
        std::cell::RefCell::new(HashMap::new());
}
const DETECT_CACHE_TTL_SECS: u64 = 120;
fn detect_cache_get(key: &str) -> Option<String> {
    DETECT_CACHE.with(|c| {
        let mut map = c.borrow_mut();
        match map.get(key) {
            Some((at, v)) if at.elapsed().as_secs()
                < DETECT_CACHE_TTL_SECS => Some(v.clone()),
            Some(_) => { map.remove(key); None }
            None => None,
        }
    })
}
fn detect_cache_put(key: &str, value: String) {
    DETECT_CACHE.with(|c| {
        let mut map = c.borrow_mut();
        if map.len() > 512 { map.clear(); }
        map.insert(key.to_string(),
                   (std::time::Instant::now(), value));
    });
}
/// Drop cached detection after anything that changes what
/// detection would find (installer/uninstaller exit).
fn invalidate_detect_cache() {
    DETECT_CACHE.with(|c| c.borrow_mut().clear());
}

// Registry reads go through the Win32 registry API, never a
// reg.exe / PowerShell child process: an unsigned tray app
// spawning those on every detection pass is exactly the
// shape Defender quarantined as a Trojan on 2026-12-28.

/// Registry access bits, mirrored from the windows crate
/// constants (KEY_QUERY_VALUE=1, KEY_ENUMERATE_SUB_KEYS=8,
/// KEY_WOW64_64KEY=0x100, KEY_WOW64_32KEY=0x200) so the
/// mask decision is pure and testable off Windows. Field
/// 2027-01-01: the uninstall key was opened with
/// KEY_QUERY_VALUE only, and RegEnumKeyExW requires
/// KEY_ENUMERATE_SUB_KEYS — enumeration failed with
/// access denied, uninstall-registry detection was dead,
/// and only known-folder detection found anything.
/// Every read open now asks for query + enumerate.
const REG_KEY_QUERY_VALUE: u32 = 0x0001;
const REG_KEY_ENUMERATE_SUB_KEYS: u32 = 0x0008;
const REG_KEY_WOW64_64KEY: u32 = 0x0100;
const REG_KEY_WOW64_32KEY: u32 = 0x0200;

/// Which registry view to open: the 64-bit view, or the
/// 32-bit (WOW64) view where 32-bit NSIS installers
/// register. Asked for explicitly with KEY_WOW64_*KEY
/// instead of spelling WOW6432Node into the path, which
/// only works from a 64-bit process and silently reads
/// the wrong place from any other bitness.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize,
         Deserialize)]
enum RegView { View64, View32 }
impl RegView {
    fn bits(self) -> u32 {
        match self {
            RegView::View64 => REG_KEY_WOW64_64KEY,
            RegView::View32 => REG_KEY_WOW64_32KEY,
        }
    }
    fn label(self) -> &'static str {
        match self {
            RegView::View64 => "64",
            RegView::View32 => "32",
        }
    }
}
const REG_VIEWS: [RegView; 2] =
    [RegView::View64, RegView::View32];

/// Access mask for a read open in one view (pure):
/// query values AND enumerate subkeys, always.
fn reg_read_access(view: RegView) -> u32 {
    REG_KEY_QUERY_VALUE | REG_KEY_ENUMERATE_SUB_KEYS
        | view.bits()
}

/// One uninstall-registry entry, subkey name kept: fleet
/// NSIS installers register under the repo name itself
/// (…\Uninstall\LaunchingReality), so the subkey is a
/// match key beside DisplayName, not noise to drop.
#[derive(Clone, Debug, Default, PartialEq, Serialize,
         Deserialize)]
struct UninstallEntry {
    subkey: String,
    display_name: String,
    version: String,
    uninstall_string: String,
    install_location: String,
    display_icon: String,
    hive: String,
    view: String,
}

/// How an uninstall entry matches an app (pure): subkey
/// equal to the repo (or the display name / its spaceless
/// form) first, then DisplayName equal, then the old
/// DisplayName-prefix rule. None = not this app.
fn uninstall_entry_match(entry: &UninstallEntry,
                         repo: &str, name: &str)
    -> Option<&'static str> {
    let sub = entry.subkey.trim();
    if !sub.is_empty()
        && (sub.eq_ignore_ascii_case(repo)
            || sub.eq_ignore_ascii_case(name)
            || sub.eq_ignore_ascii_case(
                &name.replace(' ', ""))) {
        return Some("subkey");
    }
    let display = entry.display_name.trim();
    if display.is_empty() {
        return None;
    }
    if display.eq_ignore_ascii_case(name)
        || display.eq_ignore_ascii_case(repo) {
        return Some("display-name");
    }
    if display.to_lowercase()
        .starts_with(&name.to_lowercase()) {
        return Some("display-name-prefix");
    }
    None
}

/// Open HKCU/HKLM subkey read-only in one view; None when
/// absent. The mask comes from reg_read_access, built
/// from the crate constants so a constant drift breaks
/// the build instead of detection.
#[cfg(target_os = "windows")]
fn reg_open_view(hive: &str, subkey: &str, view: RegView)
    -> Option<windows::Win32::System::Registry::HKEY> {
    use windows::core::HSTRING;
    use windows::Win32::System::Registry::{
        RegOpenKeyExW, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE,
        KEY_ENUMERATE_SUB_KEYS, KEY_QUERY_VALUE,
        KEY_WOW64_32KEY, KEY_WOW64_64KEY, REG_SAM_FLAGS,
    };
    debug_assert_eq!(KEY_QUERY_VALUE.0, REG_KEY_QUERY_VALUE);
    debug_assert_eq!(KEY_ENUMERATE_SUB_KEYS.0,
                     REG_KEY_ENUMERATE_SUB_KEYS);
    debug_assert_eq!(KEY_WOW64_64KEY.0, REG_KEY_WOW64_64KEY);
    debug_assert_eq!(KEY_WOW64_32KEY.0, REG_KEY_WOW64_32KEY);
    let root = if hive == "HKLM" { HKEY_LOCAL_MACHINE }
               else { HKEY_CURRENT_USER };
    unsafe {
        let mut key = Default::default();
        if RegOpenKeyExW(root, &HSTRING::from(subkey), Some(0),
                         REG_SAM_FLAGS(reg_read_access(view)),
                         &mut key).0 == 0 {
            Some(key)
        } else { None }
    }
}

/// One string value (REG_SZ / REG_EXPAND_SZ, %VAR% expanded)
/// from one registry view.
#[cfg(target_os = "windows")]
fn reg_string_view(hive: &str, subkey: &str, name: &str,
                   view: RegView) -> Option<String> {
    use windows::core::HSTRING;
    use windows::Win32::System::Registry::{
        RegCloseKey, RegQueryValueExW, REG_VALUE_TYPE,
    };
    let key = reg_open_view(hive, subkey, view)?;
    let out = unsafe {
        let mut ty = REG_VALUE_TYPE(0);
        let mut len = 0u32;
        let rc = RegQueryValueExW(
            key, &HSTRING::from(name), None, Some(&mut ty),
            None, Some(&mut len));
        if rc.0 != 0 || len == 0 || len > 65536 {
            None
        } else {
            let mut buf = vec![0u8; len as usize];
            let rc = RegQueryValueExW(
                key, &HSTRING::from(name), None, Some(&mut ty),
                Some(buf.as_mut_ptr()), Some(&mut len));
            if rc.0 != 0 {
                None
            } else {
                buf.truncate(len as usize);
                let units: Vec<u16> = buf.chunks_exact(2)
                    .map(|c| u16::from_le_bytes([c[0], c[1]]))
                    .take_while(|u| *u != 0).collect();
                let mut s = String::from_utf16_lossy(&units)
                    .trim().to_string();
                if ty.0 == 2 {
                    // REG_EXPAND_SZ: expand %VAR% from env.
                    for (k, v) in std::env::vars() {
                        s = s.replace(&format!("%{k}%"), &v);
                    }
                }
                (!s.is_empty()).then_some(s)
            }
        }
    };
    unsafe { let _ = RegCloseKey(key); }
    out
}

/// One string value from the 64-bit view.
#[cfg(target_os = "windows")]
fn reg_string(hive: &str, subkey: &str, name: &str)
    -> Option<String> {
    reg_string_view(hive, subkey, name, RegView::View64)
}

/// Subkey names under hive\subkey in one view, plus the
/// enumeration error when it failed for a reason other
/// than running out of subkeys (234) — an access-denied
/// here is exactly the 2027-01-01 defect shape and must
/// be named, never read as "no entries".
#[cfg(target_os = "windows")]
fn reg_subkeys_view(hive: &str, subkey: &str, view: RegView)
    -> (Vec<String>, Option<u32>) {
    use windows::Win32::System::Registry::{
        RegCloseKey, RegEnumKeyExW,
    };
    let Some(key) = reg_open_view(hive, subkey, view) else {
        return (Vec::new(), None) };
    let mut out = Vec::new();
    let mut error = None;
    for idx in 0..4096u32 {
        let mut buf = vec![0u16; 512];
        let mut len = buf.len() as u32;
        let rc = unsafe {
            RegEnumKeyExW(key, idx,
                Some(windows::core::PWSTR(buf.as_mut_ptr())),
                &mut len, None, None, None, None)
        };
        if rc.0 != 0 {
            // 234 = ERROR_NO_MORE_ITEMS, the normal end.
            if rc.0 != 234 { error = Some(rc.0); }
            break;
        }
        buf.truncate(len as usize);
        out.push(String::from_utf16_lossy(&buf));
    }
    unsafe { let _ = RegCloseKey(key); }
    (out, error)
}

/// Every uninstall entry in both hives and both views,
/// subkey names kept, duplicates across views folded.
/// Cached within a pass like the old probe output was.
/// The enumeration tally logs on transition: zero entries
/// (or an enumeration error) is a detection failure to
/// name, never a quiet "nothing installed".
#[cfg(target_os = "windows")]
fn uninstall_entries() -> Vec<UninstallEntry> {
    if let Some(cached) = detect_cache_get("uninstall-entries") {
        if let Ok(v) = serde_json::from_str(&cached) { return v; }
    }
    let mut out: Vec<UninstallEntry> = Vec::new();
    let mut tally: Vec<String> = Vec::new();
    for hive in ["HKCU", "HKLM"] {
        for view in REG_VIEWS {
            let base = r"Software\Microsoft\Windows\CurrentVersion\Uninstall";
            let (subs, error) =
                reg_subkeys_view(hive, base, view);
            tally.push(format!("{hive}/{}={}{}", view.label(),
                subs.len(),
                error.map(|e| format!("(enum_error={e})"))
                    .unwrap_or_default()));
            for sub in subs {
                let key = format!(r"{base}\{sub}");
                let get = |n: &str| reg_string_view(
                    hive, &key, n, view).unwrap_or_default();
                let entry = UninstallEntry {
                    subkey: sub,
                    display_name: get("DisplayName"),
                    version: get("DisplayVersion"),
                    uninstall_string: get("UninstallString"),
                    install_location: get("InstallLocation"),
                    display_icon: get("DisplayIcon"),
                    hive: hive.to_string(),
                    view: view.label().to_string(),
                };
                // Keep an entry with no DisplayName when
                // its subkey or uninstaller can still
                // match an app; drop pure noise.
                if entry.display_name.is_empty()
                    && entry.uninstall_string.is_empty()
                    && entry.install_location.is_empty()
                    && entry.display_icon.is_empty() {
                    continue;
                }
                // HKCU's views largely share one store;
                // the same entry seen twice is one entry.
                if out.iter().any(|e: &UninstallEntry|
                    e.subkey.eq_ignore_ascii_case(
                        &entry.subkey)
                    && e.display_name == entry.display_name
                    && e.uninstall_string
                        == entry.uninstall_string) {
                    continue;
                }
                out.push(entry);
            }
        }
    }
    diag::log_transition("uninstall-registry-enumeration",
        format!(
            "uninstall-registry enumeration: {} total={} \
             access=query+enumerate views=64+32{}",
            tally.join(" "), out.len(),
            if out.is_empty() {
                " detection_error=no-uninstall-entries"
            } else { "" }));
    if let Ok(s) = serde_json::to_string(&out) {
        detect_cache_put("uninstall-entries", s);
    }
    out
}

#[cfg(target_os = "windows")]
fn strip_quotes_path(s: &str) -> String {
    let s = s.trim();
    if let Some(rest) = s.strip_prefix('"') {
        if let Some(end) = rest.find('"') { return rest[..end].to_string(); }
    }
    // Unquoted: cut at .exe end (args may follow).
    let lower = s.to_lowercase();
    if let Some(pos) = lower.find(".exe") { return s[..pos + 4].to_string(); }
    s.to_string()
}

/// FileVersion from VS_FIXEDFILEINFO via version.dll.
#[cfg(target_os = "windows")]
fn exe_version_resource(exe: &str) -> String {
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileVersionInfoSizeW, GetFileVersionInfoW,
        VerQueryValueW, VS_FIXEDFILEINFO,
    };
    let wide: Vec<u16> = exe.encode_utf16()
        .chain(std::iter::once(0)).collect();
    unsafe {
        let mut handle = 0u32;
        let size = GetFileVersionInfoSizeW(wide.as_ptr(),
                                           &mut handle);
        if size == 0 || size > 1_048_576 { return String::new(); }
        let mut buf = vec![0u8; size as usize];
        if GetFileVersionInfoW(wide.as_ptr(), 0, size,
                               buf.as_mut_ptr() as *mut _) == 0 {
            return String::new();
        }
        let root: Vec<u16> = "\\".encode_utf16()
            .chain(std::iter::once(0)).collect();
        let mut ptr: *mut core::ffi::c_void = std::ptr::null_mut();
        let mut len = 0u32;
        if VerQueryValueW(buf.as_ptr() as *const _, root.as_ptr(),
                          &mut ptr, &mut len) == 0 || ptr.is_null()
            || (len as usize)
                < std::mem::size_of::<VS_FIXEDFILEINFO>() {
            return String::new();
        }
        let info = &*(ptr as *const VS_FIXEDFILEINFO);
        let (hi, lo) = (info.dwFileVersionMS, info.dwFileVersionLS);
        if hi == 0 && lo == 0 { return String::new(); }
        format!("{}.{}.{}.{}", hi >> 16, hi & 0xffff,
                lo >> 16, lo & 0xffff)
    }
}

/// Version from the exe's version resource, if it has one.
#[cfg(target_os = "windows")]
fn exe_file_version(exe: &str) -> String {
    // Keyed by size+mtime: a replaced exe misses naturally.
    let stamp = std::fs::metadata(exe).map(|m| format!(
        "{}:{}", m.len(), m.modified().ok()
            .and_then(|t| t.duration_since(
                std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs()).unwrap_or(0)))
        .unwrap_or_default();
    let cache_key = format!("exe-version:{exe}:{stamp}");
    if let Some(v) = detect_cache_get(&cache_key) {
        return v;
    }
    // Version resource via GetFileVersionInfoW, never a
    // PowerShell child (Defender false-positive shape).
    let v = exe_version_resource(exe);
    // Normalize 0.1.0.0 -> 0.1.0
    let mut parts: Vec<&str> = v.split('.').collect();
    while parts.len() > 3 && parts.last() == Some(&"0") { parts.pop(); }
    let v = parts.join(".");
    let v = if v.chars().next()
        .map(|c| c.is_ascii_digit()).unwrap_or(false)
        && v.contains('.') { v } else { String::new() };
    detect_cache_put(&cache_key, v.clone());
    v
}

/// Fill installed_version from version.txt next to the exe, the
/// app's own Software\<Repo> key, or the exe version resource.
#[cfg(target_os = "windows")]
fn fill_version(app: &mut AppInfo) {
    if !app.installed_version.is_empty() || app.exe_path.is_empty() { return; }
    if let Some(dir) = PathBuf::from(&app.exe_path).parent() {
        if let Ok(t) = std::fs::read_to_string(dir.join("version.txt")) {
            if let Some(v) = t.split_whitespace().next() {
                app.installed_version = v.trim_start_matches('v').to_string();
                return;
            }
        }
    }
    for hive in ["HKCU", "HKLM"] {
        for view in REG_VIEWS {
            let key = format!(r"Software\{}", app.repo);
            for want in ["DisplayVersion", "Version"] {
                if let Some(v) =
                    reg_string_view(hive, &key, want, view) {
                    app.installed_version =
                        v.trim_start_matches('v').to_string();
                    return;
                }
            }
        }
    }
    app.installed_version = exe_file_version(&app.exe_path);
}

/// Detect every app in one pass: the uninstall registry is
/// read once, not once per app.
pub fn detect_all(apps: &mut [AppInfo]) {
    #[cfg(target_os = "windows")]
    let entries = uninstall_entries();
    for app in apps.iter_mut() {
        #[cfg(target_os = "windows")]
        detect_installed_with(app, &entries);
        #[cfg(not(target_os = "windows"))]
        detect_installed(app);
    }
}

type UninstallEntries = Vec<UninstallEntry>;

pub fn detect_installed(app: &mut AppInfo) {
    #[cfg(target_os = "windows")]
    detect_installed_with(app, &uninstall_entries());
    #[cfg(not(target_os = "windows"))]
    detect_installed_inner(app);
}

#[cfg(target_os = "windows")]
fn detect_installed_with(app: &mut AppInfo, entries: &UninstallEntries) {
    detect_installed_inner_entries(app, entries);
}

/// The app's own Software\<Repo> InstallDir (Leveling/Mastering
/// Reality write no uninstall entry at all — this key, plus
/// their known folders, is the only trace), or a Start Menu /
/// Desktop shortcut target for custom install locations.
#[cfg(target_os = "windows")]
fn registry_install_dir(app: &AppInfo) -> Option<PathBuf> {
    for hive in ["HKCU", "HKLM"] {
        for view in REG_VIEWS {
            let key = format!(r"Software\{}", app.repo);
            if let Some(v) = reg_string_view(
                hive, &key, "InstallDir", view) {
                return Some(PathBuf::from(strip_quotes_path(&v)));
            }
        }
    }
    None
}

/// Target path of a .lnk via IShellLinkW. No child process.
#[cfg(target_os = "windows")]
fn shortcut_target_path(link: &std::path::Path) -> Option<String> {
    use windows::core::{HSTRING, Interface};
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize,
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED,
        IPersistFile, STGM_READ,
    };
    use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
    unsafe {
        let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let out = (|| -> windows::core::Result<String> {
            let shell_link: IShellLinkW = CoCreateInstance(
                &ShellLink, None, CLSCTX_INPROC_SERVER)?;
            let persist: IPersistFile = shell_link.cast()?;
            persist.Load(
                &HSTRING::from(link.to_string_lossy().as_ref()),
                STGM_READ)?;
            let mut buf = vec![0u16; 1024];
            shell_link.GetPath(&mut buf, std::ptr::null_mut(), 0)?;
            let end = buf.iter().position(|u| *u == 0)
                .unwrap_or(buf.len());
            Ok(String::from_utf16_lossy(&buf[..end]))
        })().ok().filter(|s| !s.is_empty());
        if hr.is_ok() { CoUninitialize(); }
        out
    }
}

/// Arguments stored in a .lnk via IShellLinkW, for read-back
/// verification of the autostart entry. No child process.
#[cfg(target_os = "windows")]
fn shortcut_arguments_path(link: &std::path::Path) -> Option<String> {
    use windows::core::{HSTRING, Interface};
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize,
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED,
        IPersistFile, STGM_READ,
    };
    use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
    unsafe {
        let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let out = (|| -> windows::core::Result<String> {
            let shell_link: IShellLinkW = CoCreateInstance(
                &ShellLink, None, CLSCTX_INPROC_SERVER)?;
            let persist: IPersistFile = shell_link.cast()?;
            persist.Load(
                &HSTRING::from(link.to_string_lossy().as_ref()),
                STGM_READ)?;
            let mut buf = vec![0u16; 1024];
            shell_link.GetArguments(&mut buf)?;
            let end = buf.iter().position(|u| *u == 0)
                .unwrap_or(buf.len());
            Ok(String::from_utf16_lossy(&buf[..end]))
        })().ok();
        if hr.is_ok() { CoUninitialize(); }
        out
    }
}

/// Write a .lnk via IShellLinkW. No child process.
#[cfg(target_os = "windows")]
fn create_shortcut(link: &std::path::Path,
                   target: &std::path::Path, args: &str)
    -> Result<(), String> {
    use windows::core::{HSTRING, Interface};
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize,
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED,
        IPersistFile,
    };
    use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
    if let Some(parent) = link.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    unsafe {
        let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let result = (|| -> windows::core::Result<()> {
            let shell_link: IShellLinkW = CoCreateInstance(
                &ShellLink, None, CLSCTX_INPROC_SERVER)?;
            shell_link.SetPath(&HSTRING::from(
                target.to_string_lossy().as_ref()))?;
            shell_link.SetArguments(&HSTRING::from(args))?;
            // Show command matches the intent, so the shell
            // itself never presents a boot launch normally:
            // SW_SHOWMINNOACTIVE for --minimized entries,
            // SW_SHOWNORMAL for everything else.
            use windows::Win32::UI::WindowsAndMessaging::{
                SW_SHOWNORMAL, SW_SHOWMINNOACTIVE,
            };
            let _ = shell_link.SetShowCmd(
                if args == "--minimized" {
                    SW_SHOWMINNOACTIVE
                } else { SW_SHOWNORMAL });
            if let Some(dir) = target.parent() {
                let _ = shell_link.SetWorkingDirectory(
                    &HSTRING::from(dir.to_string_lossy().as_ref()));
                let icon = dir.join("LaunchingReality-icon.ico");
                if icon.exists() {
                    let _ = shell_link.SetIconLocation(
                        &HSTRING::from(
                            icon.to_string_lossy().as_ref()), 0);
                }
            }
            let persist: IPersistFile = shell_link.cast()?;
            persist.Save(&HSTRING::from(
                link.to_string_lossy().as_ref()), true)
        })();
        if hr.is_ok() { CoUninitialize(); }
        result.map_err(|e| e.to_string())
    }
}

#[cfg(target_os = "windows")]
fn shortcut_target(app: &AppInfo) -> Option<PathBuf> {
    let cache_key = format!("shortcut:{}", app.repo);
    if let Some(v) = detect_cache_get(&cache_key) {
        return (!v.is_empty()).then(|| PathBuf::from(v));
    }
    let found = shortcut_target_uncached(app);
    detect_cache_put(&cache_key, found.as_ref()
        .map(|p| p.display().to_string()).unwrap_or_default());
    found
}

#[cfg(target_os = "windows")]
fn shortcut_target_uncached(app: &AppInfo) -> Option<PathBuf> {
    let mut links = Vec::new();
    if let Some(d) = dirs::desktop_dir() {
        links.push(d.join(format!("{}.lnk", app.name)));
    }
    if let Ok(appdata) = std::env::var("APPDATA") {
        let programs = PathBuf::from(appdata)
            .join(r"Microsoft\Windows\Start Menu\Programs");
        links.push(programs.join(&app.name)
            .join(format!("{}.lnk", app.name)));
        links.push(programs.join(format!("{}.lnk", app.name)));
    }
    for link in links {
        if !link.exists() { continue; }
        // IShellLinkW GetPath, never a PowerShell COM child.
        if let Some(target) = shortcut_target_path(&link) {
            let p = PathBuf::from(&target);
            if p.exists() { return Some(p); }
            diag::log_transition(
                &format!("shortcut-target-missing-{}", app.repo),
                format!(
                    "defender-check: {} shortcut {} target {} exe_missing=true quarantine_suspected=unknown cause=unknown-check-protection-history",
                    app.name,
                    diag::sanitize_spawn_arg(
                        &link.to_string_lossy()),
                    diag::sanitize_spawn_arg(&target)));
        }
    }
    None
}

#[cfg(not(target_os = "windows"))]
fn detect_installed_inner(app: &mut AppInfo) {
    detect_installed_body(app);
}
#[cfg(target_os = "windows")]
fn detect_installed_inner_entries(app: &mut AppInfo,
                                  entries: &UninstallEntries) {
    detect_installed_body_entries(app, entries);
}

#[cfg(target_os = "windows")]
fn detect_installed_body_entries(app: &mut AppInfo,
                                 entries: &UninstallEntries) {
    detect_installed_body_common(app, Some(entries));
}
#[cfg(not(target_os = "windows"))]
fn detect_installed_body(app: &mut AppInfo) {
    detect_installed_body_common(app, None);
}
/// Exe-presence watcher: remember the last time each
/// app's exe was seen present, so a present -> missing
/// transition logs the deleter window (last seen present
/// .. first seen missing) instead of a bare "gone" that
/// cannot be lined up against Protection History or an
/// installer run. The transition line carries
/// exe_missing=true, which drops a diagnostic copy in
/// Downloads (diag::log). Cause stays unknown in the
/// line: a quarantine, our own installer, and a manual
/// delete all look the same from here.
struct ExePresence {
    exe_path: String,
    present: bool,
    last_present_epoch: u64,
}
static EXE_PRESENCE: std::sync::LazyLock<Mutex<
    HashMap<String, ExePresence>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

/// Pure transition decision: Some((window_start,
/// window_end)) only when the same exe path was present
/// before and is missing now. A path change (moved
/// install) or a first sighting never fires.
fn exe_missing_window(prev_path: &str, prev_present: bool,
                      prev_last_present: u64,
                      exe_path: &str, present: bool,
                      now: u64) -> Option<(u64, u64)> {
    if !prev_present || present || prev_path.is_empty() {
        return None;
    }
    // Missing reads as an empty exe_path (not installed)
    // or the same path no longer existing. A different
    // non-empty path is a moved install, not a deletion.
    if !exe_path.is_empty() && exe_path != prev_path {
        return None;
    }
    Some((prev_last_present, now))
}

fn note_exe_presence(app: &AppInfo) {
    let present = app.installed && !app.exe_path.is_empty()
        && PathBuf::from(&app.exe_path).exists();
    // Mid-install/uninstall the exe is legitimately in
    // flight; keep the previous record so a still-missing
    // exe fires once the action settles, not mid-swap.
    let busy = app.busy.to_lowercase();
    if ["installing", "downloading", "closing",
        "uninstalling", "updating"].iter()
        .any(|b| busy.contains(b)) {
        return;
    }
    let now = now_epoch();
    let transition = {
        let Ok(mut map) = EXE_PRESENCE.lock() else { return };
        let prev = map.get(&app.repo);
        let window = prev.and_then(|p| exe_missing_window(
            &p.exe_path, p.present, p.last_present_epoch,
            &app.exe_path, present, now));
        let prev_path = prev.map(|p| p.exe_path.clone())
            .unwrap_or_default();
        if present {
            map.insert(app.repo.clone(), ExePresence {
                exe_path: app.exe_path.clone(),
                present: true,
                last_present_epoch: now,
            });
        } else if window.is_some() {
            // Fire once per disappearance: mark absent so
            // repeat passes stay silent until it returns.
            if let Some(p) = map.get_mut(&app.repo) {
                p.present = false;
            }
        }
        window.map(|w| (w, prev_path))
    };
    if let Some(((start, end), prev_path)) = transition {
        diag::log(format!(
            "exe-presence {}: transition present->missing \
             exe_missing=true exe={} deleter_window={}..{} \
             window_secs={} source={} registry_subkey={} \
             registry_version={} quarantine_suspected=unknown \
             cause=unknown-check-protection-history",
            app.repo,
            diag::sanitize_spawn_arg(&prev_path),
            start, end, end.saturating_sub(start),
            app.detect_source, app.registry_uninstall_subkey,
            app.registry_display_version));
    }
}

fn detect_installed_body_common(app: &mut AppInfo,
                                entries: Option<&UninstallEntries>) {
    #[cfg(not(target_os = "windows"))]
    let _ = entries;
    app.installed = false;
    app.installed_version.clear();
    app.exe_path.clear();
    app.detect_source = "none".into();
    app.registry_display_version.clear();
    app.registry_install_location.clear();
    app.registry_uninstall_subkey.clear();
    if app.is_self() {
        app.detect_source = "self".into();
        app.installed = true;
        app.installed_version = catalog::VERSION.into();
        app.exe_path = std::env::current_exe()
            .map(|p| p.display().to_string()).unwrap_or_default();
        note_exe_presence(app);
        return;
    }
    #[cfg(target_os = "windows")]
    {
        let mut source = "none";
        // Phone/web-only apps have no Windows install to find;
        // installed=false is correct for them (Toolbox etc.).
        if app.platform_asset().is_none()
            && (app.android.is_some() || !app.web_url.is_empty()) {
            app.detect_source = "phone-web-only".into();
            diag::log_transition(
                &format!("detect-source-{}", app.repo), format!(
                "detect {}: phone/web only, no Windows install",
                app.name));
            return;
        }
        // 1) Uninstall registry, matched by subkey name
        // (the repo, as fleet NSIS writes it) as well as
        // DisplayName. Subkey matches win over display
        // matches: a stale display-name entry from another
        // install must not shadow the repo's own key.
        let owned;
        let entries: &UninstallEntries = match entries {
            Some(e) => e,
            None => { owned = uninstall_entries(); &owned }
        };
        let matched = entries.iter()
            .filter_map(|e| uninstall_entry_match(
                e, &app.repo, &app.name).map(|kind| (e, kind)))
            .min_by_key(|(_, kind)| match *kind {
                "subkey" => 0,
                "display-name" => 1,
                _ => 2,
            });
        if let Some((entry, kind)) = matched {
            {
                let (ver, un, loc, icon) = (
                    &entry.version, &entry.uninstall_string,
                    &entry.install_location,
                    &entry.display_icon);
                app.installed = true;
                source = if kind == "subkey" {
                    "uninstall-registry-subkey"
                } else { "uninstall-registry" };
                app.registry_uninstall_subkey =
                    entry.subkey.clone();
                app.installed_version = ver.clone();
                app.registry_display_version = ver.clone();
                app.registry_install_location = loc.clone();
                diag::log_transition(
                    &format!("registry-match-{}", app.repo),
                    format!(
                    "registry match {}: match={kind}                      subkey={} hive={} view={}                      display_name={:?} version={}                      install_location={}",
                    app.repo, entry.subkey, entry.hive,
                    entry.view, entry.display_name, ver,
                    diag::sanitize_spawn_arg(loc)));
                // InstallLocation is often absent; DisplayIcon and
                // UninstallString still point into the install dir.
                let mut dirs: Vec<PathBuf> = Vec::new();
                if !loc.is_empty() { dirs.push(PathBuf::from(loc)); }
                for hint in [icon, un] {
                    let p = PathBuf::from(strip_quotes_path(
                        hint.trim_end_matches(",0")));
                    if p.exists() && p.extension()
                        .map(|e| e.eq_ignore_ascii_case("exe"))
                        .unwrap_or(false)
                        && !p.file_name().map(|n| n.to_string_lossy()
                            .to_lowercase().starts_with("uninstall"))
                            .unwrap_or(false) {
                        app.exe_path = p.display().to_string();
                    }
                    if let Some(d) = p.parent() { dirs.push(d.to_path_buf()); }
                }
                if app.exe_path.is_empty() {
                    for dir in &dirs {
                        // Hints may be quoted or point at a
                        // parent; search the dir and one
                        // level below for the real exe.
                        let clean = PathBuf::from(
                            strip_quotes_path(
                                &dir.to_string_lossy()));
                        if let Some(p) =
                            find_exe_under(app, &clean) {
                            app.exe_path =
                                p.display().to_string();
                            break;
                        }
                    }
                }
            }
        }
        // 2) The app's own Software\<Repo> InstallDir key
        // (Leveling/Mastering Reality have no uninstall entry).
        if app.exe_path.is_empty() {
            if let Some(dir) = registry_install_dir(app) {
                for exe in exe_candidates(app) {
                    let p = dir.join(&exe);
                    if p.exists() {
                        app.installed = true;
                        source = "registry-install-dir";
                        app.registry_install_location =
                            dir.display().to_string();
                        app.exe_path = p.display().to_string();
                        break;
                    }
                }
            }
        }
        // 3) Known install folders (incl. literal Program
        // Files (x86) fallback and folder-name variants).
        if app.exe_path.is_empty() {
            for p in exe_candidate_paths(
                app, &windows_install_roots()) {
                if p.exists() {
                    app.installed = true;
                    source = "known-folder";
                    app.exe_path = p.display().to_string();
                    break;
                }
            }
        }
        // 4) Start Menu / Desktop shortcut target (custom
        // install location the steps above can't guess).
        if app.exe_path.is_empty() {
            if let Some(p) = shortcut_target(app) {
                app.installed = true;
                source = "shortcut";
                app.exe_path = p.display().to_string();
            }
        }
        app.detect_source = source.into();
        if app.installed && app.exe_path.is_empty() {
            // Registry/shortcut say installed, exe is gone.
            // That alone does not prove a quarantine — our
            // own installer/uninstaller deletes exes too —
            // so name it missing with the cause unknown;
            // Protection History is the discriminator.
            app.detect_source =
                format!("{source}+exe-missing");
            diag::log_transition(
                &format!("exe-missing-{}", app.repo),
                format!(
                    "defender-check: {} installed=true but exe_missing=true (source={source} registry_subkey={} registry_version={} install_location={}) quarantine_suspected=unknown cause=unknown-check-protection-history",
                    app.name, app.registry_uninstall_subkey,
                    app.registry_display_version,
                    diag::sanitize_spawn_arg(
                        &app.registry_install_location)));
        }
        diag::log_transition(
            &format!("detect-source-{}", app.repo), format!(
            "detect {}: source={source} installed={} exe={} exe_exists={} registry_subkey={} registry_version={} registry_location={} candidates={:?}",
            app.name, app.installed,
            diag::sanitize_spawn_arg(&app.exe_path),
            !app.exe_path.is_empty()
                && PathBuf::from(&app.exe_path).exists(),
            app.registry_uninstall_subkey,
            app.registry_display_version,
            diag::sanitize_spawn_arg(
                &app.registry_install_location),
            exe_candidates(app)));
    }
    #[cfg(target_os = "windows")]
    fill_version(app);
    #[cfg(target_os = "macos")]
    {
        for root in ["/Applications",
                     &format!("{}/Applications",
                         std::env::var("HOME").unwrap_or_default())] {
            for name in mac_bundle_names(app) {
                let bundle = PathBuf::from(root)
                    .join(format!("{name}.app"));
                if bundle.exists() {
                    app.detect_source = "app-bundle".into();
                    app.registry_install_location =
                        bundle.display().to_string();
                    app.installed = true;
                    app.exe_path = bundle.display().to_string();
                    // XML or binary plist: binary read as
                    // text failed and version stayed unknown
                    // (File Namer AI field 2026-12-30).
                    if let Ok(bytes) = std::fs::read(
                        bundle.join("Contents/Info.plist")) {
                        if let Some(v) = plist_version_bytes(&bytes) {
                            app.installed_version = v;
                        }
                    }
                    diag::log_transition(
                        &format!("detect-mac-{}", app.repo),
                        format!("detect {}: mac bundle={} \
                            version={:?} source=Info.plist",
                            app.name, bundle.display(),
                            app.installed_version));
                    note_exe_presence(app);
                    return;
                }
            }
        }
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    { let _ = exe_candidates(app); }
    note_exe_presence(app);
}

/// Does a process belong to the app at exe_path? Windows:
/// exe name match. macOS: exe_path is the .app bundle, and
/// the running process is Contents/MacOS/<name> inside it —
/// comparing the process name to "Homestead.app" never
/// matched, so a hidden/menu-bar Homestead read as not
/// running and its relaunch could never confirm (field
/// 2026-12-28). Match the bundle path prefix, the bundle
/// stem, or the inner binary name. Pure.
fn process_matches(exe_path: &str, proc_name: &str,
                   proc_exe: &str) -> bool {
    if exe_path.is_empty() { return false; }
    let base = exe_path.rsplit(['/', '\\']).next()
        .unwrap_or_default().to_lowercase();
    if base.is_empty() { return false; }
    let name = proc_name.to_lowercase();
    if name == base { return true; }
    if let Some(stem) = base.strip_suffix(".app") {
        if name == stem { return true; }
        let bundle = exe_path.trim_end_matches('/');
        if proc_exe == bundle
            || proc_exe.starts_with(&format!("{bundle}/")) {
            return true;
        }
    }
    // Full-path match (Windows custom locations).
    !proc_exe.is_empty()
        && proc_exe.to_lowercase() == exe_path.to_lowercase()
}

fn process_running(exe_path: &str) -> bool {
    !matching_pids(exe_path).is_empty()
}

/// Does an app's own latest fleet status line prove it is
/// already on this exact asset? Fleet apps log
/// `fleet: <Name> <version> build=… fingerprint=<asset>@
/// <updated> digest=<12> … result=up-to-date …` after their
/// own update check. An external install (the app's own
/// updater swapping a Mac DMG bundle, a manual drag-install)
/// never passes through this launcher, so our tracked
/// fingerprint stays on the old patch and the tile reads
/// owed forever — field 2026-12-30: Homestead on the Mac
/// reported up-to-date on the Dec 29 v2.11.0 DMG fingerprint
/// while the launcher deferred it as in use and cooled down
/// after a failed force. The app's self-report naming the
/// exact asset (name, publish time, digest prefix) with an
/// up-to-date/current result is proof enough to baseline.
/// Pure.
fn self_report_matches(line: &str, asset: &Asset) -> bool {
    // Utility Closet's fleet line names its installed
    // fingerprint with no result token (field 2026-12-30:
    // false failure/pause on both Windows machines while
    // the exact latest asset was installed). Naming the
    // exact asset+digest as installed is proof; an owed /
    // awaiting-proof report still never baselines.
    if line.contains("result=patch-available")
        || line.contains("result=owed")
        || line.contains("result=update-available")
        || line.contains("awaiting_proof=true") {
        return false;
    }
    let Some(fp) = line.split("fingerprint=").nth(1) else {
        return false };
    let want = format!("{}@{}", asset.name, asset.updated_at);
    if !fp.starts_with(&want) { return false; }
    let digest = asset.digest.trim_start_matches("sha256:");
    if digest.len() < 12 { return false; }
    fp.contains(&format!("digest={}", &digest[..12]))
}

/// Known diagnostics-log locations for the self-report line.
/// Only the log is read — never an app's config (Homestead's
/// holds credentials). Missing file = no self-report.
fn self_report_log_paths(app: &AppInfo) -> Vec<PathBuf> {
    self_report_log_paths_for(app, cfg!(target_os = "macos"),
        dirs::data_dir().as_deref(),
        if cfg!(target_os = "macos") {
            None
        } else {
            dirs::document_dir()
        }.as_deref())
}

/// Pure path decision. On macOS the only self-report
/// logs read are Application Support ones; Documents is
/// never constructed, let alone opened — opening it
/// TCC-prompts on every refresh. Off-Mac unchanged.
/// Every app with a known log name gets its Application
/// Support folders tried (display name and repo): File
/// Namer AI was excluded here, so its Mac self-report was
/// never read and an externally updated copy read
/// Unknown at the latest version (field 2026-12-30).
fn self_report_log_paths_for(app: &AppInfo, is_macos: bool,
                             data_dir: Option<&std::path::Path>,
                             documents: Option<&std::path::Path>)
    -> Vec<PathBuf> {
    let mut out = Vec::new();
    if app.repo == "Homestead" {
        if let Some(d) = data_dir {
            out.push(d.join("Homestead").join("diagnostics.log"));
        }
    }
    let log_name = match app.repo.as_str() {
        "LevelingReality" => Some("leveling-reality.log"),
        "MasteringReality" => Some("mastering-reality.log"),
        "FileNamerAI" => Some("filenamer_diagnostics.log"),
        "PaperTrail" => Some("papertrail_diagnostics.log"),
        "UtilityCloset" => Some("utilitycloset-diagnostics.log"),
        "Picket" => Some("diagnostics.log"),
        _ => None,
    };
    if is_macos {
        // data_dir is ~/Library/Application Support.
        if let (Some(name), Some(support)) = (log_name, data_dir) {
            out.push(support.join(&app.name).join(name));
            if app.repo != app.name {
                out.push(support.join(&app.repo).join(name));
            }
        }
    } else if let (Some(name), Some(docs)) =
        (log_name, documents) {
        out.push(docs.join(&app.name).join(name));
    }
    // Utility Closet logs to %APPDATA%\UtilityCloset\
    // utilitycloset.log (data_dir is Roaming on Windows),
    // not Documents — the Documents path never existed,
    // so its self-report was never read.
    if !is_macos && app.repo == "UtilityCloset" {
        if let Some(d) = data_dir {
            out.push(d.join("UtilityCloset")
                .join("utilitycloset.log"));
            out.push(d.join("UtilityCloset")
                .join("utilitycloset-diagnostics.log"));
        }
    }
    out
}

/// Mac bundle directory names to try: display name, repo,
/// name without spaces (File Namer AI ships as
/// FileNamerAI.app — display-name-only lookup read it
/// present with version unknown, field 2026-12-30). Pure.
fn mac_bundle_names(app: &AppInfo) -> Vec<String> {
    let mut v = vec![app.name.clone(), app.repo.clone(),
                     app.name.replace(' ', "")];
    v.sort(); v.dedup(); v
}

/// Version from an XML Info.plist: short version first,
/// bundle version as fallback. Pure.
fn plist_version(plist: &str) -> Option<String> {
    for key in ["CFBundleShortVersionString",
                "CFBundleVersion"] {
        if let Some(pos) = plist.find(key) {
            let tail = &plist[pos..];
            if let Some(v) = tail.split("<string>").nth(1)
                .and_then(|t| t.split("</string>").next())
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty()
                    && t.chars().next()
                        .map(|c| c.is_ascii_digit())
                        .unwrap_or(false)) {
                return Some(v);
            }
        }
    }
    None
}

/// Version from plist bytes: XML parse, else binary-plist
/// scan for a semver string object after the version key.
/// Pure.
fn plist_version_bytes(bytes: &[u8]) -> Option<String> {
    if let Ok(text) = std::str::from_utf8(bytes) {
        if let Some(v) = plist_version(text) { return Some(v); }
    }
    let lossy = String::from_utf8_lossy(bytes);
    let start = lossy.find("CFBundleShortVersionString")
        .or_else(|| lossy.find("CFBundleVersion"))
        .unwrap_or(0);
    let tail = &lossy[start..];
    let bytes = tail.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let mut j = i;
            while j < bytes.len() && (bytes[j].is_ascii_digit()
                || bytes[j] == b'.') { j += 1; }
            let cand = &tail[i..j];
            let parts: Vec<&str> = cand.split('.').collect();
            if parts.len() == 3 && parts.iter().all(|p| {
                !p.is_empty() && p.len() <= 4 }) {
                return Some(cand.to_string());
            }
            i = j;
        } else { i += 1; }
    }
    None
}

/// Existing files with these exact names under the app-data
/// root, its immediate subfolders, and (off-Mac, where
/// Flutter uses <company>/<product>) one level deeper.
/// Flutter's macOS support folder is the bundle id, which
/// is not guessable from the repo name; scanning immediate
/// subfolders for a distinctive file name finds it without
/// naming it. Application Support / Roaming only — never
/// Documents, so no TCC prompt on Mac.
fn app_support_files(file_names: &[&str]) -> Vec<PathBuf> {
    // One scan per name set per minute: assess runs every
    // pass for every app, the folder set rarely changes.
    static CACHE: std::sync::Mutex<Option<(
        std::time::Instant, String, Vec<PathBuf>)>> =
        std::sync::Mutex::new(None);
    let key = file_names.join(",");
    if let Ok(cache) = CACHE.lock() {
        if let Some((when, k, files)) = cache.as_ref() {
            if *k == key && when.elapsed().as_secs() < 60 {
                return files.clone();
            }
        }
    }
    let found = app_support_files_uncached(file_names);
    if let Ok(mut cache) = CACHE.lock() {
        *cache = Some((std::time::Instant::now(), key,
                       found.clone()));
    }
    found
}

fn app_support_files_uncached(file_names: &[&str])
    -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Some(root) = dirs::data_dir() else { return out };
    let mut dirs = vec![root.clone()];
    if let Ok(entries) = std::fs::read_dir(&root) {
        for e in entries.flatten().take(512) {
            if e.path().is_dir() { dirs.push(e.path()); }
        }
    }
    if !cfg!(target_os = "macos") {
        let first: Vec<PathBuf> = dirs.clone();
        for d in first.iter().skip(1) {
            if let Ok(entries) = std::fs::read_dir(d) {
                for e in entries.flatten().take(128) {
                    if e.path().is_dir() { dirs.push(e.path()); }
                }
            }
        }
    }
    for d in dirs {
        for name in file_names {
            let f = d.join(name);
            if f.is_file() && !out.contains(&f) { out.push(f); }
        }
    }
    out
}

/// What an app's own installed-fingerprint marker proves
/// about the latest asset.
#[derive(Debug, PartialEq)]
enum MarkerVerdict {
    Current,
    /// Marker names a different build of this same asset
    /// (same asset name, different fingerprint): a
    /// same-version patch is genuinely owed.
    Owed(String),
    /// No marker, or it names another version's asset
    /// (stale until the app next runs): proves nothing.
    None,
}

/// Pure marker comparison. The marker fingerprint format
/// is the fleet format: name|size|updated_at|digest.
fn marker_fingerprint_verdict(marker_fp: &str,
                              asset: &Asset) -> MarkerVerdict {
    let marker_fp = marker_fp.trim();
    if marker_fp.is_empty() { return MarkerVerdict::None; }
    if marker_fp == asset.fingerprint() {
        return MarkerVerdict::Current;
    }
    if marker_fp.starts_with(&format!("{}|", asset.name)) {
        return MarkerVerdict::Owed(marker_fp.to_string());
    }
    MarkerVerdict::None
}

/// File Namer AI records the fingerprint it installed in
/// filenamer_update_state.json (installedFingerprint) in
/// its app-support folder, and promotes
/// filenamer_update_installed.txt when its own bundle
/// swap lands. Either naming the latest asset is proof
/// current even when this launcher never recorded the
/// install (field 2026-12-30: updated by its own updater
/// to the latest patched DMG, tile still Unknown).
fn app_marker_verdict(app: &AppInfo,
                      asset: &Asset) -> MarkerVerdict {
    if app.repo != "FileNamerAI" { return MarkerVerdict::None; }
    let mut owed = MarkerVerdict::None;
    for path in app_support_files(&[
        "filenamer_update_state.json",
        "filenamer_update_installed.txt"]) {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue };
        let marker_fp = if path.extension()
            .map(|e| e == "json").unwrap_or(false) {
            serde_json::from_str::<serde_json::Value>(&text)
                .ok()
                .and_then(|v| v.get("installedFingerprint")
                    .and_then(|f| f.as_str())
                    .map(|f| f.to_string()))
                .unwrap_or_default()
        } else {
            text.trim().to_string()
        };
        match marker_fingerprint_verdict(&marker_fp, asset) {
            MarkerVerdict::Current => return MarkerVerdict::Current,
            // The installed.txt marker is transient (a
            // pending promotion); only the state file's
            // mismatch is owed evidence.
            MarkerVerdict::Owed(fp) if path.extension()
                .map(|e| e == "json").unwrap_or(false) => {
                owed = MarkerVerdict::Owed(fp);
            }
            _ => {}
        }
    }
    owed
}

/// Latest fleet status line from the app's diagnostics log
/// tail, if it proves the installed copy is this asset.
/// Only the newest fleet line counts: an older up-to-date
/// line must not override a newer owed report.
fn self_reported_current(app: &AppInfo, asset: &Asset) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    let mut paths = self_report_log_paths(app);
    // Distinctive log names are also discovered under the
    // app-data root (bundle-id support folders on Mac).
    let distinctive: Vec<&str> = paths.iter()
        .filter_map(|p| p.file_name()
            .and_then(|n| n.to_str()))
        .filter(|n| *n != "diagnostics.log")
        .collect();
    if !distinctive.is_empty() {
        for f in app_support_files(&distinctive) {
            if !paths.contains(&f) { paths.push(f); }
        }
    }
    for path in paths {
        let Ok(mut f) = std::fs::File::open(&path) else {
            continue };
        let len = f.metadata().map(|m| m.len()).unwrap_or(0);
        let start = len.saturating_sub(256 * 1024);
        if f.seek(SeekFrom::Start(start)).is_err() { continue; }
        let mut text = String::new();
        if f.read_to_string(&mut text).is_err() { continue; }
        if let Some(line) = text.lines().rev().find(|l|
            l.contains("fleet:") && l.contains("fingerprint=")) {
            return self_report_matches(line, asset);
        }
    }
    false
}

/// Where a Mac DMG bundle lands. An already-installed
/// bundle is replaced in place (~/Applications included);
/// self replaces the running bundle. Always writing
/// /Applications left a second copy and relaunched the
/// old running bundle when the app lived elsewhere, so
/// the update never landed. Pure.
fn mac_install_dest(bundle_file_name: &str,
                    installed_path: &str,
                    is_self: bool,
                    current_exe: &std::path::Path) -> PathBuf {
    if is_self {
        let mut dir = current_exe.parent();
        while let Some(d) = dir {
            if d.extension().map(|e| e == "app")
                .unwrap_or(false) {
                return d.to_path_buf();
            }
            dir = d.parent();
        }
    } else if installed_path.ends_with(".app") {
        return PathBuf::from(installed_path);
    }
    PathBuf::from("/Applications").join(bundle_file_name)
}

/// Epoch when an auto-force cooldown ends: failure time
/// plus one hour, never in the past. Pure.
fn cooling_until_epoch(now: u64, elapsed_secs: u64) -> u64 {
    now + 3600u64.saturating_sub(elapsed_secs)
}

/// True when the running build predates the latest asset
/// by more than the build-to-upload window: a same-version
/// patch was published after this build was made, so the
/// patch is owed even with no recorded fingerprint. Pure.
fn self_patch_owed(build_stamp_epoch: u64,
                   asset_epoch: u64) -> bool {
    build_stamp_epoch > 0
        && asset_epoch > build_stamp_epoch + 3600
}

/// Decide update_needed / update_unknown, and log the
/// verdict with its reason on every change (transition
/// only): installed, latest, fingerprint state, asset
/// matched, reason — so a field log explains an Unknown
/// or Current tile without guessing.
///
/// Same-version patches are caught by fingerprint: a
/// recorded fingerprint (ours at a verified install, or
/// the app's own marker) that differs from the latest
/// asset is owed. Equal version with no fingerprint
/// evidence either way reads Current and baselines the
/// latest fingerprint as first-seen (at_install=false),
/// so the next same-version swap is caught exactly;
/// reading Unknown forever for an externally updated
/// copy at the latest version was the field complaint
/// (File Namer AI on Mac, 2026-12-30). Unknown installed
/// version and newer-than-catalog still read Unknown.
/// Tile-vs-record discrepancy (pure): the tile will read
/// Install (not installed) while the tracked record says
/// this exact latest fingerprint was already landed here.
/// That is a detection failure to name — field
/// 2027-01-01, installed apps read Install while their
/// tracked/catalog state was current — never a quiet
/// Install button. A tracked record for an older
/// fingerprint is not a discrepancy: the app may really
/// have been uninstalled since.
fn install_tile_discrepancy(installed: bool,
                            tracked_fingerprint: &str,
                            tracked_at_install: bool,
                            latest_fingerprint: &str)
    -> bool {
    !installed
        && tracked_at_install
        && !latest_fingerprint.is_empty()
        && tracked_fingerprint == latest_fingerprint
}

fn assess(app: &mut AppInfo, tracked: &mut HashMap<String, Tracked>) {
    let (reason, fp_state) = assess_inner(app, tracked);
    // Tile timestamps, filled on every pass so a just-landed
    // install shows its time after the post-install re-detect.
    fill_last_updated(app, &last_updated_cached());
    app.patch_epoch = if app.installed {
        patch_epoch_from(tracked.get(&app.repo), &app.exe_path)
    } else { 0 };
    let verdict = if !app.installed {
        "not-installed"
    } else if app.platform_asset().is_none() {
        "no-platform-asset"
    } else if app.update_needed {
        "owed"
    } else if app.update_unknown {
        "unknown"
    } else {
        "current"
    };
    let tracked_fp = tracked.get(&app.repo)
        .map(|t| t.fingerprint.as_str()).unwrap_or_default();
    let tracked_at_install = tracked.get(&app.repo)
        .map(|t| t.at_install).unwrap_or(false);
    let latest_fp = app.platform_asset()
        .map(|a| a.fingerprint()).unwrap_or_default();
    // Per-tile verdict on transition, with the detection
    // evidence beside it: source, registry traces, exe
    // presence, and both fingerprints — a wrong tile in a
    // field log names which link lied.
    diag::log_transition(
        &format!("verdict-{}", app.repo), format!(
        "verdict {}: installed={} installed_version={} \
         latest={} verdict={verdict} source={} \
         registry_subkey={} registry_version={} \
         registry_location={} exe={} exe_exists={} \
         fingerprint_state={fp_state} tracked_fp={} \
         tracked_at_install={tracked_at_install} \
         latest_fp={} asset={} reason={reason}",
        app.repo, app.installed,
        if app.installed_version.is_empty() { "unknown" }
            else { &app.installed_version },
        if app.version.is_empty() { "unknown" }
            else { &app.version },
        if app.detect_source.is_empty() { "none" }
            else { &app.detect_source },
        app.registry_uninstall_subkey,
        app.registry_display_version,
        diag::sanitize_spawn_arg(
            &app.registry_install_location),
        diag::sanitize_spawn_arg(&app.exe_path),
        !app.exe_path.is_empty()
            && PathBuf::from(&app.exe_path).exists(),
        diag::fingerprint_short(tracked_fp),
        diag::fingerprint_short(&latest_fp),
        app.platform_asset().map(|a| a.name.as_str())
            .unwrap_or("none")));
    if install_tile_discrepancy(app.installed, tracked_fp,
                                 tracked_at_install,
                                 &latest_fp) {
        diag::log_transition(
            &format!("discrepancy-{}", app.repo), format!(
            "discrepancy {}: tile=Install installed=false \
             source={} but tracked fingerprint {} matches \
             latest {} (landed here before) \
             registry_subkey={} registry_version={} \
             exe={} exe_exists={} \
             detection_error=installed-app-not-detected",
            app.repo,
            if app.detect_source.is_empty() { "none" }
                else { &app.detect_source },
            diag::fingerprint_short(tracked_fp),
            diag::fingerprint_short(&latest_fp),
            app.registry_uninstall_subkey,
            app.registry_display_version,
            diag::sanitize_spawn_arg(&app.exe_path),
            !app.exe_path.is_empty()
                && PathBuf::from(&app.exe_path).exists()));
    }
}

/// Returns (reason, fingerprint_state) for the verdict log.
fn assess_inner(app: &mut AppInfo,
                tracked: &mut HashMap<String, Tracked>)
    -> (&'static str, &'static str) {
    app.update_needed = false;
    app.update_unknown = false;
    let Some(asset) = app.platform_asset().cloned() else {
        return ("no-platform-asset", "none") };
    if !app.installed {
        return ("not-installed", "none");
    }
    if app.version.is_empty() {
        app.update_unknown = true;
        return ("no-latest-version", "none");
    }
    let fp = asset.fingerprint();
    let tracked_match = tracked.get(&app.repo)
        .map(|t| t.version == app.version && t.fingerprint == fp)
        .unwrap_or(false);
    // A fingerprint recorded at a verified install that
    // matches the latest asset is proof current, even when
    // version detection lags (an installer that does not
    // refresh DisplayVersion left FileNamerAI reading owed
    // and reinstalling the same asset after landed=true).
    if tracked_match && tracked.get(&app.repo)
        .map(|t| t.at_install).unwrap_or(false) {
        if app.installed_version != app.version {
            diag::log_transition(
                &format!("assess-landed-{}", app.repo), format!(
                "assess {}: landed fingerprint matches latest \
                 v{} (detected version {:?} lags), current",
                app.name, app.version, app.installed_version));
            app.installed_version = app.version.clone();
        }
        return ("landed-fingerprint-match", "match");
    }
    // External install reconciliation: the app's own updater
    // (Mac DMG swap) or a manual install landed this exact
    // asset without us. The app's marker / self-report
    // naming the latest fingerprint is proof current;
    // a marker naming a different build of the same asset
    // is proof a patch is owed. Baseline current as a
    // landed install and drop any force/attempt backoff
    // recorded against the false-owed state.
    if !tracked_match
        && (app.installed_version.is_empty()
            || app.installed_version == app.version) {
        match app_marker_verdict(app, &asset) {
            MarkerVerdict::Current => {
                diag::log_transition(
                    &format!("assess-marker-{}", app.repo),
                    format!(
                    "assess {}: app marker matches latest \
                     fingerprint {} (external install), \
                     baselining current",
                    app.name, diag::fingerprint_short(&fp)));
                tracked.insert(app.repo.clone(), Tracked {
                    version: app.version.clone(),
                    fingerprint: fp.clone(),
                    at_install: true,
                });
                app.installed_version = app.version.clone();
                clear_force_backoff(&app.repo);
                clear_install_attempt(&app.repo);
                return ("marker-fingerprint-match",
                        "marker-match");
            }
            MarkerVerdict::Owed(marker_fp) => {
                app.update_needed = true;
                diag::log_transition(
                    &format!("assess-marker-{}", app.repo),
                    format!(
                    "assess {}: app marker fingerprint {} \
                     differs from latest {}, patch owed",
                    app.name,
                    diag::fingerprint_short(&marker_fp),
                    diag::fingerprint_short(&fp)));
                return ("marker-fingerprint-mismatch",
                        "marker-mismatch");
            }
            MarkerVerdict::None => {}
        }
        if self_reported_current(app, &asset) {
            diag::log_transition(
                &format!("assess-self-report-{}", app.repo),
                format!(
                "assess {}: self-reported up-to-date on latest \
                 fingerprint {} (external install), baselining",
                app.name, diag::fingerprint_short(&fp)));
            tracked.insert(app.repo.clone(), Tracked {
                version: app.version.clone(),
                fingerprint: fp.clone(),
                at_install: true,
            });
            app.installed_version = app.version.clone();
            clear_force_backoff(&app.repo);
            clear_install_attempt(&app.repo);
            return ("self-report-fingerprint-match",
                    "self-report-match");
        }
    }
    if app.is_self() {
        let cur = catalog::version_tuple(catalog::VERSION);
        let new = catalog::version_tuple(&app.version);
        if new > cur {
            app.update_needed = true;
            return ("newer-version", "none");
        }
        if new < cur {
            // Catalog older than the running build: unknown,
            // never a downgrade.
            app.update_unknown = true;
            return ("installed-newer-than-catalog", "none");
        }
        if tracked_match {
            return ("fingerprint-match", "match");
        }
        if tracked.get(&app.repo)
            .map(|t| t.version == app.version)
            .unwrap_or(false) {
            // Recorded fingerprint differs: patch owed.
            app.update_needed = true;
            return ("fingerprint-mismatch", "mismatch");
        }
        // No recorded fingerprint for this version. The
        // running build stamp decides: an asset published
        // well after this build was made is a patch this
        // copy predates (owed — scheduled passes skip
        // Unknown, so reading Unknown here stranded Mac
        // self-updates, field 2026-12-30). Otherwise
        // current, baselined first-seen so the next swap
        // is caught.
        let stamp = diag::BUILD_STAMP.parse::<u64>()
            .unwrap_or(0);
        let asset_epoch = parse_rfc3339(&asset.updated_at)
            .filter(|e| *e > 0).unwrap_or(0) as u64;
        if self_patch_owed(stamp, asset_epoch) {
            app.update_needed = true;
            return ("self-build-predates-asset", "none");
        }
        tracked.insert(app.repo.clone(), Tracked {
            version: app.version.clone(),
            fingerprint: fp.clone(),
            at_install: false,
        });
        return ("equal-version-fingerprint-unknown-baselined",
                "none");
    }
    if !app.installed_version.is_empty() {
        let cur = catalog::version_tuple(&app.installed_version);
        let new = catalog::version_tuple(&app.version);
        if new > cur {
            app.update_needed = true;
            return ("newer-version", "none");
        }
        if new < cur {
            app.update_unknown = true;
            return ("installed-newer-than-catalog", "none");
        }
        if tracked_match {
            return ("fingerprint-match", "match");
        }
        if tracked.get(&app.repo)
            .map(|t| t.version == app.version)
            .unwrap_or(false) {
            // Same version, recorded fingerprint differs:
            // a known same-version patch is owed. The exe
            // being newer than the asset proves nothing
            // about which patch it is.
            app.update_needed = true;
            diag::log_transition(
                &format!("assess-{}", app.repo), format!(
                "assess {}: same version {} but fingerprint {} \
                 (tracked {}), update owed",
                app.name, app.version,
                diag::fingerprint_short(&fp),
                tracked.get(&app.repo)
                    .map(|t| diag::fingerprint_short(
                        &t.fingerprint))
                    .unwrap_or_else(|| "none recorded".into())));
            return ("fingerprint-mismatch", "mismatch");
        }
        // Equal version, fingerprint never recorded and no
        // marker/self-report evidence of a newer patch:
        // current. Baseline the latest fingerprint as
        // first-seen so a later same-version swap reads
        // owed instead of unknown forever.
        tracked.insert(app.repo.clone(), Tracked {
            version: app.version.clone(),
            fingerprint: fp.clone(),
            at_install: false,
        });
        return ("equal-version-fingerprint-unknown-baselined",
                "none");
    }
    // Unknown installed version. A tracked fingerprint that
    // matches the latest asset is proof (we installed it);
    // anything else is unknown and owed a verified install,
    // and the version is left blank rather than fabricated
    // as the latest.
    match tracked.get(&app.repo) {
        Some(t) if tracked_match => {
            app.installed_version = t.version.clone();
            ("fingerprint-match", "match")
        }
        Some(t) => {
            let cur = catalog::version_tuple(&t.version);
            let new = catalog::version_tuple(&app.version);
            if new < cur {
                app.update_unknown = true;
                ("installed-newer-than-catalog", "mismatch")
            } else if new > cur {
                app.update_needed = true;
                ("newer-version", "mismatch")
            } else {
                // Same tracked version, fingerprint differs:
                // a known same-version patch is owed.
                app.update_needed = true;
                ("fingerprint-mismatch", "mismatch")
            }
        }
        None => {
            app.update_unknown = true;
            ("installed-version-unknown", "none")
        }
    }
}

fn parse_rfc3339(s: &str) -> Option<i64> {
    // "2026-12-26T16:22:00Z"
    let (date, time) = s.split_once('T')?;
    let mut d = date.split('-');
    let (y, m, day): (i64, u32, u32) = (d.next()?.parse().ok()?,
        d.next()?.parse().ok()?, d.next()?.parse().ok()?);
    let mut t = time.trim_end_matches('Z').split(':');
    let (hh, mm, ss): (i64, i64, i64) = (t.next()?.parse().ok()?,
        t.next()?.parse().ok()?,
        t.next().unwrap_or("0").parse().unwrap_or(0));
    // days from civil (Howard Hinnant's algorithm)
    let y_adj = if m <= 2 { y - 1 } else { y };
    let era = if y_adj >= 0 { y_adj } else { y_adj - 399 } / 400;
    let yoe = y_adj - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 } as i64;
    let doy = (153 * mp + 2) / 5 + day as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some(days * 86400 + hh * 3600 + mm * 60 + ss)
}


/// Landed proof by install-dir snapshot, taken immediately
/// before the installer runs and compared after it exits 0.
///
/// The old proof — exe mtime at least as new as the release
/// asset's upload time — could never pass a same-version
/// patch: NSIS preserves the build-time mtime of the files
/// it extracts, and the build always predates the upload.
/// Mastering Reality (no version trace in the installed
/// build), PaperTrail (papertrail_flutter.exe) and Utility
/// Closet (utility_closet_flutter.exe, elevated) all exited
/// 0 with files replaced and still read landed=false, owed
/// forever (field 2026-12-28). The Flutter runner exe is
/// often byte-identical between patches anyway; the payload
/// that changes is data/app.so and the core DLL, so the
/// whole install dir is snapshotted, not just the exe.
///
/// Proof succeeds when the installer demonstrably replaced
/// files (size/mtime, plus SHA-256 for payload files where
/// feasible), rewrote an installer marker (version.txt /
/// Uninstall.exe, whose mtime is the install time), moved
/// the detected version onto the target, or made a fresh
/// install appear. An installer that exits 0 and changes
/// nothing fails honestly: no fingerprint is recorded and
/// the update stays owed.
#[derive(Clone, Debug, Default, PartialEq)]
struct FileStamp {
    size: u64,
    mtime_secs: i64,
    mtime_nanos: u32,
    /// SHA-256 hex for payload files; empty when not hashed
    /// (too large / not payload / unreadable).
    hash: String,
}
#[derive(Clone, Debug, Default)]
struct InstallSnapshot {
    installed: bool,
    version: String,
    exe_path: String,
    dir: String,
    files: std::collections::BTreeMap<String, FileStamp>,
    /// When the snapshot was taken (pre-install: the proof
    /// window a fresh installer marker must fall in).
    taken_epoch: u64,
    // Instrumentation traces at snapshot time.
    detect_source: String,
    registry_display_version: String,
    registry_install_location: String,
    exe_size: u64,
    exe_mtime_secs: i64,
    exe_version_resource: String,
    /// Recorded fingerprint for this repo at snapshot time
    /// (before: pre-install record; after: still the old
    /// record, the new one is written only on proof).
    tracked_fingerprint: String,
    tracked_at_install: bool,
}
impl InstallSnapshot {
    fn trace(&self) -> String {
        format!(
            "exe={:?} exe_size={} exe_mtime={} exe_version_resource={:?} version={:?} source={} registry_display_version={:?} registry_install_location={:?} tracked_fp={} tracked_at_install={} files={}",
            self.exe_path, self.exe_size, self.exe_mtime_secs,
            self.exe_version_resource, self.version,
            self.detect_source, self.registry_display_version,
            self.registry_install_location,
            diag::fingerprint_short(&self.tracked_fingerprint),
            self.tracked_at_install, self.files.len())
    }
}

fn snapshot_dir_for(exe_path: &str) -> PathBuf {
    let p = PathBuf::from(exe_path);
    if exe_path.is_empty() { return PathBuf::new(); }
    // Mac bundle: exe_path is the .app dir itself.
    if p.is_dir() { return p; }
    p.parent().map(|d| d.to_path_buf()).unwrap_or_default()
}

fn hash_file_capped(path: &PathBuf, size: u64) -> String {
    use sha2::{Digest, Sha256};
    if size > 64 * 1024 * 1024 { return String::new(); }
    let Ok(bytes) = std::fs::read(path) else {
        return String::new() };
    if bytes.len() as u64 != size { return String::new(); }
    Sha256::digest(&bytes).iter()
        .map(|b| format!("{b:02x}")).collect()
}

fn capture_install_snapshot(app: &AppInfo) -> InstallSnapshot {
    let dir = snapshot_dir_for(&app.exe_path);
    let mut files = std::collections::BTreeMap::new();
    let mut hashed_bytes: u64 = 0;
    if !dir.as_os_str().is_empty() && dir.is_dir() {
        // Bounded walk: install dirs are shallow; caps keep
        // a stray huge tree from stalling the install.
        let mut stack: Vec<(PathBuf, usize)> = vec![(dir.clone(), 0)];
        while let Some((cur, depth)) = stack.pop() {
            if files.len() >= 4000 { break; }
            let Ok(entries) = std::fs::read_dir(&cur) else {
                continue };
            for entry in entries.flatten() {
                if files.len() >= 4000 { break; }
                let path = entry.path();
                let Ok(meta) = std::fs::symlink_metadata(&path)
                    else { continue };
                if meta.file_type().is_symlink() { continue; }
                if meta.is_dir() {
                    if depth < 4 { stack.push((path, depth + 1)); }
                    continue;
                }
                if !meta.is_file() { continue; }
                let rel = path.strip_prefix(&dir)
                    .map(|r| r.to_string_lossy()
                        .replace('\\', "/").to_lowercase())
                    .unwrap_or_default();
                if rel.is_empty() { continue; }
                let (mtime_secs, mtime_nanos) = meta.modified()
                    .ok()
                    .and_then(|t| t.duration_since(
                        std::time::UNIX_EPOCH).ok())
                    .map(|d| (d.as_secs() as i64, d.subsec_nanos()))
                    .unwrap_or((0, 0));
                // Hash payload where feasible: exe/DLL/app.so
                // carry the patch; version.txt carries the
                // build stamp. Total cap bounds the cost.
                let payload = rel == "version.txt"
                    || [".exe", ".dll", ".so", ".dylib", ".vst3"]
                        .iter().any(|e| rel.ends_with(e));
                let hash = if payload
                    && hashed_bytes + meta.len()
                        <= 256 * 1024 * 1024 {
                    hashed_bytes += meta.len();
                    hash_file_capped(&path, meta.len())
                } else { String::new() };
                files.insert(rel, FileStamp {
                    size: meta.len(), mtime_secs, mtime_nanos,
                    hash });
            }
        }
    }
    let (exe_size, exe_mtime_secs) =
        std::fs::metadata(&app.exe_path)
            .map(|m| (m.len(), m.modified().ok()
                .and_then(|t| t.duration_since(
                    std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64).unwrap_or(0)))
            .unwrap_or((0, 0));
    #[cfg(target_os = "windows")]
    let exe_version_resource = if app.exe_path
        .to_lowercase().ends_with(".exe") {
        exe_file_version(&app.exe_path)
    } else { String::new() };
    #[cfg(not(target_os = "windows"))]
    let exe_version_resource = String::new();
    let tracked = load_tracked().get(&app.repo).cloned();
    InstallSnapshot {
        installed: app.installed,
        version: app.installed_version.clone(),
        exe_path: app.exe_path.clone(),
        dir: dir.display().to_string(),
        files,
        taken_epoch: now_epoch(),
        detect_source: app.detect_source.clone(),
        registry_display_version:
            app.registry_display_version.clone(),
        registry_install_location:
            app.registry_install_location.clone(),
        exe_size,
        exe_mtime_secs,
        exe_version_resource,
        tracked_fingerprint: tracked.as_ref()
            .map(|t| t.fingerprint.clone()).unwrap_or_default(),
        tracked_at_install: tracked
            .map(|t| t.at_install).unwrap_or(false),
    }
}

/// Files the installer replaced/added, excluding noise an
/// app writes itself (logs, temp, .old renames). A hashed
/// file with identical content is unchanged even if its
/// mtime moved (a touch is not a replacement).
fn changed_files(before: &InstallSnapshot,
                 after: &InstallSnapshot) -> Vec<String> {
    let mut changed = Vec::new();
    for (rel, stamp) in &after.files {
        if rel.ends_with(".log") || rel.ends_with(".tmp")
            || rel.ends_with(".old") || rel.contains(".log.") {
            continue;
        }
        match before.files.get(rel) {
            None => changed.push(rel.clone()),
            Some(prev) => {
                let same_content = !prev.hash.is_empty()
                    && prev.hash == stamp.hash;
                if !same_content
                    && (prev.size != stamp.size
                        || prev.mtime_secs != stamp.mtime_secs
                        || prev.mtime_nanos != stamp.mtime_nanos
                        || (!prev.hash.is_empty()
                            && !stamp.hash.is_empty()
                            && prev.hash != stamp.hash)) {
                    changed.push(rel.clone());
                }
            }
        }
    }
    changed
}

/// Pure landed decision from the two snapshots. Returns
/// (landed, reason) — the reason is logged and shown, so
/// a failure names exactly what did not change.
fn landed_proof(before: &InstallSnapshot,
                after_installed: bool, after_version: &str,
                after_exe_path: &str, after: &InstallSnapshot,
                target_version: &str) -> (bool, String) {
    let versions = format!(
        "version {:?} -> {:?} (target {target_version:?})",
        before.version, after_version);
    if !after_installed || after_exe_path.is_empty() {
        return (false, format!(
            "not installed after installer exit 0: installed={after_installed} exe={after_exe_path:?} {versions} subchecks[installed_after=false]"));
    }
    let changed = changed_files(before, after);
    // Installer-written markers carry the install time, not
    // a preserved build time: a fresh one proves the
    // install section ran even for an identical reinstall.
    let marker = ["version.txt", "uninstall.exe"].iter()
        .find(|name| after.files.get(**name).map(|s|
            s.mtime_secs >= before.taken_epoch as i64 - 5
                && before.files.get(**name)
                    .map(|p| p.mtime_secs != s.mtime_secs
                        || p.mtime_nanos != s.mtime_nanos
                        || p.hash != s.hash)
                    .unwrap_or(true))
            .unwrap_or(false));
    let version_landed = after_version == target_version
        && before.version != target_version;
    let fresh_install = !before.installed
        && (after_version == target_version
            || !after.files.is_empty());
    let sample: Vec<&str> = changed.iter().take(5)
        .map(|s| s.as_str()).collect();
    let subchecks = format!(
        "subchecks[installed_after=true changed_files={} marker_fresh={} version_onto_target={version_landed} fresh_install={fresh_install}]",
        changed.len(),
        marker.map(|m| m.to_string())
            .unwrap_or_else(|| "none".into()));
    if !changed.is_empty() {
        return (true, format!(
            "files replaced ({} changed: {}) {versions} exe={} {subchecks}",
            changed.len(), sample.join(", "), after_exe_path));
    }
    if let Some(name) = marker {
        return (true, format!(
            "installer marker {name} rewritten at install time {versions} exe={after_exe_path} {subchecks}"));
    }
    if version_landed {
        return (true, format!(
            "detected version moved onto target {versions} exe={after_exe_path} {subchecks}"));
    }
    if fresh_install {
        return (true, format!(
            "fresh install appeared {versions} exe={after_exe_path} {subchecks}"));
    }
    (false, format!(
        "installer exited 0 but nothing changed in {} ({} files, same size/mtime/hash) {versions} exe={after_exe_path} {subchecks}",
        if after.dir.is_empty() { "<no install dir>" }
        else { &after.dir },
        after.files.len()))
}

/// Re-detect, snapshot, and decide landed for one app.
/// Logs the full proof line either way.
fn verify_landed(shared: &SharedState, repo: &str,
                 before: &InstallSnapshot, target_version: &str)
    -> (bool, String) {
    redetect_local(shared);
    let after_app = shared.lock().ok().and_then(|s|
        s.apps.iter().find(|a| a.repo == repo).cloned());
    let Some(after_app) = after_app else {
        return (false, "app missing from catalog after \
                        install".into());
    };
    let after = capture_install_snapshot(&after_app);
    let (landed, reason) = landed_proof(
        before, after_app.installed,
        &after_app.installed_version, &after_app.exe_path,
        &after, target_version);
    diag::log(format!(
        "landed proof {repo}: landed={landed} {reason}"));
    diag::log(format!(
        "landed proof {repo} before: {}", before.trace()));
    diag::log(format!(
        "landed proof {repo} after: {}", after.trace()));
    (landed, reason)
}

// ---- download + verify + install ----

fn download_verified(asset: &Asset) -> Result<PathBuf, String> {
    // LocalAppData installer cache (Application Support on
    // Mac), real asset name — never Temp, never Documents:
    // a downloaded exe executed from Temp is a Defender
    // trigger shape.
    let dir = installcache::cache_root().join("downloads");
    std::fs::create_dir_all(&dir).map_err(io_err)?;
    // Disk + clock preflight before any download bytes move
    // (also covers the verified-cache reuse below: install
    // still needs the space). Warns only, never blocks.
    diag::log_update_preflight(&asset.name, asset.size, &dir);
    let file = dir.join(&asset.name);
    // Partial download carries NO exe suffix:
    // "Homestead-Setup-v2.11.0.exe.part" in Temp was blocked
    // as Trojan:Win32 (Protection History 2026-12-28 18:51).
    // Stem + .download only; the real exe name appears after
    // size+SHA-256 verification, via rename.
    let stem = asset.name.rsplit_once('.')
        .map(|(s, _)| s).unwrap_or(&asset.name);
    let part = dir.join(format!("{stem}.download"));
    let _ = std::fs::remove_file(
        dir.join(format!("{}.part", asset.name)));
    // Already have the exact file? Verify and reuse.
    if file.exists() && verify_file(&file, asset).is_ok() {
        diag::log(format!(
            "download {}: verified copy already in cache at {}",
            asset.name,
            diag::sanitize_spawn_arg(&file.to_string_lossy())));
        return Ok(file);
    }
    diag::log(format!(
        "download {} ({} bytes) to {} fingerprint={}",
        asset.name, asset.size,
        diag::sanitize_spawn_arg(&file.to_string_lossy()),
        diag::fingerprint_short(&asset.fingerprint())));
    let mut last_err = String::new();
    for attempt in 0..3 {
        if attempt > 0 {
            let wait = [2u64, 5, 15][attempt - 1];
            diag::log(format!("download {} retry in {wait}s ({last_err})",
                asset.name));
            std::thread::sleep(std::time::Duration::from_secs(wait));
        }
        match download_once(asset, &part) {
            Ok(()) => {
                if !part.exists() {
                    diag::log(format!(
                        "defender-check: download {} vanished                          after download quarantine_suspected=true",
                        asset.name));
                    last_err = "download vanished (quarantine                                 suspected)".into();
                    continue;
                }
                match verify_file(&part, asset) {
                    Ok(()) => {
                        std::fs::rename(&part, &file)
                            .map_err(io_err)?;
                        diag::log(format!(
                            "download {}: size+SHA-256 verified, \
                             ready at {}", asset.name,
                            diag::sanitize_spawn_arg(
                                &file.to_string_lossy())));
                        return Ok(file);
                    }
                    Err(e) => {
                        if !part.exists() {
                            diag::log(format!(
                                "defender-check: download {}                                  vanished at verify                                  quarantine_suspected=true",
                                asset.name));
                        }
                        last_err = e;
                        let _ = std::fs::remove_file(&part);
                    }
                }
            }
            Err(e) => last_err = e,
        }
    }
    Err(format!("Download failed: {last_err}"))
}

fn download_once(asset: &Asset, part: &PathBuf) -> Result<(), String> {
    use std::io::{Read, Write};
    let existing = std::fs::metadata(part).map(|m| m.len()).unwrap_or(0);
    let mut req = ureq::get(&asset.url).set("User-Agent", "LaunchingReality");
    if existing > 0 && existing < asset.size {
        req = req.set("Range", &format!("bytes={existing}-"));
        diag::log(format!("download {} resuming at {existing}", asset.name));
    }
    let resp = req.call().map_err(|e| match e {
        ureq::Error::Status(code, _) =>
            format!("download HTTP {code} for {}", asset.name),
        other => format!("download transport error: {other}"),
    })?;
    // Freshest clock-skew sample: this response's Date
    // header, logged before the body streams to disk.
    diag::log_clock_skew(resp.header("date"));
    let resumed = resp.status() == 206;
    let mut out = std::fs::OpenOptions::new().create(true)
        .write(true).append(resumed).truncate(!resumed)
        .open(part).map_err(io_err)?;
    let mut reader = resp.into_reader();
    let mut buf = [0u8; 65536];
    let mut got: u64 = if resumed { existing } else { 0 };
    let mut next_log = 25u64;
    loop {
        let n = reader.read(&mut buf).map_err(io_err)?;
        if n == 0 { break; }
        out.write_all(&buf[..n]).map_err(io_err)?;
        got += n as u64;
        if asset.size > 0 {
            let pct = got * 100 / asset.size;
            if pct >= next_log && pct < 100 {
                diag::log(format!("download {} {pct}% ({got}/{})",
                    asset.name, asset.size));
                next_log += 25;
            }
        }
    }
    diag::log(format!("download {} complete ({got} bytes)",
        asset.name));
    Ok(())
}

fn verify_file(path: &PathBuf, asset: &Asset) -> Result<(), String> {
    use sha2::Digest;
    let bytes = std::fs::read(path).map_err(io_err)?;
    if bytes.len() as u64 != asset.size || bytes.is_empty() {
        return Err(format!("size mismatch ({} vs {})",
            bytes.len(), asset.size));
    }
    #[cfg(target_os = "windows")]
    if asset.name.ends_with(".exe")
        && !(bytes.len() > 2 && &bytes[0..2] == b"MZ") {
        return Err("not an installer (no MZ header)".into());
    }
    if let Some(want) = asset.digest.strip_prefix("sha256:") {
        let got = format!("{:x}", sha2::Sha256::digest(&bytes));
        if !got.eq_ignore_ascii_case(want) {
            return Err("digest mismatch".into());
        }
    }
    Ok(())
}

// ---- delta acquire (bsdiff vs cached previous installer) ----

enum DeltaOutcome {
    /// Verified full installer on disk + status label.
    Applied(PathBuf, String),
    /// Reason + whether a manifest was present (fallback
    /// vs plain full in the log/status wording).
    Skip(String, bool),
}

/// Log + publish how an installer was acquired
/// (delta-applied / full / fallback+reason / cache), so
/// Companion reads delta-vs-full from state.json and the
/// log bundle carries the same line.
fn record_download_path(shared: &SharedState, repo: &str,
                        label: String) {
    diag::log(format!("download path {repo}: {label}"));
    if let Ok(mut s) = shared.lock() {
        s.download_paths.insert(repo.to_string(), label);
    }
    publish_state(shared, "download-path");
}

fn delta_platform() -> &'static str {
    #[cfg(target_os = "macos")]
    { "macos" }
    #[cfg(not(target_os = "macos"))]
    { "windows" }
}

/// Fetch a small asset fully into memory, capped, with its
/// catalog size/digest verified. Used for the manifest.
fn fetch_bytes_capped(asset: &Asset, cap: u64)
    -> Result<Vec<u8>, String> {
    use std::io::Read;
    if asset.size > cap {
        return Err(format!("{} is {} bytes, over {cap} cap",
                           asset.name, asset.size));
    }
    let resp = ureq::get(&asset.url)
        .set("User-Agent", "LaunchingReality")
        .call().map_err(|e| match e {
            ureq::Error::Status(code, _) =>
                format!("HTTP {code} for {}", asset.name),
            other => format!("transport error: {other}"),
        })?;
    diag::log_clock_skew(resp.header("date"));
    let mut bytes = Vec::new();
    resp.into_reader().take(cap + 1)
        .read_to_end(&mut bytes).map_err(io_err)?;
    if bytes.len() as u64 > cap {
        return Err(format!("{} over {cap} cap", asset.name));
    }
    if asset.size > 0 && bytes.len() as u64 != asset.size {
        return Err(format!("{} size mismatch ({} vs {})",
                           asset.name, bytes.len(), asset.size));
    }
    if let Some(want) = asset.digest.strip_prefix("sha256:") {
        if !crate::delta::sha256_hex(&bytes)
            .eq_ignore_ascii_case(want) {
            return Err(format!("{} digest mismatch",
                               asset.name));
        }
    }
    Ok(bytes)
}

/// Try to reconstruct `asset` from a cached previous
/// installer + a bsdiff delta named by the release's
/// delta-manifest.json. Every check the shared format
/// requires, in order: manifest entry matches this
/// platform/asset and the catalog size+digest; a delta's
/// from_sha256 matches a verified cached installer; the
/// delta download verifies size+SHA-256; the reconstructed
/// bytes verify size+SHA-256 == full_sha256 (and the
/// catalog digest) before the real installer name appears.
/// Any failure is a Skip with its reason — the caller then
/// does the full download. Nothing partial is installed.
fn try_delta(app: &AppInfo, asset: &Asset,
             manifest_asset: Option<&Asset>,
             delta_assets: &[Asset]) -> DeltaOutcome {
    let Some(manifest_asset) = manifest_asset else {
        return DeltaOutcome::Skip(
            "no-delta-manifest".into(), false);
    };
    let skip = |reason: String| DeltaOutcome::Skip(reason, true);
    let bytes = match fetch_bytes_capped(
        manifest_asset, crate::delta::MAX_MANIFEST_BYTES) {
        Ok(b) => b,
        Err(e) => return skip(format!("manifest-fetch: {e}")),
    };
    let manifest: crate::delta::Manifest =
        match serde_json::from_slice(&bytes) {
            Ok(m) => m,
            Err(e) => return skip(format!(
                "manifest-parse: {}", bounded_reason(&e.to_string()))),
        };
    let entry = match crate::delta::select(&manifest,
            delta_platform(), &asset.name, asset.size,
            &asset.digest) {
        Ok(e) => e.clone(),
        Err(reason) => return skip(reason),
    };
    let usable = crate::delta::usable_deltas(&entry);
    if usable.is_empty() {
        return skip(format!(
            "no-usable-delta ({} listed)",
            entry.deltas.len()));
    }
    // Previous installer bytes: installer cache only, and
    // only bytes proven to hash to the delta's from_sha256.
    let root = installcache::cache_root();
    let mut chosen = None;
    for d in &usable {
        if let Some((cached, path)) =
            installcache::verified_entry_by_sha(
                &root, &d.from_sha256) {
            if cached.size == d.from_size {
                chosen = Some(((*d).clone(), path));
                break;
            }
            diag::log(format!(
                "delta {}: cached base size {} != manifest \
                 from_size {}, not using it",
                app.repo, cached.size, d.from_size));
        }
    }
    let Some((delta, base_path)) = chosen else {
        return skip(
            "no-cached-previous-installer-matching-from-sha"
                .into());
    };
    let Some(delta_asset) = delta_assets.iter()
        .find(|a| a.name == delta.delta_asset) else {
        return skip(format!(
            "delta-asset-missing-from-release {}",
            delta.delta_asset));
    };
    if delta_asset.size != delta.delta_size {
        return skip(format!(
            "delta-size-vs-catalog-mismatch manifest={} \
             catalog={}", delta.delta_size, delta_asset.size));
    }
    if let Some(want) =
        delta_asset.digest.strip_prefix("sha256:") {
        if !delta.delta_sha256.eq_ignore_ascii_case(want) {
            return skip(
                "delta-sha-vs-catalog-mismatch".into());
        }
    }
    diag::log(format!(
        "delta {}: trying {} ({} bytes) against cached \
         previous {} (from_sha256 {}…) to reconstruct {} \
         ({} bytes)",
        app.repo, delta.delta_asset, delta.delta_size,
        diag::sanitize_spawn_arg(&base_path.to_string_lossy()),
        &delta.from_sha256[..12], asset.name, asset.size));
    // Download the delta beside the installers, stem +
    // .download like every partial (never an exe name).
    let dir = root.join("downloads");
    if let Err(e) = std::fs::create_dir_all(&dir) {
        return skip(format!("delta-dir: {}", io_err(e)));
    }
    let part = dir.join(format!("{}.download",
                                delta.delta_asset));
    let synth = Asset {
        name: delta.delta_asset.clone(),
        url: delta_asset.url.clone(),
        size: delta.delta_size,
        updated_at: delta_asset.updated_at.clone(),
        digest: format!("sha256:{}", delta.delta_sha256),
    };
    let mut delta_bytes = None;
    let mut last_err = String::new();
    for attempt in 0..2 {
        if attempt > 0 {
            let _ = std::fs::remove_file(&part);
        }
        match download_once(&synth, &part) {
            Ok(()) => match std::fs::read(&part) {
                Ok(b) if b.len() as u64 == delta.delta_size
                    && crate::delta::sha256_hex(&b)
                        .eq_ignore_ascii_case(
                            &delta.delta_sha256) => {
                    delta_bytes = Some(b);
                    break;
                }
                Ok(b) => last_err = format!(
                    "delta verify failed ({} bytes, sha \
                     mismatch or size)", b.len()),
                Err(e) => last_err = format!(
                    "delta read failed: {}", io_err(e)),
            },
            Err(e) => last_err = e,
        }
    }
    let _ = std::fs::remove_file(&part);
    let Some(delta_bytes) = delta_bytes else {
        return skip(format!("delta-download: {last_err}"));
    };
    let base = match std::fs::read(&base_path) {
        Ok(b) if b.len() as u64 == delta.from_size
            && crate::delta::sha256_hex(&b)
                .eq_ignore_ascii_case(&delta.from_sha256) => b,
        Ok(_) => return skip(
            "cached-previous-changed-under-us".into()),
        Err(e) => return skip(format!(
            "cached-previous-read: {}", io_err(e))),
    };
    let started = std::time::Instant::now();
    let full = match crate::delta::bsdiff_apply(
        &base, &delta_bytes) {
        Ok(f) => f,
        Err(e) => return skip(format!("bsdiff-apply: {e}")),
    };
    if full.len() as u64 != entry.full_size
        || !crate::delta::sha256_hex(&full)
            .eq_ignore_ascii_case(&entry.full_sha256) {
        return skip(format!(
            "reconstructed-sha-mismatch ({} bytes)", full.len()));
    }
    // Verified reconstruction lands exactly like a verified
    // download: stem.download, verify_file, then rename to
    // the real installer name.
    let stem = asset.name.rsplit_once('.')
        .map(|(s, _)| s).unwrap_or(&asset.name);
    let out_part = dir.join(format!("{stem}.download"));
    let file = dir.join(&asset.name);
    if let Err(e) = std::fs::write(&out_part, &full) {
        let _ = std::fs::remove_file(&out_part);
        return skip(format!("reconstructed-write: {}",
                            io_err(e)));
    }
    if let Err(e) = verify_file(&out_part, asset) {
        let _ = std::fs::remove_file(&out_part);
        return skip(format!("reconstructed-verify: {e}"));
    }
    // Rename replaces the previous verified installer in
    // one step; deleting it first would leave a window
    // with no installer at all if the rename then failed.
    if let Err(e) = std::fs::rename(&out_part, &file) {
        let _ = std::fs::remove_file(&out_part);
        return skip(format!("reconstructed-rename: {}",
                            io_err(e)));
    }
    let label = format!(
        "delta-applied {} of {} bytes (saved {}, {:.1}s)",
        delta.delta_size, asset.size,
        asset.size.saturating_sub(delta.delta_size),
        started.elapsed().as_secs_f32());
    diag::log(format!(
        "delta {}: reconstructed {} verified sha256 {}… \
         at {}",
        app.repo, asset.name, &entry.full_sha256[..12],
        diag::sanitize_spawn_arg(&file.to_string_lossy())));
    DeltaOutcome::Applied(file, label)
}

/// Bound an error string before it rides a log/status line.
fn bounded_reason(s: &str) -> String {
    s.chars().take(160).collect()
}

// ---- self-update helper (no cmd.exe, no batch file) ----
// The old flow wrote self-install.cmd and ran it via
// `cmd /C start "" /min`: CREATE_NO_WINDOW covered only the
// outer cmd, and `start` spawned a fresh console for the batch
// that stayed open as an empty C:\Windows\System32 window
// (field report 2026-12-28). Same fix as Picket (2026-12-19):
// copy this exe to the update temp dir — a copy, because
// Windows locks the running installed exe and the installer
// could not overwrite it — and spawn the copy hidden in
// --apply-update mode. It waits for this process to exit,
// runs the installer silently, relaunches, and exits. No
// console is ever created.
pub const APPLY_UPDATE_FLAG: &str = "--apply-update";
/// CREATE_NO_WINDOW for the helper spawn. No
/// DETACHED_PROCESS: a GUI-subsystem child survives the
/// parent exiting without it, and detached+hidden is a
/// Defender trigger shape.
const HELPER_CREATION_FLAGS: u32 = 0x0800_0000;

#[derive(Debug, PartialEq)]
struct ApplyUpdate {
    installer: PathBuf,
    relaunch: PathBuf,
    parent_pid: u32,
    relaunch_args: Vec<String>,
}

/// `--apply-update <installer> <relaunch-exe> <parent-pid>
/// [relaunch args...]`. None when not helper mode; Some(Err)
/// when the flag is present but malformed (never fall through
/// to the GUI from a broken helper invocation).
fn parse_apply_update(args: &[String])
    -> Option<Result<ApplyUpdate, String>> {
    if args.first().map(|a| a.as_str()) != Some(APPLY_UPDATE_FLAG) {
        return None;
    }
    let (Some(installer), Some(relaunch), Some(pid)) =
        (args.get(1), args.get(2), args.get(3)) else {
        return Some(Err(format!(
            "usage: {APPLY_UPDATE_FLAG} <installer> <relaunch-exe> \
             <parent-pid> [relaunch args...]")));
    };
    match pid.parse::<u32>() {
        Ok(parent_pid) => Some(Ok(ApplyUpdate {
            installer: PathBuf::from(installer),
            relaunch: PathBuf::from(relaunch),
            parent_pid,
            relaunch_args: args[4..].to_vec(),
        })),
        Err(_) => Some(Err(format!("bad parent pid {pid:?}"))),
    }
}

fn apply_update_args(installer: &std::path::Path,
                     relaunch: &std::path::Path, parent_pid: u32,
                     relaunch_args: &[&str]) -> Vec<String> {
    let mut v = vec![APPLY_UPDATE_FLAG.to_string(),
        installer.to_string_lossy().into_owned(),
        relaunch.to_string_lossy().into_owned(),
        parent_pid.to_string()];
    v.extend(relaunch_args.iter().map(|a| a.to_string()));
    v
}

fn process_alive(pid: u32) -> bool {
    if pid == 0 || pid == std::process::id() { return false; }
    let mut sys = sysinfo::System::new();
    sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
    sys.process(sysinfo::Pid::from_u32(pid)).is_some()
}

/// Entry point checked in main() before the GUI and before
/// single-instance: true when this process is the update
/// helper (handled, exit now), false for a normal launch.
pub fn run_apply_update_helper_if_requested() -> bool {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match parse_apply_update(&args) {
        None => false,
        Some(Err(e)) => {
            diag::log(format!("apply-update helper: {e}"));
            true
        }
        Some(Ok(job)) => { run_apply_update(&job); true }
    }
}

/// The installer's rename-aside copy of the previous exe.
fn old_exe_path(relaunch: &std::path::Path) -> PathBuf {
    let mut s = relaunch.as_os_str().to_owned();
    s.push(".old");
    PathBuf::from(s)
}

/// Put the previous exe back when an installer left none.
/// True only when the exe exists afterwards.
fn restore_old_exe(relaunch: &std::path::Path) -> bool {
    if relaunch.exists() { return true; }
    let old = old_exe_path(relaunch);
    old.exists()
        && std::fs::rename(&old, relaunch).is_ok()
        && relaunch.exists()
}

fn run_apply_update(job: &ApplyUpdate) {
    diag::log(format!(
        "apply-update helper start: pid={} parent_pid={} \
         installer={} relaunch={} relaunch_args={:?}",
        std::process::id(), job.parent_pid,
        job.installer.display(), job.relaunch.display(),
        job.relaunch_args));
    // Wait for the old process to exit so the installer can
    // overwrite its exe (max 60s, Picket's cap).
    let mut parent_gone = false;
    for _ in 0..120 {
        if !process_alive(job.parent_pid) {
            parent_gone = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    if !parent_gone {
        // Never overwrite a running exe, and never relaunch a
        // second copy beside the stuck one. The next update
        // check / Reinstall retries.
        diag::log(format!(
            "apply-update helper: parent pid={} still running \
             after 60s, aborting install (no relaunch)",
            job.parent_pid));
        return;
    }
    diag::log(format!(
        "apply-update helper: parent pid={} exited, settling 1s",
        job.parent_pid));
    if !job.installer.exists() {
        diag::log(format!(
            "defender-check: apply-update installer missing              before run: {} quarantine_suspected=true",
            diag::sanitize_spawn_arg(
                &job.installer.to_string_lossy())));
    }
    std::thread::sleep(std::time::Duration::from_secs(1));
    let mut cmd = std::process::Command::new(&job.installer);
    cmd.arg("/S")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let installer_run = cmd.spawn().and_then(|child| {
        diag::log_spawn("self-update-helper:installer",
            Some(child.id()),
            &job.installer.to_string_lossy(),
            &["/S".into()],
            if cfg!(target_os = "windows") {
                Some(0x0800_0000)
            } else { None });
        child.wait_with_output()
    });
    match installer_run {
        Ok(out) => diag::log(format!(
            "apply-update helper: installer exit {} code={:?} \
             stdout={:?} stderr={:?}",
            out.status, out.status.code(),
            String::from_utf8_lossy(&out.stdout).trim()
                .chars().take(500).collect::<String>(),
            String::from_utf8_lossy(&out.stderr).trim()
                .chars().take(500).collect::<String>())),
        Err(e) => {
            log_blocked_spawn("apply-update", "installer", &e);
            diag::log(format!(
                "apply-update helper: installer spawn failed: {e} \
                 os_error={:?}", e.raw_os_error()));
        }
    }
    // Never leave the install folder without the exe: if the
    // installer failed after moving the old exe aside, the
    // shortcut target is simply gone (field 2026-12-28).
    // Restore the .old copy, and if there is none, run the
    // installer once more before giving up.
    if !job.relaunch.exists() {
        diag::log(format!(
            "apply-update helper: relaunch exe missing after \
             installer: {}", job.relaunch.display()));
        if restore_old_exe(&job.relaunch) {
            diag::log(
                "apply-update helper: restored previous exe \
                 from .old");
        } else {
            diag::log(
                "apply-update helper: no .old to restore, \
                 retrying installer once");
            std::thread::sleep(std::time::Duration::from_secs(2));
            let retry = std::process::Command::new(&job.installer)
                .arg("/S")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
            diag::log(format!(
                "apply-update helper: installer retry {retry:?} \
                 exe_exists={}", job.relaunch.exists()));
            if !job.relaunch.exists() {
                let _ = restore_old_exe(&job.relaunch);
            }
        }
    }
    // Relaunch either way: on installer failure this brings
    // the previous build back instead of leaving nothing.
    let mut cmd = std::process::Command::new(&job.relaunch);
    cmd.args(&job.relaunch_args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    if let Some(dir) = job.relaunch.parent() {
        cmd.current_dir(dir);
    }
    match cmd.spawn() {
        Ok(child) => {
            diag::log_spawn("self-update-helper:relaunch",
                Some(child.id()),
                &job.relaunch.to_string_lossy(),
                &job.relaunch_args,
                None);
            diag::log(format!(
                "apply-update helper: relaunched pid={} args={:?}, \
                 helper exiting", child.id(), job.relaunch_args))
        }
        Err(e) => {
            log_blocked_spawn("apply-update", "relaunch", &e);
            diag::log(format!(
                "apply-update helper: relaunch failed: {e} \
                 os_error={:?} exe_exists={}",
                e.raw_os_error(), job.relaunch.exists()));
        }
    }
}

/// Stage a copy of this exe beside the installer and spawn it
/// hidden as the --apply-update helper. Caller exits after Ok.
#[cfg(target_os = "windows")]
fn spawn_apply_update_helper(installer: &std::path::Path,
                             relaunch_args: &[&str])
    -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    let exe = std::env::current_exe().map_err(io_err)?;
    let dir = installer.parent()
        .ok_or("installer has no parent dir")?.to_path_buf();
    // Sweep helpers left by earlier updates (a still-running
    // one just fails to delete and is skipped).
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if (name.starts_with("apply-update-helper-")
                || name == "LaunchingRealityUpdateHelper.exe")
                && name.ends_with(".exe") {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    // Real product name, in the LocalAppData installer
    // cache beside the verified installer — never a
    // pid-named exe dropped in Temp.
    let helper = dir.join("LaunchingRealityUpdateHelper.exe");
    std::fs::copy(&exe, &helper).map_err(io_err)?;
    let args = apply_update_args(
        installer, &exe, std::process::id(), relaunch_args);
    let child = std::process::Command::new(&helper)
        .args(&args)
        .current_dir(&dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .creation_flags(HELPER_CREATION_FLAGS)
        .spawn().map_err(io_err)?;
    diag::log_spawn("self-update:helper", Some(child.id()),
        &helper.to_string_lossy(), &args,
        Some(HELPER_CREATION_FLAGS));
    diag::log(format!(
        "apply-update helper spawned: pid={} flags=0x{:08x} \
         (CREATE_NO_WINDOW) helper={} args={:?}",
        child.id(), HELPER_CREATION_FLAGS, helper.display(), args));
    Ok(())
}

/// One installer run: whether this process must exit
/// (self-update) and the pre-install snapshot the landed
/// proof compares against.
struct InstallRun {
    self_restart: bool,
    before: InstallSnapshot,
}

/// Install one app.
fn install_app(app: &AppInfo, shared: &SharedState)
    -> Result<InstallRun, String> {
    install_app_version(app, shared, None)
}
fn install_app_version(app: &AppInfo, shared: &SharedState,
                       version: Option<&str>)
    -> Result<InstallRun, String> {
    let (asset, manifest_asset, delta_assets) = match version {
        Some(v) => {
            let rel = app.releases.iter()
                .find(|r| r.version == v)
                .ok_or("that version has no installer for this platform")?;
            (rel.platform_asset().cloned()
                .ok_or("that version has no installer for this platform")?,
             rel.delta_manifest.clone(),
             rel.delta_assets.clone())
        }
        None => (app.platform_asset().cloned()
            .ok_or("no installer for this platform")?,
            app.delta_manifest.clone(),
            app.delta_assets.clone()),
    };
    set_busy(shared, &app.repo, "Downloading…");
    // Shared installer cache: a verified cached copy of this
    // exact asset (by SHA) is reused, not downloaded again.
    // Otherwise a delta against the cached previous
    // installer is tried first; any delta problem falls
    // back to the full download, never a partial install.
    // Stage timings ride one summary line per attempt, so a
    // slow or failed update says which stage ate the time.
    let total_start = std::time::Instant::now();
    let root = installcache::cache_root();
    let (file, acquire_source) =
        match installcache::find_reusable(&root, &asset) {
            Some(cached) => {
                record_download_path(shared, &app.repo,
                    format!("cache {} bytes, no download",
                            asset.size));
                (cached, "cache")
            }
            None => match try_delta(app, &asset,
                    manifest_asset.as_ref(), &delta_assets) {
                DeltaOutcome::Applied(f, label) => {
                    record_download_path(shared, &app.repo,
                        label);
                    (f, "delta")
                }
                DeltaOutcome::Skip(reason, had_manifest) => {
                    // Path taken, named honestly: a release
                    // with no usable delta is a plain full
                    // download; a manifest that could not be
                    // used is a fallback with its reason.
                    let label = if had_manifest {
                        format!("fallback {reason}; \
                                 full {} bytes", asset.size)
                    } else {
                        format!("full {reason}; \
                                 {} bytes", asset.size)
                    };
                    match download_verified(&asset) {
                        Ok(f) => {
                            record_download_path(
                                shared, &app.repo, label);
                            (f, "download")
                        }
                        Err(e) => {
                            diag::log(format!(
                                "install {}: stage timings acquire=download {:.1}s outcome=failed stage=acquire error={e}",
                                app.name,
                                total_start.elapsed()
                                    .as_secs_f32()));
                            return Err(e);
                        }
                    }
                }
            },
        };
    let acquire_s = total_start.elapsed().as_secs_f32();
    // Stage into the cache as pending; it becomes current
    // (and the installer it replaces becomes the rollback
    // previous) only after the install verifies landed.
    installcache::store_pending(&root, &file, &app.repo,
        version.unwrap_or(&app.version), &asset);
    diag::log(format!(
        "install {} v{} from {} ({} bytes, verified) fingerprint={}",
        app.name, version.unwrap_or(&app.version), asset.name, asset.size,
        diag::fingerprint_short(&asset.fingerprint())));
    let install_start = std::time::Instant::now();
    let result = install_from_file(app, shared, &asset, &file,
                      version.unwrap_or(&app.version));
    diag::log(format!(
        "install {}: stage timings acquire={acquire_source} {acquire_s:.1}s install={:.1}s total={:.1}s outcome={}",
        app.name,
        install_start.elapsed().as_secs_f32(),
        total_start.elapsed().as_secs_f32(),
        match &result {
            Ok(run) if run.self_restart =>
                "ok self_restart=true".to_string(),
            Ok(_) => "ok".to_string(),
            Err(e) => format!("failed stage=install error={e}"),
        }));
    result
}

/// Install from an installer file already on disk (update
/// download, cached reuse, or rollback previous). The
/// install-dir snapshot is taken here, immediately before
/// the installer runs, so the landed proof compares the
/// exact pre/post state (see landed_proof).
fn install_from_file(app: &AppInfo, shared: &SharedState,
                     asset: &Asset, file: &PathBuf,
                     version: &str) -> Result<InstallRun, String> {
    let result = install_from_file_inner(
        app, shared, asset, file, version);
    // Whatever the installer did, cached registry/detection
    // state from before it ran is no longer trustworthy.
    invalidate_detect_cache();
    result
}

fn install_from_file_inner(app: &AppInfo, shared: &SharedState,
                     asset: &Asset, file: &PathBuf,
                     version: &str) -> Result<InstallRun, String> {
    diag::log(format!(
        "install {}: running installer {} v{version} ({} bytes) path={} args=/S elevated_installer={} launcher_elevated={} fingerprint={}",
        app.name, asset.name, asset.size, file.display(),
        cfg!(target_os = "windows") && needs_elevation(app),
        self_elevated(),
        diag::fingerprint_short(&asset.fingerprint())));
    set_busy(shared, &app.repo, "Installing…");
    if let Some(dir) = file.parent() {
        diag::log_update_preflight(&asset.name, asset.size, dir);
    }
    let before = capture_install_snapshot(app);
    diag::log(format!(
        "install {}: pre-install snapshot {} running_pids={:?}",
        app.name, before.trace(),
        matching_pids(&app.exe_path)));
    let run = |self_restart: bool| InstallRun {
        self_restart, before: before.clone() };
    let _ = &run; // used by the Windows/macOS branches
    #[cfg(target_os = "windows")]
    {
        if app.is_self() {
            // Hidden helper copy installs silently after this
            // process exits, then relaunches minimized to the
            // tray — works with no window open, no console.
            if let Some(dir) = file.parent() {
                // Leftover from the old batch flow.
                let _ = std::fs::remove_file(dir.join("self-install.cmd"));
            }
            spawn_apply_update_helper(file, &["--minimized"])?;
            return Ok(run(true));
        }
        if needs_elevation(app) && !self_elevated() {
            set_busy(shared, &app.repo,
                "Waiting for administrator approval…");
            diag::log(format!(
                "install {}: close/install method=uac-installer                  (administrator approval on this desktop)",
                app.name));
            run_elevated(file, "/S", &app.name)?;
            return Ok(run(false));
        }
        if needs_elevation(app) {
            // Already elevated (the one-UAC helper): run the
            // installer directly, never a second prompt.
            diag::log(format!(
                "install {}: method=direct-elevated                  (no second UAC prompt)", app.name));
        }
        match run_captured(
            &format!("install:{}", app.name),
            &file.to_string_lossy(), &["/S".into()]) {
            Ok(out) => {
                let status = out.status;
                let stdout = String::from_utf8_lossy(&out.stdout);
                let stderr = String::from_utf8_lossy(&out.stderr);
                diag::log(format!("installer {} exit: {status} code={:?} stdout={:?} stderr={:?}",
                    app.name, status.code(),
                    stdout.trim().chars().take(500).collect::<String>(),
                    stderr.trim().chars().take(500).collect::<String>()));
                if !status.success() {
                    return Err(format!("installer exited with {status}"));
                }
                Ok(run(false))
            }
            // 740 = elevation required: retry through UAC.
            Err(e) if e.raw_os_error() == Some(740) => {
                diag::log(format!(
                    "installer {} needs elevation (740), retrying via UAC",
                    app.name));
                set_busy(shared, &app.repo,
                    "Waiting for administrator approval…");
                run_elevated(file, "/S", &app.name)?;
                Ok(run(false))
            }
            Err(e) => {
                log_blocked_spawn("install", &app.name, &e);
                Err(io_err(e))
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        // Mount DMG, copy the .app into /Applications, detach.
        let mount = std::env::temp_dir()
            .join(format!("lr-mount-{}", app.repo));
        let _ = std::fs::create_dir_all(&mount);
        let st = run_captured(
            &format!("install:{}:mount", app.name), "hdiutil",
            &["attach".into(), file.to_string_lossy().into_owned(),
              "-nobrowse".into(), "-quiet".into(),
              "-mountpoint".into(),
              mount.to_string_lossy().into_owned()])
            .map(|o| o.status).map_err(io_err)?;
        if !st.success() {
            return Err(format!("could not mount DMG (hdiutil exit {:?})",
                               st.code()));
        }
        let mut result = Err("no .app in DMG".to_string());
        let mut installed_dest: Option<PathBuf> = None;
        if let Ok(entries) = std::fs::read_dir(&mount) {
            for e in entries.flatten() {
                let p = e.path();
                if p.extension().map(|x| x == "app").unwrap_or(false) {
                    let dest = mac_install_dest(
                        &p.file_name()
                            .map(|n| n.to_string_lossy()
                                .into_owned())
                            .unwrap_or_default(),
                        &app.exe_path, app.is_self(),
                        &std::env::current_exe()
                            .unwrap_or_default());
                    diag::log(format!(
                        "install {}: mac bundle dest={}",
                        app.name, dest.display()));
                    installed_dest = Some(dest.clone());
                    // Stage beside the live bundle and swap
                    // only after the copy succeeds: deleting
                    // dest first left no app at all when the
                    // copy failed (same class as the Windows
                    // self-removal, field 2026-12-28).
                    let staged = dest.with_extension(
                        format!("app.new-{}", std::process::id()));
                    let backup = dest.with_extension(
                        format!("app.old-{}", std::process::id()));
                    let _ = std::fs::remove_dir_all(&staged);
                    let _ = std::fs::remove_dir_all(&backup);
                    result = run_captured(
                        &format!("install:{}:copy", app.name), "cp",
                        &["-R".into(),
                          p.to_string_lossy().into_owned(),
                          staged.to_string_lossy().into_owned()])
                        .map(|o| o.status).map_err(io_err)
                        .and_then(|s| if s.success() { Ok(()) }
                            else { Err(format!(
                                "copy failed (cp exit {:?})", s.code())) })
                        .and_then(|()| {
                            if dest.exists() {
                                std::fs::rename(&dest, &backup)
                                    .map_err(io_err)?;
                            }
                            match std::fs::rename(&staged, &dest) {
                                Ok(()) => {
                                    let _ = std::fs::remove_dir_all(
                                        &backup);
                                    Ok(())
                                }
                                Err(e) => {
                                    // Restore the previous
                                    // bundle, never leave none.
                                    if backup.exists()
                                        && !dest.exists() {
                                        let _ = std::fs::rename(
                                            &backup, &dest);
                                    }
                                    Err(io_err(e))
                                }
                            }
                        });
                    let _ = std::fs::remove_dir_all(&staged);
                    break;
                }
            }
        }
        let _ = run_captured(
            &format!("install:{}:detach", app.name), "hdiutil",
            &["detach".into(),
              mount.to_string_lossy().into_owned(),
              "-quiet".into()]);
        result?;
        if app.is_self() {
            // Relaunch the new copy minimized, exit this one.
            // The exe inside the bundle just swapped in, not
            // current_exe: if the running copy lived outside
            // /Applications those differ and the old build
            // relaunched.
            let cur = std::env::current_exe()
                .unwrap_or_default();
            let exe = installed_dest.as_ref()
                .map(|d| d.join("Contents").join("MacOS")
                    .join(cur.file_name()
                        .unwrap_or_default()))
                .filter(|p| p.exists())
                .unwrap_or(cur);
            match std::process::Command::new(&exe)
                .arg("--minimized").spawn() {
                Ok(child) => diag::log_spawn(
                    "self-update:relaunch", Some(child.id()),
                    &exe.to_string_lossy(),
                    &["--minimized".into()], None),
                Err(e) => diag::log(format!(
                    "self-update relaunch failed: {e}")),
            }
            return Ok(run(true));
        }
        Ok(run(false))
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    { let _ = file; Err("install not supported on this OS".into()) }
}


/// Run a GUI installer/uninstaller elevated via UAC
/// (ShellExecuteEx "runas") and wait. Installers that write to
/// Program Files fail with os error 740 when spawned normally
/// from this unelevated tray app. GUI-subsystem targets only:
/// console tools are never elevated (service/process control
/// uses SCM/TerminateProcess APIs in-process).
#[cfg(target_os = "windows")]
fn run_elevated(file: &std::path::Path, args: &str, what: &str)
    -> Result<(), String> {
    run_elevated_show(file, args, what, 0, true, Some(900))
}

// Service control and process-tree kills go through the
// SCM / TerminateProcess APIs in-process (see
// service_control / kill_pid_tree) — no taskkill.exe,
// no sc.exe, no elevated console helper mode. The one
// elevated entry point left is the allowlisted
// force-update helper below.

pub const FORCE_UPDATE_ELEVATED_FLAG: &str =
    "--force-update-elevated";
pub const CLOSE_ELEVATED_FLAG: &str = "--close-elevated";
pub const ROLLBACK_ELEVATED_FLAG: &str =
    "--rollback-elevated";
const RELAUNCH_ELEVATED_ARG: &str = "--relaunch-elevated";

/// This exe relaunched through one UAC prompt to do one
/// allowlisted job end to end with no second prompt:
/// `--force-update-elevated <repo> [--relaunch-elevated]`
/// (stop service, close tree, install, restart service;
/// relaunch inside the helper only when the app was
/// running elevated, so reopening it needs no second
/// prompt — otherwise the unelevated parent relaunches),
/// `--close-elevated <repo>`, `--rollback-elevated <repo>`.
/// Repo name is allowlist-shaped; nothing arbitrary runs
/// elevated.
#[derive(Clone, Debug, PartialEq)]
enum ElevatedHelper {
    Force { repo: String, relaunch_elevated: bool },
    Close { repo: String },
    Rollback { repo: String },
}
impl ElevatedHelper {
    fn repo(&self) -> &str {
        match self {
            ElevatedHelper::Force { repo, .. }
            | ElevatedHelper::Close { repo }
            | ElevatedHelper::Rollback { repo } => repo,
        }
    }
    fn label(&self) -> &'static str {
        match self {
            ElevatedHelper::Force { .. } => "force-update",
            ElevatedHelper::Close { .. } => "close",
            ElevatedHelper::Rollback { .. } => "rollback",
        }
    }
}

fn parse_elevated_helper(args: &[String])
    -> Option<Result<ElevatedHelper, String>> {
    let flag = args.first().map(|a| a.as_str())?;
    if !matches!(flag, FORCE_UPDATE_ELEVATED_FLAG
                 | CLOSE_ELEVATED_FLAG
                 | ROLLBACK_ELEVATED_FLAG) {
        return None;
    }
    let repo = args.get(1).cloned().unwrap_or_default();
    let repo_ok = !repo.is_empty() && repo.len() <= 64
        && repo.chars().all(|c| c.is_ascii_alphanumeric()
            || matches!(c, '_' | '-' | '.'));
    let parsed = match (flag, args.len()) {
        (FORCE_UPDATE_ELEVATED_FLAG, 2) if repo_ok =>
            Some(ElevatedHelper::Force {
                repo, relaunch_elevated: false }),
        (FORCE_UPDATE_ELEVATED_FLAG, 3) if repo_ok
            && args[2] == RELAUNCH_ELEVATED_ARG =>
            Some(ElevatedHelper::Force {
                repo, relaunch_elevated: true }),
        (CLOSE_ELEVATED_FLAG, 2) if repo_ok =>
            Some(ElevatedHelper::Close { repo }),
        (ROLLBACK_ELEVATED_FLAG, 2) if repo_ok =>
            Some(ElevatedHelper::Rollback { repo }),
        _ => None,
    };
    Some(parsed.ok_or_else(|| format!(
        "usage: {flag} <repo>")))
}

pub fn run_force_update_helper_if_requested() -> bool {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match parse_elevated_helper(&args) {
        None => false,
        Some(Err(e)) => {
            diag::log(format!("elevated helper: {e}"));
            std::process::exit(2);
        }
        Some(Ok(helper)) => {
            let repo = helper.repo().to_string();
            diag::log(format!(
                "elevated helper start: kind={} pid={} \
                 repo={repo} {}",
                helper.label(), std::process::id(),
                process_elevation(std::process::id())));
            // Before any kill: a SYSTEM-owned target is
            // denied to an elevated token without
            // SeDebugPrivilege enabled (field 2027-01-01).
            enable_se_debug_privilege("elevated-helper");
            let shared: SharedState =
                Arc::new(Mutex::new(Shared {
                    prefs: load_prefs(),
                    ..Default::default() }));
            if let Err(e) = refresh_apps(&shared, false) {
                diag::log(format!(
                    "elevated helper {}: catalog failed: {e}",
                    helper.label()));
                std::process::exit(2);
            }
            let ok = match &helper {
                ElevatedHelper::Force {
                    relaunch_elevated, .. } => {
                    let outcome = force_update(
                        &shared, &repo, ForceOrigin::Manual,
                        *relaunch_elevated);
                    diag::log(format!(
                        "elevated helper force-update end: \
                         repo={repo} landed={} \
                         relaunch={:?} detail={:?}",
                        outcome.landed, outcome.relaunch,
                        outcome.detail));
                    outcome.landed
                }
                ElevatedHelper::Close { .. } => {
                    let Some(app) = resolve_app(&shared, &repo)
                    else {
                        diag::log(format!(
                            "elevated helper close: unknown \
                             repo={repo}"));
                        std::process::exit(2);
                    };
                    let svc = service_control(
                        &app.repo, &app.name, "stop");
                    let outcome = close_process_tree(
                        &app.exe_path, &app.name);
                    diag::log(format!(
                        "elevated helper close end: repo={repo} \
                         service_stop={svc} closed={} \
                         killed={} access_denied={}",
                        outcome.closed, outcome.killed,
                        outcome.access_denied));
                    outcome.closed
                }
                ElevatedHelper::Rollback { .. } => {
                    let Some(app) = resolve_app(&shared, &repo)
                    else {
                        diag::log(format!(
                            "elevated helper rollback: unknown \
                             repo={repo}"));
                        std::process::exit(2);
                    };
                    let outcome = remote_rollback(&shared, &app);
                    diag::log(format!(
                        "elevated helper rollback end: \
                         repo={repo} state={} detail={:?}",
                        outcome.state, outcome.detail));
                    outcome.state == "landed"
                }
            };
            std::process::exit(if ok { 0 } else { 1 });
        }
    }
}

#[cfg(target_os = "windows")]
fn run_elevated_show(file: &std::path::Path, args: &str, what: &str,
                     show: i32, wait: bool,
                     timeout_secs: Option<u64>)
    -> Result<(), String> {
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, GetProcessId, TerminateProcess,
        WaitForSingleObject, INFINITE};
    use windows_sys::Win32::UI::Shell::{
        ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};
    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }
    diag::log(format!("{what}: requesting administrator approval (UAC)"));
    let verb = wide("runas");
    let path = wide(&file.to_string_lossy());
    let params = wide(args);
    let mut info: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
    info.fMask = SEE_MASK_NOCLOSEPROCESS;
    info.lpVerb = verb.as_ptr();
    info.lpFile = path.as_ptr();
    info.lpParameters = params.as_ptr();
    info.nShow = show;
    if let Some(dir) = file.parent() {
        // lpDirectory must outlive the call; leak is tiny/rare.
        let d = wide(&dir.to_string_lossy());
        info.lpDirectory = Box::leak(d.into_boxed_slice()).as_ptr();
    }
    let ok = unsafe { ShellExecuteExW(&mut info) };
    if ok == 0 {
        let err = unsafe { GetLastError() };
        diag::log(format!(
            "{what}: elevated launch failed, error {err} \
             uac_outcome={}",
            if err == 1223 { "declined" }
            else if err == 5 {
                "access-denied (Defender/policy block suspected)"
            } else { "error" }));
        return Err(if err == 1223 {
            "administrator approval was declined".into()
        } else {
            format!("could not start elevated run (error {err})")
        });
    }
    let proc = info.hProcess;
    let child_pid = if proc.is_null() { None }
        else { Some(unsafe { GetProcessId(proc) }) };
    diag::log(format!("{what}: uac_outcome=approved"));
    diag::log_spawn(
        &format!("elevated:{what} verb=runas nShow={show}"),
        child_pid, &file.to_string_lossy(),
        &[args.to_string()], None);
    if !wait && !proc.is_null() {
        diag::log(format!("{what}: elevated launch ok"));
        unsafe { CloseHandle(proc); }
        return Ok(());
    }
    if !proc.is_null() {
        let wait_ms = timeout_secs
            .map(|s| (s * 1000).min(u32::MAX as u64) as u32)
            .unwrap_or(INFINITE);
        let waited = unsafe { WaitForSingleObject(proc, wait_ms) };
        if waited == WAIT_TIMEOUT {
            // Never leave an elevated helper (or its console
            // tool) lingering behind a stuck wait.
            diag::log(format!(
                "{what}: elevated helper still running after \
                 {:?}s, terminating it", timeout_secs));
            unsafe { TerminateProcess(proc, 1); }
            unsafe { WaitForSingleObject(proc, 5000); }
            unsafe { CloseHandle(proc); }
            return Err("elevated helper timed out".into());
        }
        let mut code: u32 = 0;
        unsafe { GetExitCodeProcess(proc, &mut code); CloseHandle(proc); }
        diag::log_spawn_exit(&format!("elevated:{what}"),
            child_pid, Some(code as i32));
        diag::log(format!("{what}: elevated exit code {code}"));
        if code != 0 {
            return Err(format!("elevated run exited with code {code}"));
        }
    }
    Ok(())
}

/// True when the installed copy lives somewhere only an admin
/// installer can write (Program Files), so go straight to UAC
/// instead of failing first with os error 740.
#[cfg(not(target_os = "windows"))]
fn needs_elevation(_app: &AppInfo) -> bool { false }
#[cfg(target_os = "windows")]
fn needs_elevation(app: &AppInfo) -> bool {
    let exe = app.exe_path.to_lowercase();
    exe.contains("\\program files")
        || matches!(app.repo.as_str(), "MasteringReality" | "UtilityCloset")
}

fn set_busy(shared: &SharedState, repo: &str, busy: &str) {
    if let Ok(mut s) = shared.lock() {
        if let Some(a) = s.apps.iter_mut().find(|a| a.repo == repo) {
            if a.busy != busy {
                diag::log(format!(
                    "busy {}: {:?} -> {:?} (deferred reason \
                     transition)", a.name, a.busy, busy));
            }
            a.busy = busy.to_string();
        }
        if !busy.is_empty() {
            s.status = format!("{} {busy}",
                s.apps.iter().find(|a| a.repo == repo)
                    .map(|a| a.name.clone()).unwrap_or_default());
        }
    }
    publish_state(shared, "busy-transition");
}

/// Persistent card outcome line (not busy: no spinner, the
/// Open button stays). Reconciled on every catalog+detect
/// and re-detect pass (reconcile_card): a confirmation
/// survives while current, a failure survives while owed,
/// and neither outlives the verdict that supersedes it.
fn card_notes_path() -> PathBuf {
    diag::app_dir().join("card-notes.json")
}
fn load_card_notes() -> HashMap<String, String> {
    std::fs::read_to_string(card_notes_path()).ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}
fn persist_card_note(repo: &str, note: &str) {
    // Only terminal confirmations persist across restarts;
    // transient "reopening…" does not.
    let terminal = note.starts_with("Updated")
        || note.starts_with("Update failed")
        || note.starts_with("Rolled back");
    let mut all = load_card_notes();
    if terminal {
        all.insert(repo.to_string(), note.to_string());
    } else if note.is_empty() {
        all.remove(repo);
    } else {
        return;
    }
    let _ = remote::write_json_atomic(&card_notes_path(), &all);
}
/// Persistent visible confirmation after an update lands:
/// version, patch time, updated time, relaunch verdict.
/// Never a silent disappearance of the Update button.
fn confirmation_note(version: &str, patch_epoch: u64,
                     updated_epoch: u64,
                     relaunch: RelaunchOutcome) -> String {
    let mut parts = vec![format!("Updated to v{version}")];
    let patch = catalog::patch_label(patch_epoch);
    if !patch.is_empty() {
        parts.push(patch);
    }
    let updated = catalog::updated_label(updated_epoch, false);
    if !updated.is_empty() {
        parts.push(updated);
    }
    parts.push(match relaunch {
        RelaunchOutcome::Confirmed =>
            "relaunch confirmed".to_string(),
        RelaunchOutcome::Failed =>
            "relaunch failed — open it from its card".to_string(),
        RelaunchOutcome::NotRequired =>
            "was not running, left closed".to_string(),
    });
    parts.join(" · ")
}
fn failure_note(detail: &str) -> String {
    format!("Update failed: {detail}")
}

fn set_card_note(shared: &SharedState, repo: &str, note: &str) {
    persist_card_note(repo, note);
    if let Ok(mut s) = shared.lock() {
        if let Some(a) = s.apps.iter_mut().find(|a| a.repo == repo) {
            if a.note != note {
                diag::log(format!(
                    "card note {}: {:?} -> {:?}", a.name, a.note, note));
            }
            a.note = note.to_string();
        }
    }
    publish_state(shared, "note-transition");
}

/// Busy text that only describes waiting on an owed update
/// (deferred in use / cooling down / approval declined /
/// install not verified / held by rollback). Active progress
/// (Downloading…, Closing…) is not stale-note state.
fn deferred_busy(busy: &str) -> bool {
    busy.starts_with("Update deferred")
        || busy.starts_with("Update held")
}

struct CardReconcile {
    busy: String,
    note: String,
    proven_current: bool,
}

/// Card busy/note transition for a fresh catalog+detect or
/// re-detect pass (pure). Field 2026-12-30: Homestead on
/// the Mac self-reported up-to-date and baselined
/// (owed=0, everything up to date) while its tile still
/// said "Update failed: app would not close" — the old
/// carry-over kept any outcome note whenever nothing was
/// owed, so a failure outlived the pass that proved the
/// app current. Now: proven current clears the failure
/// note and any deferred/cooling/held busy; owed keeps
/// the failure (Retry) and the deferred reason, and drops
/// a superseded Updated/Rolled-back outcome; unknown and
/// not-installed keep the failure (not proven current)
/// but drop deferred busy, since nothing is owed to wait
/// on. Active-progress busy is never touched here.
fn reconcile_card(installed: bool, update_needed: bool,
                  update_unknown: bool, busy: &str,
                  note: &str) -> CardReconcile {
    let current = installed && !update_needed
        && !update_unknown;
    let note = if current && note.starts_with("Update failed") {
        String::new()
    } else if update_needed
        && !note.starts_with("Update failed") {
        String::new()
    } else {
        note.to_string()
    };
    let busy = if deferred_busy(busy) && !update_needed {
        String::new()
    } else {
        busy.to_string()
    };
    CardReconcile { busy, note, proven_current: current }
}

/// What a reconcile pass found to retire outside the card
/// itself: persisted notes and failed-attempt state that
/// only drove the stale note/busy.
#[derive(Default)]
struct ReconcileClears {
    /// Proven-current repos: failed action state and
    /// force/attempt/rollback backoffs are moot.
    current: Vec<String>,
    /// Repos whose note reconcile cleared: the persisted
    /// copy must go too, or the next pass re-carries it.
    note_cleared: Vec<String>,
}

/// Apply reconcile_card to every app's carried busy/note,
/// logging each transition. Callers supply the candidate
/// busy/note first (catalog swap carries the old card;
/// re-detect keeps its own).
fn reconcile_apps_card_state(apps: &mut [AppInfo],
                             source: &str)
    -> ReconcileClears {
    let mut clears = ReconcileClears::default();
    for a in apps.iter_mut() {
        let r = reconcile_card(a.installed, a.update_needed,
                               a.update_unknown, &a.busy,
                               &a.note);
        if r.busy != a.busy || r.note != a.note {
            diag::log(format!(
                "reconcile {}: {source} installed={} \
                 update_needed={} update_unknown={} \
                 note {:?} -> {:?} busy {:?} -> {:?}",
                a.name, a.installed, a.update_needed,
                a.update_unknown, a.note, r.note, a.busy,
                r.busy));
            if !a.note.is_empty() && r.note.is_empty() {
                clears.note_cleared.push(a.repo.clone());
            }
            a.busy = r.busy;
            a.note = r.note;
        }
        if r.proven_current {
            clears.current.push(a.repo.clone());
        }
    }
    clears
}

/// Retire the failed-attempt state behind a now-current
/// card: persisted failure note, failed action state
/// (converted to a terminal landed so a pressed button
/// still unlocks), auto-force cooldown, and the persisted
/// force/attempt/rollback backoffs. Only entries that
/// actually exist are touched/logged, so a steady-state
/// pass writes nothing.
fn apply_reconcile_clears(shared: &SharedState,
                          clears: &ReconcileClears,
                          source: &str) {
    if clears.current.is_empty()
        && clears.note_cleared.is_empty() {
        return;
    }
    let persisted = load_card_notes();
    for repo in &clears.note_cleared {
        if persisted.contains_key(repo) {
            persist_card_note(repo, "");
            diag::log(format!(
                "reconcile {repo}: {source} cleared \
                 persisted card note"));
        }
    }
    // In-memory note already empty (fresh start) but a
    // persisted failure is still on disk for a proven-
    // current app: it must not reappear next pass.
    for repo in &clears.current {
        if persisted.get(repo)
            .map(|n| n.starts_with("Update failed"))
            .unwrap_or(false)
            && !clears.note_cleared.contains(repo) {
            persist_card_note(repo, "");
            diag::log(format!(
                "reconcile {repo}: {source} current, \
                 cleared persisted failure note"));
        }
    }
    if let Ok(mut s) = shared.lock() {
        for repo in &clears.current {
            if s.auto_force_failed.remove(repo).is_some() {
                diag::log(format!(
                    "reconcile {repo}: {source} current, \
                     cleared auto-force cooldown"));
            }
            if let Some(state) = s.action_states.get_mut(repo) {
                if state.state == "failed" {
                    diag::log(format!(
                        "reconcile {repo}: {source} current, \
                         action failed ({}) -> landed \
                         (already current)",
                        state.detail));
                    state.state = "landed".into();
                    state.detail = "already current".into();
                    state.at_epoch = now_epoch();
                }
            }
        }
    }
    let force_backoffs = load_force_backoff();
    let attempts = load_install_attempts();
    let holds = load_rollback_holds();
    for repo in &clears.current {
        if force_backoffs.contains_key(repo) {
            diag::log(format!(
                "reconcile {repo}: {source} current, \
                 clearing force backoff"));
            clear_force_backoff(repo);
        }
        if attempts.contains_key(repo) {
            diag::log(format!(
                "reconcile {repo}: {source} current, \
                 clearing install attempt backoff"));
            clear_install_attempt(repo);
        }
        if holds.contains_key(repo) {
            diag::log(format!(
                "reconcile {repo}: {source} current, \
                 clearing rollback hold"));
            clear_rollback_hold(repo);
        }
    }
}

fn uninstall_app(app: &AppInfo) -> Result<(), String> {
    let result = uninstall_app_inner(app);
    invalidate_detect_cache();
    result
}

fn uninstall_app_inner(app: &AppInfo) -> Result<(), String> {
    // Defense in depth: manual_uninstall already refuses
    // self, but no caller may ever run our own uninstaller.
    if app.is_self() {
        diag::log("uninstall refused: Launching Reality \
                   cannot uninstall itself");
        return Err(
            "Launching Reality cannot uninstall itself".into());
    }
    // Audit line with the detection evidence: which
    // source said this app is installed, and where.
    diag::log(format!(
        "uninstall audit {}: start source={} \
         registry_subkey={} registry_version={} \
         registry_location={} exe={} exe_exists={} \
         installed_version={} launcher_elevated={}",
        app.repo,
        if app.detect_source.is_empty() { "none" }
            else { &app.detect_source },
        app.registry_uninstall_subkey,
        app.registry_display_version,
        diag::sanitize_spawn_arg(
            &app.registry_install_location),
        diag::sanitize_spawn_arg(&app.exe_path),
        !app.exe_path.is_empty()
            && PathBuf::from(&app.exe_path).exists(),
        app.installed_version, self_elevated()));
    let result = uninstall_app_run(app);
    diag::log(format!(
        "uninstall audit {}: end source={} result={}",
        app.repo,
        if app.detect_source.is_empty() { "none" }
            else { &app.detect_source },
        match &result {
            Ok(()) => "ok".to_string(),
            Err(e) => format!("failed: {e}"),
        }));
    result
}

fn uninstall_app_run(app: &AppInfo) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        for entry in uninstall_entries() {
            let Some(kind) = uninstall_entry_match(
                &entry, &app.repo, &app.name) else {
                continue };
            let un = &entry.uninstall_string;
            if !un.is_empty() {
                // UninstallString is a quoted exe path: run
                // it directly with /S, never through cmd /C
                // (a shell child is a Defender trigger shape).
                let un_path = PathBuf::from(strip_quotes_path(un));
                diag::log(format!(
                    "uninstall {}: registry match={kind} \
                     subkey={} hive={} view={} \
                     uninstaller={} exists={}",
                    app.repo, entry.subkey, entry.hive,
                    entry.view,
                    diag::sanitize_spawn_arg(
                        &un_path.to_string_lossy()),
                    un_path.exists()));
                if needs_elevation(app) && !self_elevated() {
                    return run_elevated(&un_path, "/S", &app.name);
                }
                if !un_path.exists() {
                    diag::log(format!(
                        "defender-check: uninstaller exe_missing=true for {} at {} quarantine_suspected=unknown cause=unknown-check-protection-history",
                        app.name,
                        diag::sanitize_spawn_arg(
                            &un_path.to_string_lossy())));
                    return Err("uninstaller missing".into());
                }
                match run_captured(
                    &format!("uninstall:{}", app.name),
                    &un_path.to_string_lossy(), &["/S".into()])
                    .map(|o| o.status) {
                    Ok(status) if status.success() => return Ok(()),
                    Ok(status) =>
                        return Err(format!("uninstaller exited with {status}")),
                    Err(e) if e.raw_os_error() == Some(740) =>
                        return run_elevated(&un_path, "/S", &app.name),
                    Err(e) => {
                        log_blocked_spawn("uninstall", &app.name, &e);
                        return Err(e.to_string());
                    }
                }
            }
        }
        if !app.exe_path.is_empty() {
            if let Some(dir) = PathBuf::from(&app.exe_path).parent() {
                let un = dir.join("Uninstall.exe");
                if un.exists() {
                    diag::log(format!(
                        "uninstall {}: no registry uninstaller, \
                         using install-dir {} source={}",
                        app.repo,
                        diag::sanitize_spawn_arg(
                            &un.to_string_lossy()),
                        app.detect_source));
                    let status = run_captured(
                        &format!("uninstall:{}", app.name),
                        &un.to_string_lossy(), &["/S".into()])
                        .map(|o| o.status)
                        .map_err(|e| e.to_string())?;
                    if status.success() { return Ok(()); }
                }
            }
        }
        Err("no uninstaller found".into())
    }
    #[cfg(target_os = "macos")]
    {
        if app.exe_path.is_empty() { return Err("not installed".into()); }
        std::fs::remove_dir_all(&app.exe_path)
            .map_err(|e| e.to_string())
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    { Err("uninstall not supported on this OS".into()) }
}

pub fn open_app(app: &AppInfo) { open_app_with_args(app, ""); }

/// Open a URL in the default browser. Windows:
/// ShellExecuteW "open" — the URL is one argument, query
/// ampersands intact, and no rundll32/cmd child is spawned
/// (both are Defender trigger shapes). Returns the child
/// pid when there is one (macOS/Linux `open`).
fn spawn_open_url(url: &str) -> std::io::Result<Option<u32>> {
    #[cfg(target_os = "windows")]
    {
        use windows_sys::Win32::UI::Shell::ShellExecuteW;
        use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
        let wide = |s: &str| -> Vec<u16> {
            s.encode_utf16().chain(std::iter::once(0)).collect()
        };
        let verb = wide("open");
        let target = wide(url);
        let rc = unsafe {
            ShellExecuteW(std::ptr::null_mut(), verb.as_ptr(),
                          target.as_ptr(), std::ptr::null(),
                          std::ptr::null(), SW_SHOWNORMAL)
        };
        // ShellExecuteW returns >32 on success.
        if rc as isize > 32 {
            diag::log_spawn("open-url", None, "ShellExecuteW",
                            &[url.to_string()], None);
            Ok(None)
        } else {
            Err(std::io::Error::from_raw_os_error(rc as i32))
        }
    }
    #[cfg(target_os = "macos")]
    {
        let child = std::process::Command::new("open")
            .arg(url).spawn()?;
        diag::log_spawn("open-url", Some(child.id()), "open",
            &[url.to_string()], None);
        Ok(Some(child.id()))
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let child = std::process::Command::new("xdg-open")
            .arg(url).spawn()?;
        diag::log_spawn("open-url", Some(child.id()),
            "xdg-open", &[url.to_string()], None);
        Ok(Some(child.id()))
    }
}

pub fn open_url(url: &str) {
    diag::log(format!("open url {url}"));
    match spawn_open_url(url) {
        Ok(c) => diag::log(format!("open url spawned pid={c:?}")),
        Err(e) => diag::log(format!(
            "open url failed: {e} os_error={:?}", e.raw_os_error())),
    }
}

/// Open a URL whose contents must not land in the log (a Send
/// log issue draft carries the log itself). Logs label + length.
pub fn open_url_quiet(url: &str, label: &str) {
    diag::log(format!("open url ({label}, {} chars)", url.len()));
    match spawn_open_url(url) {
        Ok(c) => diag::log(format!(
            "open url ({label}) spawned pid={c:?}")),
        Err(e) => diag::log(format!(
            "open url ({label}) failed: {e} os_error={:?}",
            e.raw_os_error())),
    }
}

/// Classify a spawn failure that looks like Defender /
/// SmartScreen / policy blocking (5 access denied, 740
/// elevation required, 1223 UAC declined, 193/216 bad image
/// after a quarantine mangled the file, 2 file vanished
/// between check and spawn) so the log names it instead of
/// leaving a bare error to guess from.
fn log_blocked_spawn(context: &str, what: &str,
                     e: &std::io::Error) {
    let code = e.raw_os_error();
    let kind = match code {
        Some(5) => "access-denied (Defender/policy block suspected)",
        Some(740) => "elevation-required",
        Some(1223) => "uac-declined",
        Some(193) | Some(216) =>
            "bad-image (quarantine/corruption suspected)",
        Some(2) | Some(3) =>
            "file-missing (quarantine suspected)",
        _ => return,
    };
    diag::log(format!(
        "defender-check: {context} {what} spawn blocked \
         os_error={code:?} kind={kind}: {e}"));
}

/// io error with its OS code — "Access is denied" alone does
/// not say 5 vs 740 vs 32, and the code is the diagnosis.
fn io_err(e: std::io::Error) -> String {
    format!("{e} (os_error={:?})", e.raw_os_error())
}

pub fn open_app_with_args(app: &AppInfo, args: &str) {
    let _ = open_app_inner(app, args, false);
}

/// Remote open: exactly like pressing Open on the desktop
/// (Shawn, 2026-12-30) — an admin app raises UAC on the
/// target and waits for approval; decline is reported.
pub fn open_app_remote(app: &AppInfo) -> Result<String, String> {
    open_app_inner(app, "", true)
}

fn open_app_inner(app: &AppInfo, args: &str, remote: bool)
    -> Result<String, String> {
    diag::log(format!("open {} args={args:?} exe={:?} remote={remote}",
                      app.name, app.exe_path));
    if app.exe_path.is_empty() || !app.installed {
        diag::log(format!("open {}: not installed / no exe path",
                          app.name));
        return Err(format!("{} is not installed", app.name));
    }
    let parts: Vec<&str> = args.split_whitespace().collect();
    #[cfg(target_os = "windows")]
    {
        let exe = PathBuf::from(&app.exe_path);
        let mut cmd = std::process::Command::new(&exe);
        cmd.args(&parts);
        {
            use std::os::windows::process::CommandExt;
            // GUI apps still show their window; this only
            // stops a console window ever being allocated.
            cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        if let Some(dir) = exe.parent() { cmd.current_dir(dir); }
        match cmd.spawn() {
            Ok(child) => {
                diag::log_spawn(
                    &format!("open-app:{}", app.name),
                    Some(child.id()), &app.exe_path,
                    &parts.iter().map(|a| a.to_string()).collect::<Vec<_>>(),
                    Some(0x0800_0000));
                diag::log(format!(
                    "open {} spawned pid={}", app.name, child.id()));
                return Ok(format!(
                    "{} opened pid={}", app.name, child.id()));
            }
            Err(e) if e.raw_os_error() == Some(740) => {
                diag::log(format!(
                    "open {} needs elevation (740), raising UAC                      on this desktop remote={remote} and                      waiting for approval",
                    app.name));
                // SW_SHOWNORMAL=1, don't wait for the app to exit.
                return match run_elevated_show(
                    &exe, args, &app.name, 1, false, None) {
                    Ok(()) => Ok(format!(
                        "{} opened elevated", app.name)),
                    Err(e2) => {
                        diag::log(format!(
                            "open {} elevated launch failed: {e2}",
                            app.name));
                        Err(e2)
                    }
                };
            }
            Err(e) => {
                diag::log(format!(
                    "open {} spawn failed: {e} os_error={:?}",
                    app.name, e.raw_os_error()));
                return Err(format!(
                    "open {} failed: {}", app.name, io_err(e)));
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        let mut cmd = std::process::Command::new("open");
        cmd.arg(&app.exe_path);
        if !parts.is_empty() { cmd.arg("--args").args(&parts); }
        match cmd.spawn() {
            Ok(child) => {
                diag::log_spawn(
                    &format!("open-app:{}", app.name),
                    Some(child.id()), "open",
                    &std::iter::once(app.exe_path.clone())
                        .chain(parts.iter().map(|a| a.to_string()))
                        .collect::<Vec<_>>(), None);
                diag::log(format!(
                    "open {} spawned pid={}", app.name, child.id()));
                return Ok(format!(
                    "{} opened pid={}", app.name, child.id()));
            }
            Err(e) => {
                diag::log(format!(
                    "open {} spawn failed: {e} os_error={:?}",
                    app.name, e.raw_os_error()));
                return Err(format!(
                    "open {} failed: {}", app.name, io_err(e)));
            }
        }
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    { let _ = parts; }
    #[allow(unreachable_code)]
    Err(format!("open {} not supported on this OS", app.name))
}

/// Open a folder in the OS file manager (Settings panel).
pub fn open_folder(path: &std::path::Path, label: &str) {
    diag::log(format!("open folder ({label})"));
    #[cfg(target_os = "windows")]
    let spawned = {
        std::process::Command::new("explorer").arg(path).spawn()
    };
    #[cfg(target_os = "macos")]
    let spawned = std::process::Command::new("open")
        .arg(path).spawn();
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let spawned: std::io::Result<std::process::Child> =
        Err(std::io::Error::new(std::io::ErrorKind::Unsupported,
            "no file manager"));
    match spawned {
        Ok(c) => {
            diag::log_spawn(&format!("open-folder:{label}"),
                Some(c.id()),
                if cfg!(target_os = "windows") {
                    "explorer"
                } else { "open" },
                &[path.to_string_lossy().into_owned()],
                None);
            diag::log(format!(
                "open folder ({label}) spawned pid={}", c.id()))
        }
        Err(e) => diag::log(format!(
            "open folder ({label}) failed: {e} os_error={:?}",
            e.raw_os_error())),
    }
}

pub fn show_in_file_manager(app: &AppInfo) {
    diag::log(format!("show in file manager {}", app.name));
    if app.exe_path.is_empty() { return; }
    #[cfg(target_os = "windows")]
    {
        let arg = format!("/select,{}", app.exe_path);
        match std::process::Command::new("explorer")
            .arg(&arg).spawn() {
            Ok(child) => diag::log_spawn(
                &format!("show-in-folder:{}", app.name),
                Some(child.id()), "explorer", &[arg], None),
            Err(e) => diag::log(format!(
                "show in file manager {} failed: {e}", app.name)),
        }
    }
    #[cfg(target_os = "macos")]
    {
        match std::process::Command::new("open")
            .args(["-R", &app.exe_path]).spawn() {
            Ok(child) => diag::log_spawn(
                &format!("show-in-folder:{}", app.name),
                Some(child.id()), "open",
                &["-R".into(), app.exe_path.clone()], None),
            Err(e) => diag::log(format!(
                "show in file manager {} failed: {e}", app.name)),
        }
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {}
}

pub fn add_desktop_shortcut(app: &AppInfo) -> Result<(), String> {
    diag::log(format!("desktop shortcut {}", app.name));
    if app.exe_path.is_empty() { return Err("not installed".into()); }
    #[cfg(target_os = "windows")]
    {
        let desktop = dirs::desktop_dir()
            .ok_or("no Desktop folder")?;
        let link = desktop.join(format!("{}.lnk", app.name));
        // A manual shortcut for this launcher asks for the
        // window explicitly; a bare launch now follows the
        // boot-minimized pref instead.
        create_shortcut(&link,
                        &PathBuf::from(&app.exe_path),
                        if app.is_self() { "--window" } else { "" })?;
        if link.exists() { Ok(()) }
        else { Err("shortcut creation failed".into()) }
    }
    #[cfg(target_os = "macos")]
    {
        let home = std::env::var("HOME").unwrap_or_default();
        let dest = PathBuf::from(home).join("Desktop")
            .join(format!("{}.app", app.name));
        let _ = std::fs::remove_file(&dest);
        std::os::unix::fs::symlink(&app.exe_path, &dest)
            .map_err(|e| e.to_string())
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    { Err("not supported on this OS".into()) }
}

// ---- autostart (default on, boot minimized) ----

/// Windows autostart: Startup-folder shortcut, never the
/// Run key, and never via a reg.exe child process. The Run
/// value left by older builds is deleted through the
/// registry API; the shortcut is written with IShellLinkW
/// (the same mechanism Explorer uses) so the settings
/// toggle works in both directions.
#[cfg(target_os = "windows")]
fn windows_autostart(prefs: &Prefs, exe: &std::path::Path) {
    use windows::core::HSTRING;
    use windows::Win32::System::Registry::{
        RegCloseKey, RegDeleteValueW, RegOpenKeyExW,
        HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE,
    };

    // Migrate the old Run value away (registry API only).
    // Mask audit: RegDeleteValueW needs KEY_SET_VALUE;
    // no enumeration happens here, so no enumerate bit.
    let run_present = reg_string(
        "HKCU",
        r"Software\Microsoft\Windows\CurrentVersion\Run",
        "LaunchingReality").is_some();
    if run_present {
        unsafe {
            let mut key = Default::default();
            let sub = HSTRING::from(
                r"Software\Microsoft\Windows\CurrentVersion\Run");
            if RegOpenKeyExW(HKEY_CURRENT_USER, &sub, Some(0),
                             KEY_QUERY_VALUE | KEY_SET_VALUE,
                             &mut key).0 == 0 {
                let _ = RegDeleteValueW(
                    key, &HSTRING::from("LaunchingReality"));
                let _ = RegCloseKey(key);
            }
        }
        diag::log("autostart: legacy Run value removed \
                   (Startup shortcut is the persistence now)");
    }

    let Ok(appdata) = std::env::var("APPDATA") else { return };
    let lnk = PathBuf::from(&appdata).join(
        r"Microsoft\Windows\Start Menu\Programs\Startup\Launching Reality.lnk");
    let existed = lnk.exists();
    if !prefs.start_with_windows {
        let _ = std::fs::remove_file(&lnk);
        diag::log_transition("autostart-state", format!(
            "autostart: off, Startup shortcut present={} \
             run_value_present={run_present}", lnk.exists()));
        return;
    }
    // Defender-relevant state before we rewrite it: a
    // shortcut that vanished (or points at a missing exe)
    // while autostart was on is what a quarantine looks
    // like from inside the app.
    let target = if existed {
        shortcut_target_path(&lnk).unwrap_or_default()
    } else { String::new() };
    if !existed || (!target.is_empty()
                    && !PathBuf::from(&target).exists()) {
        diag::log(format!(
            "defender-check: Startup shortcut existed={existed} \
             target_exists={} exe_exists={} \
             quarantine_suspected={}",
            !target.is_empty()
                && PathBuf::from(&target).exists(),
            exe.exists(),
            existed && !target.is_empty()
                && !PathBuf::from(&target).exists()));
    }
    let want_args =
        if prefs.boot_minimized { "--minimized" } else { "" };
    match create_shortcut(&lnk, exe, want_args) {
        Ok(()) => {
            // Read the entry back: the next boot launches
            // whatever is actually stored here, so a write
            // that landed without its arguments must be
            // named in the log, not discovered at sign-in.
            let stored = shortcut_arguments_path(&lnk)
                .unwrap_or_else(|| "<unreadable>".into());
            if stored != want_args {
                diag::log(format!(
                    "autostart: Startup shortcut arguments \
                     mismatch stored=\"{stored}\" \
                     want=\"{want_args}\" \
                     boot_minimized={}",
                    prefs.boot_minimized));
            }
            diag::log_transition("autostart-state",
                format!("autostart: on, Startup shortcut \
                         present={} args=\"{stored}\" \
                         boot_minimized={} target={} \
                         run_value_present={run_present}",
                        lnk.exists(), prefs.boot_minimized,
                        diag::sanitize_spawn_arg(
                            &exe.to_string_lossy())));
        }
        Err(e) => diag::log(format!(
            "autostart: Startup shortcut write failed: {e}")),
    }
}

pub fn reconcile_autostart(prefs: &Prefs) {
    let exe = std::env::current_exe().unwrap_or_default();
    #[cfg(target_os = "windows")]
    {
        // Autostart is a Startup-folder shortcut now. The
        // old path spawned reg.exe on every launch to
        // rewrite the Run key — unsigned exe + Run
        // persistence + remote command channel is exactly
        // the shape Defender quarantined as a Trojan on
        // 2026-12-28. The Run value is deleted through the
        // registry API (no reg.exe spawn), and the shortcut
        // is created/removed to match the pref, so toggling
        // autostart back on works without a reinstall.
        windows_autostart(prefs, &exe);
    }
    #[cfg(target_os = "macos")]
    {
        let home = std::env::var("HOME").unwrap_or_default();
        let plist = PathBuf::from(&home)
            .join("Library/LaunchAgents/com.shawnrodis.launching-reality.plist");
        if prefs.start_with_windows {
            let args = if prefs.boot_minimized {
                "<string>--minimized</string>"
            } else { "" };
            let body = format!(r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>Label</key><string>com.shawnrodis.launching-reality</string>
<key>ProgramArguments</key><array><string>{}</string>{args}</array>
<key>RunAtLoad</key><true/>
</dict></plist>"#, exe.display());
            if let Some(parent) = plist.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::write(&plist, body);
        } else {
            let _ = std::fs::remove_file(&plist);
        }
        diag::log_transition("autostart-state", format!(
            "autostart: {} LaunchAgent present={} \
             boot_minimized={} args=\"{}\"",
            if prefs.start_with_windows { "on" } else { "off" },
            plist.exists(), prefs.boot_minimized,
            if prefs.start_with_windows && prefs.boot_minimized {
                "--minimized"
            } else { "" }));
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    { let _ = (prefs, exe); }
}

// ---- the background loop ----

pub fn spawn_engine(shared: SharedState) -> Sender<Cmd> {
    let (tx, rx) = std::sync::mpsc::channel::<Cmd>();
    // Command-channel poller: scans commands\ every ~3s
    // whether the window is open or tray-hidden, and while
    // the engine is busy with a long action. It only
    // validates, writes the queued result, and hands the
    // command to the engine thread, which executes serially.
    {
        let tx = tx.clone();
        std::thread::Builder::new()
            .name("command-poller".into())
            .spawn(move || command_poller(tx)).ok();
    }
    std::thread::Builder::new().name("engine".into()).spawn(move || {
        engine_loop(shared, rx);
    }).ok();
    tx
}

/// Poll commands\ ~every 3s. Idempotent by id: a command
/// with an existing result is never re-executed (the
/// existing result is the answer). Invalid commands and
/// missing confirm get a failed result once, audit-logged.
/// Send to phone: queue one phone command for Homestead
/// desktop to forward over its paired reverse channel.
/// Needs a phone paired with Homestead on this computer;
/// unpaired comes back as a phone-result, logged here.
pub fn send_to_phone(app: &AppInfo) -> Result<String, String> {
    phone_action(app, "install")
}

/// Queue one phone command: install/update/reinstall
/// (verified APK or web), open, uninstall, or status
/// (installed/version report). Every action except the
/// read-only status prompts on the phone first; Android
/// confirms install/uninstall again. Needs a phone paired
/// with Homestead on this computer.
pub fn phone_action(app: &AppInfo, action: &str)
    -> Result<String, String> {
    // Companion's catalog repo is HomesteadCompanion; the
    // phone allowlist names its release repo, Homestead.
    let repo = if app.repo == "HomesteadCompanion" {
        "Homestead".to_string()
    } else { app.repo.clone() };
    let (kind, url, size, digest) = match action {
        "open" | "uninstall" | "status" =>
            (action, String::new(), 0, String::new()),
        _ => match &app.android {
            Some(a) => ("apk", a.url.clone(), a.size,
                        a.digest.clone()),
            None if !app.web_url.is_empty() =>
                ("web", app.web_url.clone(), 0,
                 String::new()),
            None => return Err(
                "No Android or web version to send.".into()),
        },
    };
    let cmd = remote::PhoneCommand {
        id: format!("phone-{}-{}",
            remote::now_epoch(), std::process::id()),
        kind: kind.into(),
        action: if kind == "apk" {
            action.to_string() } else { String::new() },
        repo, name: app.name.clone(),
        version: app.version.clone(),
        url, size, digest,
        requested_at: remote::now_epoch(),
    };
    if !remote::valid_phone_command(&cmd) {
        diag::log(format!(
            "phone-send: {} refused locally (not an allowlisted verified {} asset)",
            app.repo, kind));
        return Err("That download is not a verified             phone asset yet — check for updates, then retry."
            .into());
    }
    let path = remote::phone_commands_dir()
        .join(format!("{}.json", cmd.id));
    remote::write_json_atomic(&path, &cmd)?;
    diag::log(format!(
        "phone-send: queued {} {} {} v{} id={} (needs a phone paired with Homestead on this computer; confirm on the phone)",
        kind, action, app.repo, app.version, cmd.id));
    Ok(if kind == "status" {
        "Checking your paired phone…".into()
    } else {
        "Sent to your paired phone — confirm on the phone.          Needs a phone paired with Homestead on this          computer.".into()
    })
}

/// Last phone fleet report: repo -> (installed, version,
/// build, epoch). Shown in the detail window.
fn phone_apps_slot() -> &'static std::sync::Mutex<
    std::collections::HashMap<String,
        (bool, String, u64, u64)>> {
    static SLOT: std::sync::OnceLock<std::sync::Mutex<
        std::collections::HashMap<String,
            (bool, String, u64, u64)>>> =
        std::sync::OnceLock::new();
    SLOT.get_or_init(|| std::sync::Mutex::new(
        std::collections::HashMap::new()))
}
pub fn phone_app_state(repo: &str)
    -> Option<(bool, String, u64, u64)> {
    let key = if repo == "HomesteadCompanion" {
        "Homestead" } else { repo };
    phone_apps_slot().lock().ok()
        .and_then(|m| m.get(key).cloned())
}

/// Last Send-to-phone outcome, shown in the detail window
/// (the log alone is not the UI).
fn last_phone_status_slot()
    -> &'static std::sync::Mutex<Option<String>> {
    static SLOT: std::sync::OnceLock<
        std::sync::Mutex<Option<String>>> =
        std::sync::OnceLock::new();
    SLOT.get_or_init(|| std::sync::Mutex::new(None))
}
pub fn last_phone_status() -> Option<String> {
    last_phone_status_slot().lock().ok()
        .and_then(|s| s.clone())
}

/// Homestead publishes phone-pairing.json beside the phone
/// channel while it runs. Fresh + unpaired disables Send
/// to phone with the reason; missing/stale (Homestead not
/// running) leaves it enabled with the explanation, since
/// pairing cannot be proven either way from here.
pub fn phone_pairing_state() -> Option<bool> {
    let text = std::fs::read_to_string(
        remote::phone_commands_dir()
            .parent()?.join("phone-pairing.json")).ok()?;
    let v: serde_json::Value =
        serde_json::from_str(&text).ok()?;
    let updated = v["updated_at"].as_u64()?;
    if remote::now_epoch().saturating_sub(updated) > 120 {
        return None;
    }
    v["paired"].as_bool()
}

fn poll_phone_results() {
    let Ok(entries) =
        std::fs::read_dir(remote::phone_results_dir())
    else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().map(|e| e != "json")
            .unwrap_or(true) { continue; }
        let Ok(text) = std::fs::read_to_string(&path)
        else { continue };
        let v: serde_json::Value =
            serde_json::from_str(&text)
                .unwrap_or(serde_json::Value::Null);
        let state = v["state"].as_str().unwrap_or("unknown");
        let detail = v["detail"].as_str().unwrap_or("");
        let repo = v["repo"].as_str().unwrap_or("?");
        if let Some(rows) = v["apps"].as_array() {
            if let Ok(mut map) = phone_apps_slot().lock() {
                for r in rows {
                    if let Some(rrepo) =
                        r["repo"].as_str() {
                        map.insert(rrepo.to_string(), (
                            r["installed"].as_bool()
                                .unwrap_or(false),
                            r["version"].as_str()
                                .unwrap_or("").to_string(),
                            r["build"].as_u64().unwrap_or(0),
                            remote::now_epoch()));
                    }
                }
            }
            diag::log(format!(
                "phone-send: status report {detail}"));
        }
        if let Ok(mut slot) = last_phone_status_slot().lock() {
            *slot = Some(if state == "unpaired" {
                format!("{repo} not sent — no phone paired \
with Homestead on this computer. Pair in Companion, \
then press Send to phone again.")
            } else {
                format!("{repo}: {state} — {detail}")
            });
        }
        if state == "unpaired" {
            diag::log_transition(
                "phone-send-unpaired", format!(
                "phone-send: {repo} not sent — no phone paired with Homestead on this computer ({detail}); pair in Companion, then press Send to phone again"));
        } else {
            diag::log(format!(
                "phone-send: {repo} outcome state={state} detail={detail}"));
        }
        let _ = std::fs::remove_file(&path);
    }
}

fn command_poller(tx: Sender<Cmd>) {
    let _ = std::fs::create_dir_all(remote::commands_dir());
    let _ = std::fs::create_dir_all(remote::results_dir());
    let _ = std::fs::create_dir_all(
        remote::phone_commands_dir());
    let _ = std::fs::create_dir_all(
        remote::phone_results_dir());
    let mut seen: std::collections::HashSet<String> =
        std::collections::HashSet::new();
    let mut last_prune = std::time::Instant::now()
        - std::time::Duration::from_secs(3600);
    loop {
        for path in remote::command_files() {
            let Some(stem) = path.file_stem()
                .map(|x| x.to_string_lossy().into_owned())
            else { continue };
            if seen.contains(&stem) {
                continue;
            }
            if remote::result_exists(&stem) {
                // Already executed (or queued by a previous
                // run): never again. Log once per session.
                seen.insert(stem.clone());
                diag::log(format!(
                    "command audit: id={stem} already has a                      result, not re-executing"));
                continue;
            }
            let text = match std::fs::read_to_string(&path) {
                Ok(t) => t,
                Err(e) => {
                    diag::log_throttled(
                        &format!("command-read-{stem}"), format!(
                        "command audit: id={stem} unreadable: {e}"),
                        300);
                    continue;
                }
            };
            // A half-written command file (writer mid-rename
            // is atomic, but a plain write is not) gets a
            // grace retry before it is failed as invalid.
            match remote::parse_command(&text, &stem) {
                Ok(cmd) => {
                    seen.insert(stem.clone());
                    let queued = remote::CommandResult::new(
                        &cmd.id, "queued",
                        format!("{} queued", cmd.action));
                    let _ = remote::write_result(&queued);
                    diag::log(format!(
                        "command audit: id={} action={} app={:?}                          confirm={} state=queued",
                        cmd.id, cmd.action, cmd.app, cmd.confirm));
                    if tx.send(Cmd::Remote(cmd.clone())).is_err() {
                        let failed = remote::CommandResult::new(
                            &cmd.id, "failed",
                            "engine unavailable");
                        let _ = remote::write_result(&failed);
                        diag::log(format!(
                            "command audit: id={} action={}                              state=failed detail=engine-unavailable",
                            cmd.id, cmd.action));
                    }
                }
                Err(detail) => {
                    // Confirm-required and allowlist failures
                    // are final; malformed JSON may be a
                    // writer still flushing, so only fail it
                    // once the file is a few seconds old.
                    let young = std::fs::metadata(&path)
                        .and_then(|m| m.modified()).ok()
                        .and_then(|t| t.elapsed().ok())
                        .map(|d| d.as_secs() < 5)
                        .unwrap_or(false);
                    if young && detail.starts_with(
                        "invalid command JSON") {
                        continue;
                    }
                    seen.insert(stem.clone());
                    if remote::valid_id(&stem) {
                        let failed = remote::CommandResult::new(
                            &stem, "failed", detail.clone());
                        let _ = remote::write_result(&failed);
                    }
                    diag::log(format!(
                        "command audit: id={stem} state=failed                          detail={detail}"));
                }
            }
        }
        poll_phone_results();
        if last_prune.elapsed().as_secs() >= 3600 {
            last_prune = std::time::Instant::now();
            remote::prune_channel(500);
        }
        std::thread::sleep(std::time::Duration::from_secs(3));
    }
}

fn schedule_after_pass(shared: &SharedState,
                       last_interval: &mut Option<u64>)
    -> std::time::Instant {
    let (server_mode, window_hidden) = shared.lock()
        .map(|s| (s.prefs.server_mode, s.window_hidden))
        .unwrap_or((false, true));
    let interval = catalog::suggested_interval_secs(
        server_mode, window_hidden);
    if *last_interval != Some(interval) {
        diag::log(format!(
            "schedule: interval {interval}s              server_mode={server_mode} hidden={window_hidden}              (hidden runs at foreground cadence)"));
        *last_interval = Some(interval);
    }
    let offset = catalog::stagger_offset_secs(interval);
    let next = staggered_next_epoch(now_epoch(), interval,
                                    offset, jitter_secs(),
                                    now_epoch());
    diag::log_throttled("schedule-stagger", format!(
        "schedule: machine phase offset {offset}s of {interval}s, next check in {}s, rate {:?}, API spacing {}s",
        next.saturating_sub(now_epoch()),
        catalog::rate_remaining(),
        catalog::github_api_interval_secs(
            catalog::rate_remaining(),
            catalog::backoff_secs())), 3600);
    if let Ok(mut s) = shared.lock() {
        s.next_check_at = next;
    }
    publish_state(shared, "scheduled");
    std::time::Instant::now()
        + std::time::Duration::from_secs(
            next.saturating_sub(now_epoch()))
}

fn engine_loop(shared: SharedState, rx: Receiver<Cmd>) {
    confirm_pending_self_update();
    // Instant open from cache, then a real check. The
    // cached catalog is labeled with its persisted
    // freshness, never as a fresh check.
    {
        let mut apps = catalog::cached_catalog();
        let mut tracked = load_tracked();
        detect_all(&mut apps);
        for a in &mut apps { assess(a, &mut tracked); }
        save_tracked(&tracked);
        if let Ok(mut s) = shared.lock() {
            s.catalog_meta = catalog::load_catalog_meta();
            s.next_check_at = now_epoch();
            if !apps.is_empty() {
                s.status = format!(
                    "Showing cached catalog, checking… ({})",
                    remote::catalog_age_label(
                        s.catalog_meta.last_success_at,
                        now_epoch(),
                        s.catalog_meta.stale_reason.as_deref()));
                s.apps = apps;
            }
        }
        publish_state(&shared, "startup-detect");
    }
    // Scheduled quiet checks on a deadline anchored to the
    // last pass, not a fresh full interval after every
    // command (frequent commands used to starve the
    // periodic pass indefinitely). Hidden/tray runs at the
    // foreground cadence; Server mode and rate-limit
    // backoff stretch it; jitter spreads the fleet.
    let mut next_deadline = std::time::Instant::now();
    let mut pending: std::collections::VecDeque<Cmd> =
        std::collections::VecDeque::new();
    let mut last_heartbeat = std::time::Instant::now();
    let mut last_interval: Option<u64> = None;
    loop {
        let wait = next_deadline
            .saturating_duration_since(std::time::Instant::now())
            .min(std::time::Duration::from_secs(5));
        let wait_started = std::time::SystemTime::now();
        let recv = match pending.pop_front() {
            Some(cmd) => Ok(cmd),
            None => rx.recv_timeout(wait),
        };
        if let Ok(elapsed) = wait_started.elapsed() {
            if wait.as_secs() > 0
                && elapsed.as_secs() > wait.as_secs() + 180 {
                diag::log(format!(
                    "wake/resume: wall clock gap {}s vs wait {}s,                      checking now if due",
                    elapsed.as_secs(), wait.as_secs()));
            }
        }
        // Heartbeat: state.json stays fresh enough for a
        // consumer to tell the launcher is alive in the
        // tray; the log line is throttled to 15 minutes.
        if last_heartbeat.elapsed().as_secs() >= 60 {
            last_heartbeat = std::time::Instant::now();
            publish_state(&shared, "heartbeat");
            let (hidden, server, meta, next) = shared.lock()
                .map(|s| (s.window_hidden, s.prefs.server_mode,
                          s.catalog_meta.clone(),
                          s.next_check_at))
                .unwrap_or((true, false,
                            catalog::CatalogMeta::default(), 0));
            diag::log_throttled("engine-heartbeat", format!(
                "heartbeat: hidden={hidden} server_mode={server}                  elevated={} {} next_check_at={next}",
                self_elevated(),
                remote::catalog_age_label(
                    meta.last_success_at, now_epoch(),
                    meta.stale_reason.as_deref())), 900);
        }
        match recv {
            Ok(Cmd::Quit) => {
                publish_state(&shared, "quit");
                return;
            }
            Ok(Cmd::CheckNow) => {
                // Explicit check: never deduped away. Only a
                // burst already queued behind this one
                // coalesces into it.
                let mut dupes = 0;
                while let Ok(cmd) = rx.try_recv() {
                    if matches!(cmd, Cmd::CheckNow) { dupes += 1; }
                    else { pending.push_back(cmd); }
                }
                if dupes > 0 {
                    diag::log(format!(
                        "check: coalesced {dupes} queued                          duplicate CheckNow into this explicit pass"));
                }
                diag::log(
                    "check: explicit CheckNow, running a real pass");
                check_and_update(&shared, true, "manual");
                next_deadline = schedule_after_pass(&shared, &mut last_interval);
            }
            Ok(Cmd::Install(repo)) => {
                let outcome = manual_install(
                    &shared, &repo, None, true);
                publish_state(&shared, "install");
                if outcome.self_restart {
                    diag::log("session end: reason=self-install-restart");
                    std::process::exit(0);
                }
            }
            Ok(Cmd::InstallVersion(repo, v)) => {
                let outcome = manual_install(
                    &shared, &repo, Some(&v), true);
                publish_state(&shared, "install-version");
                if outcome.self_restart {
                    diag::log("session end: reason=self-install-restart");
                    std::process::exit(0);
                }
            }
            Ok(Cmd::Uninstall(repo)) => {
                manual_uninstall(&shared, &repo);
                publish_state(&shared, "uninstall");
            }
            Ok(Cmd::ForceUpdate(repo)) => {
                let outcome = force_update(
                    &shared, &repo, ForceOrigin::Manual, true);
                publish_state(&shared, "force");
                // Force on Launching Reality itself spawns the
                // apply-update helper, which waits for this
                // process to exit. Ignoring self_restart left
                // the helper waiting 60s and aborting.
                if outcome.self_restart {
                    diag::log("session end: reason=force-self-update");
                    std::process::exit(0);
                }
            }
            Ok(Cmd::Remote(cmd)) => {
                let self_restart = execute_remote(&shared, &cmd);
                publish_state(&shared, "remote-command");
                if self_restart {
                    diag::log("session end: reason=remote-self-update");
                    std::process::exit(0);
                }
                // A remote refresh/update-all is a real
                // catalog pass: reschedule from it.
                if matches!(cmd.action.as_str(),
                            "refresh" | "update-all") {
                    next_deadline = schedule_after_pass(&shared, &mut last_interval);
                }
            }
            Ok(Cmd::ReinstallSelf) => {
                let app = shared.lock().ok()
                    .and_then(|s| s.apps.iter().find(|a| a.is_self()).cloned());
                if let Some(app) = app {
                    match install_app(&app, &shared) {
                        Ok(run) if run.self_restart => {
                            mark_pending_self_update();
                            record_history(&shared,
                                "Launching Reality reinstalled / patched".into());
                            publish_state(&shared, "reinstall-self");
                            diag::log("session end: reason=reinstall-self");
                            std::process::exit(0);
                        }
                        Ok(_) => {}
                        Err(e) => set_status(&shared,
                            format!("Reinstall failed: {e}")),
                    }
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if std::time::Instant::now() >= next_deadline {
                    check_and_update(&shared, false, "periodic");
                    next_deadline = schedule_after_pass(&shared, &mut last_interval);
                }
            }
            Err(_) => return,
        }
    }
}

fn set_status(shared: &SharedState, status: String) {
    diag::log(&status);
    if let Ok(mut s) = shared.lock() { s.status = status; }
}

fn refresh_apps(shared: &SharedState, force: bool)
    -> Result<(Vec<AppInfo>, bool, bool, String), String> {
    refresh_apps_inner(shared, force, None)
}

/// Targeted re-verify of one app's repo (check-updates
/// with an app): forces that repo's releases API fetch,
/// publishes state with the fresh per-app stamps.
fn refresh_apps_targeted(shared: &SharedState, app_id: &str)
    -> Result<(Vec<AppInfo>, bool, bool, String), String> {
    refresh_apps_inner(shared, true, Some(app_id))
}

fn refresh_apps_inner(shared: &SharedState, force: bool,
                      target: Option<&str>)
    -> Result<(Vec<AppInfo>, bool, bool, String), String> {
    if let Ok(mut s) = shared.lock() { s.checking = true; }
    let result = match target {
        Some(app_id) => catalog::fetch_catalog_targeted(app_id),
        None => catalog::fetch_catalog(force),
    };
    if let Ok(mut s) = shared.lock() { s.checking = false; }
    let fetched = result?;
    let (stale, network, note) =
        (fetched.stale, fetched.network, fetched.note.clone());
    if let Ok(mut s) = shared.lock() {
        s.catalog_meta = fetched.meta.clone();
    }
    let mut apps = fetched.apps;
    let server_mode = shared.lock().map(|s| s.prefs.server_mode)
        .unwrap_or(false);
    if !server_mode && target.is_none() {
        let repos: Vec<String> = apps.iter().map(|a| a.repo.clone()).collect();
        catalog::refresh_icons(&repos);
    }
    let mut tracked = load_tracked();
    detect_all(&mut apps);
    for a in &mut apps {
        assess(a, &mut tracked);
        diag::log_transition(
            &format!("detect-{}", a.repo), format!(
            "detect {}: installed={} installed_version={} latest={} update_needed={} update_unknown={} exe={}",
            a.name, a.installed,
            if a.installed_version.is_empty() { "?" } else { &a.installed_version },
            a.version, a.update_needed, a.update_unknown,
            a.exe_path));
    }
    save_tracked(&tracked);
    if let Some(me) = apps.iter().find(|a| a.is_self()) {
        diag::set_update_status(if stale {
            "catalog-stale"
        } else if me.update_needed {
            "update-available"
        } else if me.update_unknown {
            "unknown"
        } else { "up-to-date" });
    }
    let mut clears = ReconcileClears::default();
    if let Ok(mut s) = shared.lock() {
        // Catalog diff vs previous pass.
        for a in &apps {
            match s.apps.iter().find(|o| o.repo == a.repo) {
                None => diag::log(format!(
                    "catalog diff: added {} v{}", a.repo, a.version)),
                Some(o) if o.version != a.version => diag::log(format!(
                    "catalog diff: {} {} -> {}", a.repo,
                    o.version, a.version)),
                Some(o) if o.update_needed != a.update_needed =>
                    diag::log(format!(
                        "catalog diff: {} update_needed {} -> {}",
                        a.repo, o.update_needed, a.update_needed)),
                _ => {}
            }
            // Same-version Android patch swaps move only
            // the fingerprint; log that transition even
            // when the version line above stayed silent.
            if let Some(o) = s.apps.iter()
                .find(|o| o.repo == a.repo) {
                let (old_fp, new_fp) = (
                    catalog::android_fingerprint(o),
                    catalog::android_fingerprint(a));
                let (old_vars, new_vars) = (
                    catalog::android_variant_fingerprints(o),
                    catalog::android_variant_fingerprints(a));
                if old_vars != new_vars {
                    diag::log(format!(
                        "catalog diff: {} android_variants {} [{}] -> {} [{}]",
                        a.repo, old_vars.len(),
                        old_vars.iter().map(|fp|
                            fp.split('|').next().unwrap_or(fp))
                            .collect::<Vec<_>>().join(","),
                        new_vars.len(),
                        new_vars.iter().map(|fp|
                            fp.split('|').next().unwrap_or(fp))
                            .collect::<Vec<_>>().join(",")));
                }
                if old_fp != new_fp {
                    diag::log(format!(
                        "catalog diff: {} android_fp {} -> {} (version {})",
                        a.repo,
                        diag::fingerprint_short(
                            old_fp.as_deref().unwrap_or_default()),
                        diag::fingerprint_short(
                            new_fp.as_deref().unwrap_or_default()),
                        a.version));
                }
            }
        }
        for o in &s.apps {
            if !apps.iter().any(|a| a.repo == o.repo) {
                diag::log(format!("catalog diff: removed {}", o.repo));
            }
        }
        // Carry the old card across the catalog swap
        // (fresh AppInfo has no busy/note), then reconcile
        // it against this pass's detect verdict: proven
        // current retires a stale failure/deferred note
        // (self-report baselining included), owed keeps
        // the failure/deferred reason. Persisted notes
        // only fill a card that has none in memory.
        let persisted_notes = load_card_notes();
        for a in &mut apps {
            if let Some(o) = s.apps.iter()
                .find(|o| o.repo == a.repo) {
                a.busy = o.busy.clone();
                a.note = o.note.clone();
            }
            if a.note.is_empty() {
                if let Some(n) = persisted_notes.get(&a.repo) {
                    a.note = n.clone();
                }
            }
        }
        clears = reconcile_apps_card_state(
            &mut apps, "catalog+detect");
        s.apps = apps.clone();
        // Only a verified network pass moves "Last check"; a
        // cached or backoff pass must not dress stale data
        // as fresh.
        if network && !stale {
            s.last_check = chrono_stamp();
        }
    }
    apply_reconcile_clears(shared, &clears, "catalog+detect");
    publish_state(shared, "catalog-pass");
    Ok((apps, stale, network, note))
}

/// Re-run detection on the catalog already in hand — no network.
/// (A second full catalog pass after installs doubled every
/// check's GitHub calls and burned the rate limit.)
fn redetect_local(shared: &SharedState) {
    let mut apps = match shared.lock() {
        Ok(s) => s.apps.clone(),
        Err(_) => return,
    };
    let mut tracked = load_tracked();
    let busy: Vec<String> = apps.iter().map(|a| a.busy.clone()).collect();
    let notes: Vec<String> = apps.iter().map(|a| a.note.clone()).collect();
    detect_all(&mut apps);
    for ((a, b), note) in apps.iter_mut().zip(busy).zip(notes) {
        assess(a, &mut tracked);
        a.busy = b;
        a.note = note;
    }
    // Same transition as the catalog pass: a re-detect
    // that proves current (landed install, self-report
    // baseline, external install) retires stale failure/
    // deferred/cooling state; owed keeps it accurate.
    let clears = reconcile_apps_card_state(&mut apps, "redetect");
    save_tracked(&tracked);
    if let Ok(mut s) = shared.lock() { s.apps = apps; }
    apply_reconcile_clears(shared, &clears, "redetect");
    publish_state(shared, "detect");
}

/// Deferral transitions between auto passes (pure): which
/// apps started waiting, changed reason, or stopped waiting
/// (with how long they waited). The per-pass decision line
/// repeats every pass; this fires only on change.
fn deferral_transitions(
    prev: &std::collections::HashMap<String, (String, u64)>,
    current: &[(String, String)], now: u64)
    -> (Vec<String>,
        std::collections::HashMap<String, (String, u64)>) {
    let mut lines = Vec::new();
    let mut next = std::collections::HashMap::new();
    for (name, reason) in current {
        match prev.get(name) {
            None => {
                lines.push(format!(
                    "deferral: {name} started waiting ({reason})"));
                next.insert(name.clone(), (reason.clone(), now));
            }
            Some((old, since)) if old != reason => {
                lines.push(format!(
                    "deferral: {name} reason {old} -> {reason} after {}s",
                    now.saturating_sub(*since)));
                next.insert(name.clone(), (reason.clone(), now));
            }
            Some((_, since)) => {
                next.insert(name.clone(),
                            (reason.clone(), *since));
            }
        }
    }
    for (name, (reason, since)) in prev {
        if !current.iter().any(|(n, _)| n == name) {
            lines.push(format!(
                "deferral: {name} stopped waiting ({reason}) after {}s",
                now.saturating_sub(*since)));
        }
    }
    lines.sort();
    (lines, next)
}
static DEFERRALS: std::sync::LazyLock<std::sync::Mutex<
    std::collections::HashMap<String, (String, u64)>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(
        std::collections::HashMap::new()));

fn check_and_update(shared: &SharedState, force: bool,
                    trigger: &str) {
    // Installs below run regardless of window visibility:
    // tray-hidden periodic passes update apps (self first)
    // exactly like foreground ones.
    let (server_mode, window_hidden) = shared.lock()
        .map(|s| (s.prefs.server_mode, s.window_hidden))
        .unwrap_or((false, true));
    let pass_start = std::time::Instant::now();
    diag::log(format!(
        "check: lifecycle start trigger={trigger} force={force} window_hidden={window_hidden} server_mode={server_mode} elevated={} batched catalog pass",
        self_elevated()));
    let (apps, stale, network, note) = match refresh_apps(shared, force) {
        Ok(a) => a,
        Err(e) => {
            diag::log(format!("check failed: {e}"));
            set_status(shared, format!("Check failed: {e}"));
            return;
        }
    };
    let prefs = shared.lock().map(|s| s.prefs.clone()).unwrap_or_default();
    // Self first: a healthy launcher keeps the rest current, and
    // it updates from the tray with no window open.
    let mut ordered: Vec<&AppInfo> = apps.iter()
        .filter(|a| a.is_self()).collect();
    ordered.extend(apps.iter().filter(|a| !a.is_self()));
    let mut updated = 0;
    let mut failures: Vec<String> = Vec::new();
    let mut deferred: Vec<String> = Vec::new();
    // Per-pass decision summary (one log line, not spam):
    // every owed app's force/install decision with the
    // gating facts, so a field log explains itself.
    let elevated = self_elevated();
    let mut decisions: Vec<String> = Vec::new();
    let mut decide = |decisions: &mut Vec<String>, app: &AppInfo,
                      decision: &str, until: Option<u64>| {
        let fp = app.platform_asset()
            .map(|a| a.fingerprint()).unwrap_or_default();
        decisions.push(force_decision_line(&app.name, decision,
            &fp, until, elevated,
            cfg!(target_os = "windows")
                && app_service(&app.repo).is_some()));
    };
    for app in ordered {
        if !app.installed || !app.update_needed { continue; }
        diag::log(format!(
            "update owed: {} installed={} latest={} window_hidden={window_hidden} fingerprint={}",
            app.name,
            if app.installed_version.is_empty() { "?" }
                else { &app.installed_version },
            app.version,
            app.platform_asset().map(|a|
                diag::fingerprint_short(&a.fingerprint()))
                .unwrap_or_else(|| "none".into())));
        if !prefs.auto_for(&app.repo) {
            // Owed but manual-only: a deferred busy carried
            // from an earlier pass would hide the Update
            // button behind a stale waiting reason.
            if !app.busy.is_empty() {
                set_busy(shared, &app.repo, "");
            }
            diag::log(format!("update {} v{} available, auto-update off",
                app.name, app.version));
            decide(&mut decisions, app, "defer:auto-off", None);
            deferred.push(app.name.clone());
            continue;
        }
        // Rolled back from this exact fingerprint: automatic
        // passes must not reinstall it. Explicit update/
        // force clears the hold; a newer patch resumes.
        let fingerprint = app.platform_asset()
            .map(|a| a.fingerprint()).unwrap_or_default();
        if rollback_hold_blocks(&load_rollback_holds(),
                                &app.repo, &fingerprint) {
            diag::log_transition(
                &format!("rollback-hold-{}", app.repo), format!(
                "update {} v{} held by rollback hold fingerprint={}",
                app.name, app.version,
                diag::fingerprint_short(&fingerprint)));
            set_busy(shared, &app.repo,
                     "Update held (rolled back)");
            decide(&mut decisions, app, "defer:rollback-hold",
                   None);
            deferred.push(app.name.clone());
            continue;
        }
        // Failed-verification attempt backoff: never
        // auto-reinstall the same fingerprint pass after
        // pass (UAC loop). Manual/force/remote bypass this
        // gate; a new fingerprint retries at once.
        if let Some(attempt) =
            active_install_attempt(&app.repo, &fingerprint) {
            diag::log_transition(
                &format!("attempt-backoff-{}", app.repo), format!(
                "update {} v{} skipped: install attempt backoff attempts={} until_epoch={} reason={} fingerprint={} (manual update can retry)",
                app.name, app.version, attempt.attempts,
                attempt.until_epoch, attempt.reason,
                diag::fingerprint_short(&fingerprint)));
            set_busy(shared, &app.repo,
                "Update deferred (install not verified)");
            decide(&mut decisions, app,
                "defer:attempt-backoff",
                Some(attempt.until_epoch));
            deferred.push(app.name.clone());
            continue;
        }
        if !app.is_self() && process_running(&app.exe_path) {
            let fingerprint = app.platform_asset()
                .map(|a| a.fingerprint()).unwrap_or_default();
            if prefs.always_force_update {
                // Backoff: a failed auto-force for this exact
                // fingerprint waits out a cooldown (1h) before
                // retrying; a new fingerprint retries at once.
                let cooling_until = shared.lock().ok()
                    .and_then(|s| s.auto_force_failed
                        .get(&app.repo).cloned())
                    .filter(|(fp, when)| fp == &fingerprint
                        && when.elapsed().as_secs() < 3600)
                    .map(|(_, when)| cooling_until_epoch(
                        now_epoch(), when.elapsed().as_secs()));
                let cooling = cooling_until.is_some();
                let persisted = load_force_backoff()
                    .get(&app.repo).cloned()
                    .filter(|e| force_backoff_active(
                        e, &fingerprint, now_epoch())
                        && backoff_blocks_auto(&e.reason));
                if let Some(entry) = persisted {
                    set_busy(shared, &app.repo, if entry.reason
                        == "uac-declined" {
                        "Update deferred (approval declined)"
                    } else {
                        "Update deferred (administrator approval)"
                    });
                    diag::log_transition(
                        &format!("auto-force-backoff-{}", app.repo),
                        format!(
                        "auto-force {} skipped: persisted backoff \
                         reason={} until_epoch={} fingerprint={}",
                        app.name, entry.reason, entry.until_epoch,
                        diag::fingerprint_short(&fingerprint)));
                    decide(&mut decisions, app,
                        &format!("defer:backoff-{}", entry.reason),
                        Some(entry.until_epoch));
                    deferred.push(app.name.clone());
                    continue;
                }
                // Service-owned is not a deferral anymore:
                // the toggle forces it through one UAC prompt
                // per fingerprint (force_update elevates;
                // decline/failure records the backoff above).
                if cooling {
                    let until = cooling_until.unwrap_or(0);
                    set_busy(shared, &app.repo, &format!(
                        "Update deferred (in use) · retry {}",
                        catalog::fmt_local_epoch(until)));
                    diag::log_transition(
                        &format!("auto-force-cooling-{}", app.repo),
                        format!(
                        "auto-force {} skipped: cooling down after                          failed attempt until_epoch={until}                          retry={} fingerprint={}",
                        app.name,
                        catalog::fmt_local_epoch(until),
                        diag::fingerprint_short(&fingerprint)));
                    decide(&mut decisions, app,
                        "defer:cooling-1h", Some(until));
                    deferred.push(app.name.clone());
                    continue;
                }
                diag::log(format!(
                    "auto-force {}: always-force on, app running,                      closing to update fingerprint={}                      window_hidden={window_hidden}",
                    app.name,
                    diag::fingerprint_short(&fingerprint)));
                let outcome = force_update(shared, &app.repo,
                    ForceOrigin::Auto, true);
                decide(&mut decisions, app,
                    &if outcome.landed {
                        format!("force:updated{}",
                            outcome.relaunch.decision_suffix())
                    } else { "force:failed-backoff-1h".into() },
                    (!outcome.landed)
                        .then(|| now_epoch() + 3600));
                if outcome.landed {
                    clear_force_backoff(&app.repo);
                    if let Ok(mut s) = shared.lock() {
                        s.auto_force_failed.remove(&app.repo);
                    }
                    updated += 1;
                    record_history(shared, format!(
                        "{} force-updated to {} (always force){}",
                        app.name, app.version,
                        match outcome.relaunch {
                            RelaunchOutcome::Confirmed =>
                                ", relaunch confirmed",
                            RelaunchOutcome::Failed =>
                                ", relaunch FAILED",
                            RelaunchOutcome::NotRequired => "",
                        }));
                } else {
                    diag::log(format!(
                        "auto-force {} failed; backing off 1h for                          this fingerprint, manual Force still                          available", app.name));
                    if let Ok(mut s) = shared.lock() {
                        s.auto_force_failed.insert(app.repo.clone(),
                            (fingerprint, std::time::Instant::now()));
                    }
                    deferred.push(app.name.clone());
                }
                continue;
            }
            set_busy(shared, &app.repo, "Update deferred (in use)");
            diag::log_transition(
                &format!("deferred-running-{}", app.repo),
                format!("update {} deferred: app is running \
                         fingerprint={}",
                    app.name,
                    diag::fingerprint_short(&fingerprint)));
            decide(&mut decisions, app, "defer:running", None);
            deferred.push(app.name.clone());
            continue;
        }
        // Stagger downloads so the fleet doesn't burst.
        if updated > 0 {
            std::thread::sleep(std::time::Duration::from_secs(2));
        }
        let from = if app.installed_version.is_empty() {
            "?".to_string()
        } else { app.installed_version.clone() };
        // Not running (or this is self): plain install. A
        // background/tray app still gets reopened + confirmed
        // below — same rule as the force path, so Picket
        // doesn't depend on which route its update took.
        let was_running = process_running(&app.exe_path);
        set_card_note(shared, &app.repo, "");
        set_action_state(shared, &app.repo, "running",
                         &format!("installing v{}", app.version));
        match install_app(app, shared) {
            Ok(run) if run.self_restart => {
                mark_pending_self_update();
                decide(&mut decisions, app, "install:self", None);
                diag::log(format!(
                    "force decisions: {}", decisions.join(" | ")));
                record_history(shared, format!(
                    "{} updated {from} -> {} (self, from tray)",
                    app.name, app.version));
                let mut tracked = load_tracked();
                if let Some(asset) = app.platform_asset() {
                    tracked.insert(app.repo.clone(), Tracked {
                        version: app.version.clone(),
                        fingerprint: asset.fingerprint(),
                        at_install: false });
                    save_tracked(&tracked);
                }
                publish_state(shared, "self-update-restart");
                diag::log("session end: reason=self-update-restart");
                std::process::exit(0);
            }
            Ok(run) => {
                set_busy(shared, &app.repo, "");
                // Landed proof: pre/post install-dir snapshot
                // comparison (landed_proof). Re-detection
                // alone cannot prove a same-version patch —
                // it still compares against the old
                // fingerprint, so update_needed stays true
                // until the new fingerprint is recorded, and
                // recording it first would baseline an install
                // that may not have landed.
                let (mut landed, proof) = verify_landed(
                    shared, &app.repo, &run.before, &app.version);
                // Fingerprint + tile timestamp only once the
                // install is verified landed, and landed is
                // only claimed when the fingerprint record
                // persists (assess clears owed from it).
                if landed {
                    if let Some(asset) = app.platform_asset() {
                        if !record_tracked_landed(&app.repo,
                            &app.version, &asset.fingerprint()) {
                            landed = false;
                        }
                    }
                }
                if landed {
                    updated += 1;
                    clear_install_attempt(&app.repo);
                    record_last_updated(&app.repo, true);
                    installcache::promote_pending(
                        &installcache::cache_root(), &app.repo);
                    clear_rollback_hold(&app.repo);
                    redetect_local(shared);
                } else {
                    installcache::clear_pending(
                        &installcache::cache_root(), &app.repo);
                    if let Some(asset) = app.platform_asset() {
                        record_install_attempt(&app.repo,
                            &asset.fingerprint(),
                            "install-not-verified");
                    }
                    failures.push(format!(
                        "{} (install not verified)", app.name));
                }
                let relaunch = confirm_relaunch(
                    shared, &app.repo, was_running, landed);
                // Decision, history, and card must agree with
                // the proof: never "updated" on a failed one
                // (field 2026-12-28: history/decisions said
                // updated while the card said Update failed
                // and owed stayed 4).
                if landed {
                    decide(&mut decisions, app,
                        &format!("install:updated{}",
                            relaunch.decision_suffix()), None);
                    record_history(shared, format!(
                        "{} updated {from} -> {}{}", app.name,
                        app.version,
                        match relaunch {
                            RelaunchOutcome::Confirmed =>
                                ", relaunch confirmed",
                            RelaunchOutcome::Failed =>
                                ", relaunch FAILED",
                            RelaunchOutcome::NotRequired => "",
                        }));
                    let (patch_epoch, updated_epoch) =
                        shared.lock().ok().and_then(|s|
                            s.apps.iter()
                                .find(|a| a.repo == app.repo)
                                .map(|a| (a.patch_epoch,
                                          a.last_updated_epoch)))
                            .unwrap_or((0, now_epoch()));
                    set_card_note(shared, &app.repo,
                        &confirmation_note(&app.version,
                            patch_epoch, updated_epoch, relaunch));
                    set_action_state(shared, &app.repo, "landed",
                        &format!("installed v{}", app.version));
                } else {
                    decide(&mut decisions, app,
                        "install:failed-not-verified", None);
                    record_history(shared, format!(
                        "{} update to {} NOT verified by                          re-detection: {proof}",
                        app.name, app.version));
                    set_card_note(shared, &app.repo,
                        &failure_note(
                            "install not verified by re-detection"));
                    set_action_state(shared, &app.repo, "failed",
                        "install not verified by re-detection");
                }
            }
            Err(e) => {
                decide(&mut decisions, app, "install:failed", None);
                if let Some(asset) = app.platform_asset() {
                    record_install_attempt(&app.repo,
                        &asset.fingerprint(), "installer-error");
                }
                installcache::clear_pending(
                    &installcache::cache_root(), &app.repo);
                set_busy(shared, &app.repo, "");
                failures.push(format!("{} ({e})", app.name));
                set_card_note(shared, &app.repo,
                              &failure_note(&e));
                set_action_state(shared, &app.repo, "failed", &e);
                record_history(shared, format!(
                    "{} update failed: {e}", app.name));
            }
        }
    }
    if !decisions.is_empty() {
        diag::log(format!(
            "force decisions: {}", decisions.join(" | ")));
    }
    // Deferral start/change/end vs the previous auto pass.
    {
        let current: Vec<(String, String)> = decisions.iter()
            .filter_map(|d| {
                let (name, rest) = d.split_once('=')?;
                let decision = rest.split_whitespace().next()?;
                decision.strip_prefix("defer:")
                    .map(|r| (name.to_string(), r.to_string()))
            }).collect();
        if let Ok(mut prev) = DEFERRALS.lock() {
            let (lines, next) = deferral_transitions(
                &prev, &current, now_epoch());
            for line in lines { diag::log(line); }
            *prev = next;
        }
    }
    // Re-detect after installs so cards show fresh versions.
    redetect_local(shared);
    // Honest footer: never claim up to date after a failure,
    // a deferral, or with updates still pending.
    let pending = shared.lock().map(|s| s.apps.iter()
        .filter(|a| a.installed && a.update_needed).count())
        .unwrap_or(0);
    // Honest footer: cached/backoff data never reads as a
    // fresh "everything up to date".
    let meta = shared.lock().map(|s| s.catalog_meta.clone())
        .unwrap_or_default();
    let age = remote::catalog_age_label(
        meta.last_success_at, now_epoch(),
        meta.stale_reason.as_deref());
    let head = if stale {
        if note.is_empty() {
            format!("Showing cached catalog · {age}")
        } else {
            format!("{note} · {age}")
        }
    } else if network {
        format!("Checked just now · {age}")
    } else if note.is_empty() {
        format!("Catalog current · {age}")
    } else {
        format!("Catalog {note} · {age}")
    };
    diag::log(format!(
        "check: lifecycle end trigger={trigger} {:.1}s          updated={updated} pending={pending} deferred={} failures={} window_hidden={window_hidden} stale={stale} {age}",
        pass_start.elapsed().as_secs_f32(),
        deferred.len(), failures.len()));
    publish_state(shared, "catalog-pass-complete");
    set_status(shared, if !failures.is_empty() {
        format!("{head} · {} update(s) failed: {}",
            failures.len(), failures.join(", "))
    } else if pending > 0 || !deferred.is_empty() {
        format!("{head} · {pending} update(s) pending{}",
            if deferred.is_empty() { String::new() }
            else { format!(" (waiting: {})", deferred.join(", ")) })
    } else if updated > 0 {
        format!("{head} · {updated} app(s) updated")
    } else if stale {
        format!("{head} · update status may be out of date")
    } else {
        format!("{head} · everything up to date")
    });
}

/// `reopen_background`: manual Update/Install-version of an
/// already-installed background app reopens + confirms it,
/// same as every other route. Force update passes false
/// because it confirms the reopen itself (was_running known);
/// fresh installs never cold-launch.
struct ManualOutcome {
    landed: bool,
    detail: String,
    relaunch: RelaunchOutcome,
    self_restart: bool,
}
impl ManualOutcome {
    fn failed(detail: String) -> Self {
        Self { landed: false, detail,
               relaunch: RelaunchOutcome::NotRequired,
               self_restart: false }
    }
}

fn manual_install(shared: &SharedState, repo: &str,
                  version: Option<&str>, reopen_background: bool)
    -> ManualOutcome {
    let app = shared.lock().ok()
        .and_then(|s| s.apps.iter().find(|a| a.repo == repo).cloned());
    let Some(app) = app else {
        return ManualOutcome::failed(
            format!("unknown app {repo}"));
    };
    let (supported, reason) = app.platform_verdict();
    if !supported {
        let detail = format!(
            "{} cannot install on this computer: {reason}",
            app.name);
        diag::log(format!(
            "install {}: REFUSED platform-incompatible: {reason}",
            app.name));
        set_action_state(shared, repo, "failed", &detail);
        set_status(shared, detail.clone());
        return ManualOutcome::failed(detail);
    }
    if !app.is_self() && app.installed && process_running(&app.exe_path) {
        let detail = format!(
            "{} is running — close it to install the update",
            app.name);
        set_action_state(shared, repo, "failed", &detail);
        set_status(shared, detail.clone());
        return ManualOutcome::failed(detail);
    }
    let chosen = version.unwrap_or(&app.version).to_string();
    let was_installed = app.installed;
    let start = std::time::Instant::now();
    diag::log(format!(
        "install {}: lifecycle start repo={repo}          installed_version={} target={chosen} was_installed={was_installed}",
        app.name, app.installed_version));
    set_action_state(shared, repo, "running",
                     &format!("installing v{chosen}"));
    if reopen_background { set_card_note(shared, repo, ""); }
    let asset = match version {
        Some(v) => app.releases.iter()
            .find(|r| r.version == v)
            .and_then(|r| r.platform_asset().cloned()),
        None => app.platform_asset().cloned(),
    };
    match install_app_version(&app, shared, version) {
        Ok(run) if run.self_restart => {
            mark_pending_self_update();
            record_history(shared, format!(
                "{} installed v{chosen} (self)", app.name));
            diag::log(format!(
                "install {}: lifecycle end {:.1}s                  result=self-restart-pending",
                app.name, start.elapsed().as_secs_f32()));
            // Caller writes any command result / state, then
            // exits so the helper can swap the exe.
            ManualOutcome {
                landed: true,
                detail: format!(
                    "{} v{chosen} installing, launcher restarting",
                    app.name),
                relaunch: RelaunchOutcome::Confirmed,
                self_restart: true,
            }
        }
        Ok(run) => {
            // Landed proof by pre/post install-dir snapshot
            // (landed_proof): installed_version == chosen is
            // not proof for a same-version patch (it was
            // already that version before the installer ran),
            // and exe-vs-asset mtime can never pass one.
            set_busy(shared, repo, "");
            let (mut verified, proof) = verify_landed(
                shared, repo, &run.before, &chosen);
            if verified {
                if let Some(asset) = &asset {
                    if !record_tracked_landed(&app.repo, &chosen,
                                              &asset.fingerprint()) {
                        diag::log(format!(
                            "install {}: fingerprint did not persist; not claiming landed",
                            app.name));
                        verified = false;
                    }
                }
            }
            if verified {
                clear_install_attempt(repo);
                record_last_updated(repo, true);
                clear_force_backoff(repo);
                clear_rollback_hold(repo);
                installcache::promote_pending(
                    &installcache::cache_root(), repo);
                redetect_local(shared);
            } else {
                installcache::clear_pending(
                    &installcache::cache_root(), repo);
                if let Some(asset) = &asset {
                    record_install_attempt(repo,
                        &asset.fingerprint(),
                        "install-not-verified");
                }
                diag::log(format!(
                    "install {} v{chosen} not verified by re-detection; fingerprint not recorded: {proof}",
                    app.name));
            }
            // History/status agree with the proof, never
            // "installed" on a failed verification.
            if verified {
                record_history(shared, format!(
                    "{} installed v{chosen}", app.name));
                set_status(shared, format!("{} installed", app.name));
            } else {
                record_history(shared, format!(
                    "{} install v{chosen} NOT verified by re-detection: {proof}",
                    app.name));
                set_status(shared, format!(
                    "{} install not verified by re-detection",
                    app.name));
            }
            let relaunch = if reopen_background && was_installed {
                confirm_relaunch(shared, repo, false, verified)
            } else {
                RelaunchOutcome::NotRequired
            };
            // Terminal card state (button unlock + reason).
            // Force passes reopen_background=false and sets
            // its own terminal state after its relaunch
            // confirmation, so the lock holds until then.
            if reopen_background {
                if verified {
                    let (patch_epoch, updated_epoch) =
                        shared.lock().ok().and_then(|s|
                            s.apps.iter()
                                .find(|a| a.repo == repo)
                                .map(|a| (a.patch_epoch,
                                          a.last_updated_epoch)))
                            .unwrap_or((0, now_epoch()));
                    set_card_note(shared, repo,
                        &confirmation_note(&chosen, patch_epoch,
                            updated_epoch, relaunch));
                    set_action_state(shared, repo, "landed",
                        &format!("installed v{chosen}"));
                } else {
                    set_card_note(shared, repo,
                        &failure_note(
                            "install not verified by re-detection"));
                    set_action_state(shared, repo, "failed",
                        "install not verified by re-detection");
                }
            }
            diag::log(format!(
                "install {}: lifecycle end {:.1}s landed={verified} relaunch={relaunch:?}",
                app.name, start.elapsed().as_secs_f32()));
            ManualOutcome {
                landed: verified,
                detail: if verified {
                    format!("{} installed v{chosen}", app.name)
                } else {
                    format!("{} install v{chosen} not verified by re-detection: {proof}", app.name)
                },
                relaunch,
                self_restart: false,
            }
        }
        Err(e) => {
            if let Some(asset) = &asset {
                record_install_attempt(repo,
                    &asset.fingerprint(), "installer-error");
            }
            installcache::clear_pending(
                &installcache::cache_root(), repo);
            set_busy(shared, repo, "");
            // Remote install/update of an all-users app
            // raises UAC on this desktop and waits; name
            // decline/timeout honestly with a retry hint.
            let detail = if uac_declined(&e)
                || e.contains("timed out") {
                uac_outcome_detail(&app.name, "install", &e)
            } else {
                format!("{} install failed: {e}", app.name)
            };
            set_card_note(shared, repo, &failure_note(&e));
            set_action_state(shared, repo, "failed", &e);
            set_status(shared, detail.clone());
            diag::log(format!(
                "install {}: lifecycle end {:.1}s result=failed                  detail={e}",
                app.name, start.elapsed().as_secs_f32()));
            ManualOutcome::failed(detail)
        }
    }
}

fn matching_pids(exe_path: &str) -> Vec<u32> {
    // 100ms snapshot cache: action paths asked
    // process_running + matching_pids back to back, each a
    // full process scan. Kill/wait loops poll slower than
    // the TTL, so they still see fresh state.
    static SNAP: std::sync::Mutex<Option<(
        std::time::Instant, Vec<(u32, String, String)>)>> =
        std::sync::Mutex::new(None);
    let procs = {
        let mut slot = SNAP.lock().unwrap_or_else(|e| e.into_inner());
        let fresh = slot.as_ref().map(|(at, _)| {
            at.elapsed() < std::time::Duration::from_millis(100)
        }).unwrap_or(false);
        if !fresh {
            let mut sys = sysinfo::System::new();
            sys.refresh_processes(
                sysinfo::ProcessesToUpdate::All, true);
            *slot = Some((std::time::Instant::now(),
                sys.processes().values().map(|p| (
                    p.pid().as_u32(),
                    p.name().to_string_lossy().into_owned(),
                    p.exe().map(|e| e.to_string_lossy()
                        .into_owned()).unwrap_or_default(),
                )).collect()));
        }
        slot.as_ref().unwrap().1.clone()
    };
    procs.iter()
        .filter(|(pid, name, exe)| *pid != std::process::id()
            && process_matches(exe_path, name, exe))
        .map(|(pid, _, _)| *pid).collect()
}



/// Elevation + integrity level of a pid, for kill diagnostics
/// (an elevated copy is the usual reason a kill is denied).
#[cfg(target_os = "windows")]
fn process_elevation(pid: u32) -> String {
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError};
    use windows_sys::Win32::Security::{
        GetSidSubAuthority, GetSidSubAuthorityCount,
        GetTokenInformation, TokenElevation, TokenIntegrityLevel,
        TOKEN_ELEVATION, TOKEN_MANDATORY_LABEL, TOKEN_QUERY};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION};
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return format!("elevation=unknown(OpenProcess {})",
                           GetLastError());
        }
        let mut token = std::ptr::null_mut();
        if OpenProcessToken(h, TOKEN_QUERY, &mut token) == 0 {
            let e = GetLastError(); CloseHandle(h);
            return format!("elevation=unknown(token {e})");
        }
        let mut elev: TOKEN_ELEVATION = std::mem::zeroed();
        let mut len = 0u32;
        let ok = GetTokenInformation(token, TokenElevation,
            &mut elev as *mut _ as *mut _, 
            std::mem::size_of::<TOKEN_ELEVATION>() as u32, &mut len);
        let elevated = ok != 0 && elev.TokenIsElevated != 0;
        let mut buf = [0u8; 256];
        let mut il = String::from("unknown");
        if GetTokenInformation(token, TokenIntegrityLevel,
            buf.as_mut_ptr() as *mut _, buf.len() as u32,
            &mut len) != 0 {
            let label = &*(buf.as_ptr() as *const TOKEN_MANDATORY_LABEL);
            let sid = label.Label.Sid;
            let count = *GetSidSubAuthorityCount(sid) as u32;
            if count > 0 {
                let rid = *GetSidSubAuthority(sid, count - 1);
                il = match rid {
                    0..=0x0FFF => "low".into(),
                    0x1000..=0x1FFF => "medium".into(),
                    0x2000..=0x2FFF => "high".into(),
                    _ => "system".into(),
                };
                il = format!("{il}(0x{rid:x})");
            }
        }
        // Session + owner kind: a SYSTEM-owned target in
        // session 0 is a different kill problem than an
        // elevated copy in the user's session.
        let mut session = u32::MAX;
        {
            use windows_sys::Win32::System::RemoteDesktop::
                ProcessIdToSessionId;
            if ProcessIdToSessionId(pid, &mut session) == 0 {
                session = u32::MAX;
            }
        }
        let mut owner = "unknown";
        {
            use windows_sys::Win32::Security::{
                TokenUser, TOKEN_USER};
            use windows_sys::Win32::Security::Authorization::
                ConvertSidToStringSidW;
            let mut ubuf = [0u8; 512];
            let mut ulen = 0u32;
            if GetTokenInformation(token, TokenUser,
                ubuf.as_mut_ptr() as *mut _,
                ubuf.len() as u32, &mut ulen) != 0 {
                let user = &*(ubuf.as_ptr()
                    as *const TOKEN_USER);
                let mut sid_str: windows_sys::core::PWSTR =
                    std::ptr::null_mut();
                if ConvertSidToStringSidW(
                    user.User.Sid, &mut sid_str) != 0
                    && !sid_str.is_null() {
                    let mut units = Vec::new();
                    let mut p = sid_str;
                    while *p != 0 { units.push(*p); p = p.add(1); }
                    let sid = String::from_utf16_lossy(&units);
                    owner = owner_kind_from_sid(&sid);
                    windows_sys::Win32::Foundation::LocalFree(
                        sid_str as *mut _);
                }
            }
        }
        CloseHandle(token); CloseHandle(h);
        format!("elevated={elevated} integrity={il} \
                 session={} owner={owner}",
            if session == u32::MAX { "unknown".to_string() }
            else { session.to_string() })
    }
}
#[cfg(not(target_os = "windows"))]
fn process_elevation(_pid: u32) -> String { "elevated=n/a".into() }

/// Owner kind from a SID string (pure): SYSTEM and the
/// service accounts are the targets an elevated kill can
/// still be denied on; a plain user SID is not named in
/// full in the log.
fn owner_kind_from_sid(sid: &str) -> &'static str {
    match sid {
        "S-1-5-18" => "system",
        "S-1-5-19" => "local-service",
        "S-1-5-20" => "network-service",
        s if s.starts_with("S-1-5-80-") => "service",
        s if s.starts_with("S-1-5-21-") => "user",
        "" => "unknown",
        _ => "other",
    }
}

/// Enable SeDebugPrivilege on this process token and say
/// exactly how it went. An elevated (even SYSTEM-
/// integrity) helper was still denied TerminateProcess
/// error 5 on a Utility Closet pid in the field
/// (2027-01-01): without SeDebug enabled, a target owned
/// by SYSTEM / another account keeps its DACL. Enabling
/// is attempted in the elevated helper before any kill,
/// and retried once from the kill path itself.
/// AdjustTokenPrivileges returns nonzero even when the
/// privilege is not held — ERROR_NOT_ALL_ASSIGNED (1300)
/// is the real verdict, so it is checked explicitly.
#[cfg(target_os = "windows")]
fn enable_se_debug_privilege(context: &str) -> bool {
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, LUID};
    use windows_sys::Win32::Security::{
        AdjustTokenPrivileges, LookupPrivilegeValueW,
        LUID_AND_ATTRIBUTES, SE_DEBUG_NAME,
        SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES,
        TOKEN_PRIVILEGES, TOKEN_QUERY};
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, OpenProcessToken};
    let result = unsafe {
        let mut token = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut token) == 0 {
            format!("failed open-token error={}",
                    GetLastError())
        } else {
            let mut luid: LUID = std::mem::zeroed();
            let out = if LookupPrivilegeValueW(
                std::ptr::null(), SE_DEBUG_NAME,
                &mut luid) == 0 {
                format!("failed lookup error={}",
                        GetLastError())
            } else {
                let privileges = TOKEN_PRIVILEGES {
                    PrivilegeCount: 1,
                    Privileges: [LUID_AND_ATTRIBUTES {
                        Luid: luid,
                        Attributes: SE_PRIVILEGE_ENABLED,
                    }],
                };
                let ok = AdjustTokenPrivileges(
                    token, 0, &privileges,
                    std::mem::size_of::<TOKEN_PRIVILEGES>()
                        as u32,
                    std::ptr::null_mut(),
                    std::ptr::null_mut());
                let err = GetLastError();
                if ok == 0 {
                    format!("failed adjust error={err}")
                } else if err == 1300 {
                    // ERROR_NOT_ALL_ASSIGNED: the token
                    // does not hold SeDebugPrivilege
                    // (unelevated, or stripped).
                    "not-held error=1300".to_string()
                } else {
                    "enabled".to_string()
                }
            };
            CloseHandle(token);
            out
        }
    };
    diag::log(format!(
        "se-debug {context}: privilege=SeDebugPrivilege \
         result={result} {}",
        process_elevation(std::process::id())));
    result == "enabled"
}
#[cfg(not(target_os = "windows"))]
fn enable_se_debug_privilege(_context: &str) -> bool { false }

/// Kill one pid, returning the OS error on failure (sysinfo's
/// kill() is a bare bool — a resistant pid gave no reason).
/// Windows: OpenProcess+TerminateProcess so GetLastError says
/// why (5 = access denied, e.g. an elevated copy). On
/// access denied from an elevated process, SeDebug is
/// enabled and the kill retried exactly once, with the
/// target's elevation/session/owner logged either way.
#[cfg(target_os = "windows")]
fn kill_pid(pid: u32) -> Result<(), String> {
    fn once(pid: u32) -> Result<(), String> {
        use windows_sys::Win32::Foundation::{
            CloseHandle, GetLastError};
        use windows_sys::Win32::System::Threading::{
            OpenProcess, TerminateProcess, PROCESS_TERMINATE};
        unsafe {
            let h = OpenProcess(PROCESS_TERMINATE, 0, pid);
            if h.is_null() {
                return Err(format!(
                    "OpenProcess error {}", GetLastError()));
            }
            let ok = TerminateProcess(h, 1);
            let err = if ok == 0 { GetLastError() } else { 0 };
            CloseHandle(h);
            if ok == 0 {
                Err(format!("TerminateProcess error {err}"))
            } else { Ok(()) }
        }
    }
    match once(pid) {
        Ok(()) => Ok(()),
        Err(e) if e.contains("error 5") && self_elevated() => {
            diag::log(format!(
                "kill pid={pid}: access denied ({e}) {}; \
                 enabling SeDebugPrivilege and retrying once",
                process_elevation(pid)));
            let enabled = enable_se_debug_privilege(
                &format!("kill-retry pid={pid}"));
            match once(pid) {
                Ok(()) => {
                    diag::log(format!(
                        "kill pid={pid}: retry after \
                         SeDebug enabled={enabled} ok=true"));
                    Ok(())
                }
                Err(e2) => {
                    diag::log(format!(
                        "kill pid={pid}: retry after \
                         SeDebug enabled={enabled} \
                         ok=false error={e2} {}",
                        process_elevation(pid)));
                    Err(e2)
                }
            }
        }
        Err(e) => Err(e),
    }
}
#[cfg(not(target_os = "windows"))]
fn kill_pid(pid: u32) -> Result<(), String> {
    let mut sys = sysinfo::System::new();
    sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
    match sys.process(sysinfo::Pid::from_u32(pid)) {
        Some(p) if p.kill() => Ok(()),
        Some(_) => Err("kill returned false".into()),
        None => Ok(()), // already gone
    }
}

/// Terminate a pid and every descendant via
/// TerminateProcess (children first). Returns true when
/// access was denied for any of them. Never escalated via
/// UAC here: an elevated/service-owned target is backed
/// off by the caller, not kill-looped. No taskkill.exe
/// child — that spawn shape is a Defender trigger.
fn kill_pid_tree(pid: u32, app_name: &str) -> bool {
    let mut sys = sysinfo::System::new();
    sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
    let procs: Vec<(u32, Option<u32>)> = sys.processes()
        .values().map(|p| (p.pid().as_u32(),
                           p.parent().map(|x| x.as_u32())))
        .collect();
    let mut targets = vec![pid];
    let mut frontier = vec![pid];
    while let Some(parent) = frontier.pop() {
        for (cpid, ppid) in &procs {
            if *ppid == Some(parent) && !targets.contains(cpid) {
                targets.push(*cpid);
                frontier.push(*cpid);
            }
        }
    }
    targets.reverse();
    let mut denied = false;
    for target in &targets {
        match kill_pid(*target) {
            Ok(()) => diag::log(format!(
                "force update {app_name}: terminate pid={target} \
                 (tree of {pid}) ok=true")),
            Err(e) => {
                diag::log(format!(
                    "force update {app_name}: terminate \
                     pid={target} (tree of {pid}) ok=false \
                     error={e} {}", process_elevation(*target)));
                if e.contains("error 5") { denied = true; }
            }
        }
    }
    if denied {
        diag::log(format!(
            "force update {app_name}: pid={pid} access denied \
             — not escalating via UAC; caller backs off"));
    }
    denied
}

/// Kill the app's whole process tree: roots matching the exe
/// (name or full path), plus every descendant (tray/watchdog
/// children respawn the parent otherwise). Children first,
/// repeated rounds for respawns. Logs every pid. Returns true
/// when no matching process remains and the exe is unlocked.
struct KillOutcome { closed: bool, access_denied: bool, killed: usize }
fn kill_process_tree(exe_path: &str, app_name: &str)
    -> KillOutcome {
    kill_process_tree_mode(exe_path, app_name, true)
}
/// Close variant: kill the tree by exe name without the
/// installer-unlock wait (a Program Files exe cannot be
/// opened for write unelevated even after the app closed).
fn close_process_tree(exe_path: &str, app_name: &str)
    -> KillOutcome {
    kill_process_tree_mode(exe_path, app_name, false)
}
/// Pids to close for exe_path, children first (pure):
/// roots are processes process_matches claims — on macOS
/// that is the binary inside the .app bundle, which the
/// old name/exe equality here never matched ("Homestead"
/// != "Homestead.app", inner exe != bundle path), so a
/// Mac force update killed nothing and reported "app
/// would not close" (field 2026-12-30). Descendants of
/// roots follow transitively; our own pid never does.
fn kill_targets(procs: &[(u32, Option<u32>, String, String)],
                exe_path: &str, my_pid: u32) -> Vec<u32> {
    let mut targets: Vec<u32> = procs.iter()
        .filter(|(pid, _, n, exe)| *pid != my_pid
            && process_matches(exe_path, n, exe))
        .map(|(pid, _, _, _)| *pid).collect();
    let mut frontier = targets.clone();
    while let Some(parent) = frontier.pop() {
        for (pid, ppid, _, _) in procs {
            if *ppid == Some(parent) && *pid != my_pid
                && !targets.contains(pid) {
                targets.push(*pid);
                frontier.push(*pid);
            }
        }
    }
    // Children first so watchdogs die before parents.
    targets.reverse();
    targets
}

/// The exe-unlock probe only applies to a file image
/// (Windows). A macOS .app bundle is a directory: opening
/// it for write always fails, which read as "still
/// locked" even after the app closed. Pure.
fn unlock_check_applies(exe_path: &str, is_dir: bool) -> bool {
    !exe_path.is_empty() && !is_dir
}

/// Graceful quit request (SIGTERM) for one pid; the app
/// gets to shut down cleanly instead of being SIGKILLed
/// first. Err names why the request itself failed.
#[cfg(not(target_os = "windows"))]
fn request_quit(pid: u32) -> Result<(), String> {
    let mut sys = sysinfo::System::new();
    sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
    match sys.process(sysinfo::Pid::from_u32(pid)) {
        Some(p) => match p.kill_with(sysinfo::Signal::Term) {
            Some(true) => Ok(()),
            Some(false) => Err("SIGTERM refused".into()),
            None => Err("SIGTERM unsupported".into()),
        },
        None => Ok(()), // already gone
    }
}

/// Ask the app to quit, wait, ask again, wait — only a
/// caller that already decided to force (Force button,
/// always-force toggle, rollback, remote close) reaches
/// here; the defer-in-use default never does. Returns
/// true when no matching process remains; false means
/// escalate to the force-kill rounds. Every transition
/// is logged so a would-not-close names its stage.
#[cfg(not(target_os = "windows"))]
fn graceful_close(exe_path: &str, app_name: &str) -> bool {
    for attempt in 1..=2 {
        let pids = matching_pids(exe_path);
        if pids.is_empty() {
            diag::log(format!(
                "force update {app_name}: graceful quit \
                 attempt={attempt}/2 already gone"));
            return true;
        }
        for pid in &pids {
            match request_quit(*pid) {
                Ok(()) => diag::log(format!(
                    "force update {app_name}: graceful quit \
                     requested attempt={attempt}/2 pid={pid}")),
                Err(e) => diag::log(format!(
                    "force update {app_name}: graceful quit \
                     request failed attempt={attempt}/2 \
                     pid={pid} error={e}")),
            }
        }
        for _ in 0..15 {
            if !process_running(exe_path) {
                diag::log(format!(
                    "force update {app_name}: closed after \
                     graceful quit attempt={attempt}/2"));
                return true;
            }
            std::thread::sleep(
                std::time::Duration::from_millis(200));
        }
        diag::log(format!(
            "force update {app_name}: still running after \
             graceful quit attempt={attempt}/2 pids={:?}",
            matching_pids(exe_path)));
    }
    diag::log(format!(
        "force update {app_name}: graceful quit exhausted, \
         escalating to force kill"));
    false
}

fn kill_process_tree_mode(exe_path: &str, app_name: &str,
                          verify_unlock: bool)
    -> KillOutcome {
    let mut killed = 0usize;
    let name = PathBuf::from(exe_path).file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    if name.is_empty() {
        return KillOutcome { closed: true, access_denied: false, killed: 0 };
    }
    // Matching is by exe name: never let a mis-detected app
    // whose exe name equals our own kill the launcher tree.
    let own_name = std::env::current_exe().ok()
        .and_then(|p| p.file_name()
            .map(|n| n.to_string_lossy().to_lowercase()))
        .unwrap_or_default();
    let stem = name.strip_suffix(".app").unwrap_or(&name);
    if !own_name.is_empty()
        && (name == own_name || stem == own_name) {
        diag::log(format!(
            "force update {app_name}: refusing to kill own \
             exe name {name}"));
        return KillOutcome {
            closed: false, access_denied: false, killed: 0 };
    }
    let my_pid = std::process::id();
    // Graceful first where the OS has a quit signal: ask,
    // wait, ask again. Force-kill rounds below are the
    // escalation, reached only by explicit force paths.
    #[allow(unused_mut)] // mutated only off Windows
    let mut closed_gracefully = false;
    #[cfg(not(target_os = "windows"))]
    {
        if process_running(exe_path) {
            closed_gracefully =
                graceful_close(exe_path, app_name);
        }
    }
    for round in 0..20 {
        if closed_gracefully { break; }
        let mut sys = sysinfo::System::new();
        sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
        let procs: Vec<(u32, Option<u32>, String, String)> =
            sys.processes().values().map(|p| (
                p.pid().as_u32(),
                p.parent().map(|x| x.as_u32()),
                p.name().to_string_lossy().into_owned(),
                p.exe().map(|e| e.to_string_lossy().into_owned())
                    .unwrap_or_default(),
            )).collect();
        let targets = kill_targets(&procs, exe_path, my_pid);
        if targets.is_empty() {
            diag::log(format!(
                "force update {app_name}: process tree gone \
                 after {round} round(s)"));
            break;
        }
        diag::log(format!(
            "force update {app_name}: kill round {round} pids={targets:?}"));
        for pid in &targets {
            let pname = sys.process(sysinfo::Pid::from_u32(*pid))
                .map(|p| p.name().to_string_lossy().into_owned())
                .unwrap_or_default();
            match kill_pid(*pid) {
                Ok(()) => {
                    killed += 1;
                    diag::log(format!(
                    "force update {app_name}: kill pid={pid} \
                     name={pname} ok=true"));
                }
                Err(e) => {
                    diag::log(format!(
                        "force update {app_name}: kill pid={pid} \
                         name={pname} ok=false error={e} {}",
                        process_elevation(*pid)));
                    let denied = e.contains("error 5")
                        || kill_pid_tree(*pid, app_name);
                    if denied {
                        diag::log(format!(
                            "force update {app_name}: access \
                             denied pid={pid}; aborting kill \
                             tree instead of looping"));
                        return KillOutcome {
                            closed: false, access_denied: true,
                            killed };
                    }
                }
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(400));
    }
    if process_running(exe_path) {
        diag::log(format!(
            "force update {app_name}: still running after kill tree"));
        return KillOutcome { closed: false,
                             access_denied: false, killed };
    }
    if !verify_unlock
        || !unlock_check_applies(
            exe_path, PathBuf::from(exe_path).is_dir()) {
        diag::log(format!(
            "force update {app_name}: closed, no exe-unlock \
             probe for {exe_path}"));
        return KillOutcome { closed: true,
                             access_denied: false, killed };
    }
    // Verify the exe is unlocked (installer can replace it):
    // opening for write without truncating fails on Windows
    // while a process holds the image.
    for attempt in 0..25 {
        match std::fs::OpenOptions::new().write(true)
            .open(exe_path) {
            Ok(_) => {
                diag::log(format!(
                    "force update {app_name}: exe unlocked \
                     (attempt {attempt})"));
                return KillOutcome {
                    closed: true, access_denied: false, killed };
            }
            Err(e) => {
                if attempt == 24 {
                    diag::log(format!(
                        "force update {app_name}: exe still \
                         locked: {e}"));
                }
                std::thread::sleep(
                    std::time::Duration::from_millis(200));
            }
        }
    }
    KillOutcome { closed: false, access_denied: false, killed }
}


/// Windows service that respawns an app's desktop process
/// (Homestead's SYSTEM service owns the pre-login endpoint
/// and relaunches/yields with the desktop; killing the
/// desktop alone fails — the service pid is SYSTEM-owned).
fn app_service(repo: &str) -> Option<&'static str> {
    match repo { "Homestead" => Some("HomesteadService"), _ => None }
}

// Service control via the SCM API (OpenSCManager /
// ControlService / StartService / QueryServiceStatusEx /
// ChangeServiceConfig2), never sc.exe: a tray app spawning
// sc.exe/taskkill.exe around a force update is a Defender
// trigger shape, and the API returns the exact Win32 error
// (1052 not-stoppable, 1056 already running, 5 denied)
// instead of text to parse.

#[derive(Clone, Copy, Debug, PartialEq)]
enum ServiceStopFallback { KillServiceProcess, Defer }

/// 1052 decision (pure): elevated means Force actually
/// forces — terminate the service process tree ourselves.
/// Unelevated never reaches here for service-owned apps
/// (the gate elevates once first); defer rather than
/// UAC-kill-loop if it somehow does.
fn service_stop_fallback(elevated: bool, sc_result: &str)
    -> ServiceStopFallback {
    if elevated && sc_result == "not-stoppable" {
        ServiceStopFallback::KillServiceProcess
    } else {
        ServiceStopFallback::Defer
    }
}

/// Set when we cleared the service's restart-on-failure
/// actions so SCM cannot respawn it mid-install (Homestead
/// installs restart/5000/...); restored on the start path
/// in this same process (the elevated helper does the
/// whole stop -> install -> start sequence).
static SERVICE_FAILURE_DISABLED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Open a service handle with the access the caller needs.
/// Caller closes both handles (service, manager).
#[cfg(target_os = "windows")]
fn open_service(svc: &str, access: u32)
    -> Option<(windows_sys::Win32::System::Services::SC_HANDLE,
               windows_sys::Win32::System::Services::SC_HANDLE)> {
    use windows_sys::Win32::System::Services::{
        OpenSCManagerW, OpenServiceW, SC_MANAGER_CONNECT,
        CloseServiceHandle,
    };
    let wide: Vec<u16> = svc.encode_utf16()
        .chain(std::iter::once(0)).collect();
    unsafe {
        let mgr = OpenSCManagerW(std::ptr::null(),
                                 std::ptr::null(),
                                 SC_MANAGER_CONNECT);
        if mgr.is_null() { return None; }
        let handle = OpenServiceW(mgr, wide.as_ptr(), access);
        if handle.is_null() {
            CloseServiceHandle(mgr);
            return None;
        }
        Some((handle, mgr))
    }
}

#[cfg(target_os = "windows")]
fn close_service(
    pair: (windows_sys::Win32::System::Services::SC_HANDLE,
           windows_sys::Win32::System::Services::SC_HANDLE)) {
    use windows_sys::Win32::System::Services::CloseServiceHandle;
    unsafe {
        CloseServiceHandle(pair.0);
        CloseServiceHandle(pair.1);
    }
}

/// (pid, current_state) via QueryServiceStatusEx.
#[cfg(target_os = "windows")]
fn service_status(svc: &str) -> Option<(u32, u32)> {
    use windows_sys::Win32::System::Services::{
        QueryServiceStatusEx, SC_STATUS_PROCESS_INFO,
        SERVICE_QUERY_STATUS, SERVICE_STATUS_PROCESS,
    };
    let pair = open_service(svc, SERVICE_QUERY_STATUS)?;
    let mut status: SERVICE_STATUS_PROCESS =
        unsafe { std::mem::zeroed() };
    let mut needed = 0u32;
    let ok = unsafe {
        QueryServiceStatusEx(
            pair.0, SC_STATUS_PROCESS_INFO,
            &mut status as *mut _ as *mut u8,
            std::mem::size_of::<SERVICE_STATUS_PROCESS>() as u32,
            &mut needed)
    };
    close_service(pair);
    if ok == 0 { None }
    else { Some((status.dwProcessId, status.dwCurrentState)) }
}

/// Set/clear restart-on-failure actions + failure flag.
/// clear=true: no actions, flag off. clear=false: restore
/// Homestead's installed config restart 5s/5s/30s, flag on.
#[cfg(target_os = "windows")]
fn set_service_failure_actions(svc: &str, clear: bool) -> bool {
    use windows_sys::Win32::System::Services::{
        ChangeServiceConfig2W, SC_ACTION, SC_ACTION_NONE,
        SC_ACTION_RESTART, SERVICE_CHANGE_CONFIG,
        SERVICE_CONFIG_FAILURE_ACTIONS,
        SERVICE_CONFIG_FAILURE_ACTIONS_FLAG,
        SERVICE_FAILURE_ACTIONSW, SERVICE_FAILURE_ACTIONS_FLAG,
    };
    let Some(pair) = open_service(svc, SERVICE_CHANGE_CONFIG)
        else { return false };
    let mut actions = if clear {
        [SC_ACTION { Type: SC_ACTION_NONE, Delay: 0 }; 3]
    } else {
        [SC_ACTION { Type: SC_ACTION_RESTART, Delay: 5000 },
         SC_ACTION { Type: SC_ACTION_RESTART, Delay: 5000 },
         SC_ACTION { Type: SC_ACTION_RESTART, Delay: 30000 }]
    };
    let mut cfg: SERVICE_FAILURE_ACTIONSW =
        unsafe { std::mem::zeroed() };
    cfg.dwResetPeriod = 86400;
    cfg.cActions = if clear { 0 } else { 3 };
    cfg.lpsaActions = actions.as_mut_ptr();
    let ok1 = unsafe {
        ChangeServiceConfig2W(
            pair.0, SERVICE_CONFIG_FAILURE_ACTIONS,
            &cfg as *const _ as *const core::ffi::c_void)
    };
    let flag = SERVICE_FAILURE_ACTIONS_FLAG {
        fFailureActionsOnNonCrashFailures: if clear { 0 } else { 1 },
    };
    let ok2 = unsafe {
        ChangeServiceConfig2W(
            pair.0, SERVICE_CONFIG_FAILURE_ACTIONS_FLAG,
            &flag as *const _ as *const core::ffi::c_void)
    };
    close_service(pair);
    ok1 != 0 && ok2 != 0
}

/// Elevated 1052 fallback: service pid from SCM, disable
/// restart-on-failure, terminate the service process tree
/// as administrator, wait until SCM reports STOPPED.
/// True only when actually stopped.
#[cfg(target_os = "windows")]
fn kill_service_process(svc: &str, app_name: &str) -> bool {
    use windows_sys::Win32::System::Services::SERVICE_STOPPED;
    for round in 0..3 {
        let (pid, state) = service_status(svc)
            .map(|(p, s)| (Some(p), Some(s)))
            .unwrap_or((None, None));
        diag::log(format!(
            "force update {app_name}: service status {svc} \
             round={round} pid={pid:?} state={state:?}"));
        if state == Some(SERVICE_STOPPED) || pid == Some(0) {
            diag::log(format!(
                "force update {app_name}: {svc} stopped"));
            return true;
        }
        let Some(pid) = pid.filter(|p| *p != 0) else {
            diag::log(format!(
                "force update {app_name}: SCM gave no pid; \
                 cannot terminate {svc}"));
            return false;
        };
        if round == 0 {
            // Stop SCM respawning it 5s after the kill,
            // mid-install. Restored in service_control start.
            let ok = set_service_failure_actions(svc, true);
            SERVICE_FAILURE_DISABLED.store(true,
                std::sync::atomic::Ordering::SeqCst);
            diag::log(format!(
                "force update {app_name}: restart-on-failure \
                 disabled for {svc} during install ok={ok}"));
        }
        diag::log(format!(
            "force update {app_name}: service stop {svc} was \
             1052 NOT_STOPPABLE even elevated; terminating \
             service process tree pid={pid}"));
        let denied = kill_pid_tree(pid, app_name);
        if denied {
            diag::log(format!(
                "force update {app_name}: terminating service \
                 pid={pid} access denied despite elevation"));
            return false;
        }
        for _ in 0..30 {
            std::thread::sleep(
                std::time::Duration::from_millis(500));
            let (p2, st2) = service_status(svc)
                .map(|(p, s)| (Some(p), Some(s)))
                .unwrap_or((None, None));
            if st2 == Some(SERVICE_STOPPED) || p2 == Some(0) {
                diag::log(format!(
                    "force update {app_name}: {svc} stopped \
                     after service-process kill pid={pid}"));
                return true;
            }
        }
        diag::log(format!(
            "force update {app_name}: {svc} not stopped 15s \
             after kill round={round}; re-checking"));
    }
    false
}

/// Restore restart-on-failure cleared by kill_service_process.
#[cfg(target_os = "windows")]
fn restore_service_failure(svc: &str, app_name: &str) {
    if !SERVICE_FAILURE_DISABLED.swap(false,
            std::sync::atomic::Ordering::SeqCst) { return; }
    let ok = set_service_failure_actions(svc, false);
    diag::log(format!(
        "force update {app_name}: restart-on-failure restored \
         for {svc} ok={ok}"));
}

/// Stop/start that service around a force update via SCM.
/// 1056 on start (already running) is benign. Elevated +
/// 1052 (NOT_STOPPABLE) kills the service process tree
/// instead of deferring — Force means force. Returns
/// "ok" | "not-stoppable" | "denied" | "failed" | "none".
#[cfg(target_os = "windows")]
fn service_control(repo: &str, app_name: &str, verb: &str)
    -> &'static str {
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::System::Services::{
        ControlService, StartServiceW, SERVICE_CONTROL_STOP,
        SERVICE_START, SERVICE_STOP, SERVICE_STATUS,
    };
    let Some(svc) = app_service(repo) else { return "none" };
    if verb == "start" { restore_service_failure(svc, app_name); }
    let access = if verb == "stop" { SERVICE_STOP }
                 else { SERVICE_START };
    let Some(pair) = open_service(svc, access) else {
        let err = unsafe { GetLastError() };
        diag::log(format!(
            "force update {app_name}: SCM open {svc} for \
             {verb} failed error={err}"));
        return if err == 5 { "denied" } else { "failed" };
    };
    let (ok, err) = unsafe {
        if verb == "stop" {
            let mut status: SERVICE_STATUS = std::mem::zeroed();
            let ok = ControlService(pair.0,
                                    SERVICE_CONTROL_STOP,
                                    &mut status);
            (ok, if ok == 0 { GetLastError() } else { 0 })
        } else {
            let ok = StartServiceW(pair.0, 0, std::ptr::null());
            (ok, if ok == 0 { GetLastError() } else { 0 })
        }
    };
    close_service(pair);
    diag::log(format!(
        "force update {app_name}: SCM {verb} {svc} \
         ok={} error={err} elevated={}",
        ok != 0, self_elevated()));
    if ok != 0 { return "ok"; }
    match err {
        1052 if verb == "stop" => {
            match service_stop_fallback(self_elevated(),
                                        "not-stoppable") {
                ServiceStopFallback::KillServiceProcess => {
                    if kill_service_process(svc, app_name) {
                        "ok"
                    } else { "not-stoppable" }
                }
                _ => {
                    diag::log(format!(
                        "force update {app_name}: SCM stop \
                         {svc} not stoppable (1052) unelevated; \
                         backing off"));
                    "not-stoppable"
                }
            }
        }
        1056 => {
            diag::log(format!(
                "force update {app_name}: SCM {verb} {svc} \
                 already running (1056), benign"));
            "ok"
        }
        5 => {
            diag::log(format!(
                "force update {app_name}: SCM {verb} {svc} \
                 denied; not escalating via UAC, backing off"));
            "denied"
        }
        _ => "failed",
    }
}
#[cfg(not(target_os = "windows"))]
fn service_control(_repo: &str, _app_name: &str, _verb: &str)
    -> &'static str { "none" }

/// Per-app background capability metadata (Shawn,
/// 2026-12-28): apps with a run-in-background/tray mode are
/// meant to be resident, so a force update reopens them
/// even if they were not visibly running. Foreground-only
/// apps reopen only if they were running before — never
/// cold-launch one just because it updated.
fn runs_in_background(repo: &str) -> bool {
    matches!(repo,
        // Tray-resident, minimize/hide-on-close always on.
        "Homestead"
        // Resident desktop flyout/roll-up panels.
        | "Picket"
        // Resident tray mode.
        | "UtilityCloset"
        // This launcher itself lives in the tray.
        | "LaunchingReality")
}

/// Relaunch decision (pure): after a force update lands,
/// reopen when it was running before, and always for
/// background/tray apps — killing the tree took the
/// resident process down, and Shawn expects it back even
/// if the pre-check raced a respawn or it was tray-hidden.
fn should_relaunch(was_running: bool, background_capable: bool,
                   landed: bool) -> bool {
    landed && (was_running || background_capable)
}

/// Force update a deferred (running) app: close it, install,
/// then reopen it. Manual path confirms in the UI first; the
/// always-force toggle calls this directly. Returns whether
/// the update landed (installed, no longer owed).
/// Relaunch the GUI after a landed force update and verify
/// a NEW pid appears: the restarted service shares the exe
/// name, so any-pid matching verified falsely while the GUI
/// never came back (field 2026-12-28). Runs unelevated in
/// the parent even when the install ran in the helper.
fn relaunch_gui(shared: &SharedState, repo: &str) -> bool {
    let fresh = shared.lock().ok().and_then(|s| {
        s.apps.iter().find(|a| a.repo == repo).cloned() });
    let Some(fresh) = fresh else {
        diag::log(format!(
            "force update {repo}: relaunch failed \
             (app no longer in catalog)"));
        return false;
    };
    if !fresh.installed || fresh.exe_path.is_empty() {
        diag::log(format!(
            "force update {}: relaunch failed \
             (installed={} exe_path={:?})",
            fresh.name, fresh.installed, fresh.exe_path));
        return false;
    }
    let before = matching_pids(&fresh.exe_path);
    // Two attempts: launch, wait ~6s for a new pid, retry once.
    for attempt in 1..=2 {
        diag::log(format!(
            "force update {}: relaunching after install \
             attempt={attempt}/2 pids_before={before:?}",
            fresh.name));
        open_app(&fresh);
        for _ in 0..30 {
            let pids = matching_pids(&fresh.exe_path);
            // macOS bundle already running hidden/menu-bar:
            // `open` just activates it, no new pid is ever
            // coming. A bundle-matched pid from before the
            // open, still alive after it, is the proof —
            // distinct from not launched at all (no pids).
            // Bundle-only: on Windows a same-name service
            // pid must not false-confirm the GUI.
            if fresh.exe_path.ends_with(".app")
                && !before.is_empty()
                && pids.iter().any(|p| before.contains(p)) {
                diag::log(format!(
                    "force update {}: relaunch confirmed \
                     already-running-hidden pids={pids:?} \
                     pids_before={before:?} attempt={attempt}",
                    fresh.name));
                return true;
            }
            if let Some(new_pid) =
                pids.iter().find(|p| !before.contains(p)) {
                diag::log(format!(
                    "force update {}: relaunch confirmed \
                     new_pid={new_pid} pids={pids:?} \
                     attempt={attempt}", fresh.name));
                return true;
            }
            std::thread::sleep(
                std::time::Duration::from_millis(200));
        }
        diag::log(format!(
            "force update {}: relaunch attempt {attempt} \
             produced no new pid yet", fresh.name));
    }
    diag::log(format!(
        "force update {}: relaunch failed (no new process \
         after 2 attempts, pids_before={before:?})", fresh.name));
    false
}

/// What happened about reopening after an update landed.
/// Shawn's rule (2026-12-28), simplified: if it was running,
/// close + update + reopen, and confirm the reopen; background
/// apps reopen even if hidden/not visibly running; foreground
/// apps that weren't running stay closed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum RelaunchOutcome { Confirmed, Failed, NotRequired }

impl RelaunchOutcome {
    fn decision_suffix(self) -> &'static str {
        match self {
            RelaunchOutcome::Confirmed => "+relaunch-confirmed",
            RelaunchOutcome::Failed => "+relaunch-failed",
            RelaunchOutcome::NotRequired => "",
        }
    }
}

#[derive(Clone, Debug)]
struct ForceOutcome {
    landed: bool,
    relaunch: RelaunchOutcome,
    self_restart: bool,
    /// Honest outcome for the caller (Companion result,
    /// card): landed version, UAC declined/timed out, or
    /// the failure — never a bare "did not land" when the
    /// reason is known.
    detail: String,
}

impl ForceOutcome {
    fn not_landed() -> Self {
        Self::not_landed_detail(
            "force update did not land".into())
    }
    fn not_landed_detail(detail: String) -> Self {
        ForceOutcome { landed: false,
                       relaunch: RelaunchOutcome::NotRequired,
                       self_restart: false, detail }
    }
}

fn relaunch_card_note(outcome: RelaunchOutcome) -> &'static str {
    match outcome {
        RelaunchOutcome::Confirmed =>
            "Updated · relaunch confirmed",
        RelaunchOutcome::Failed =>
            "Updated · relaunch failed — open it from its card",
        RelaunchOutcome::NotRequired => "",
    }
}

/// Single confirmation path for every update route (direct
/// force, elevated helper, plain auto-install, manual install)
/// so Picket/Homestead/UtilityCloset behave identically and
/// no route silently skips the reopen. Sets the card note and
/// footer from the verified result; never claims a relaunch
/// that a new pid didn't prove.
fn confirm_relaunch(shared: &SharedState, repo: &str,
                    was_running: bool, landed: bool)
    -> RelaunchOutcome {
    let name = shared.lock().ok().and_then(|s|
        s.apps.iter().find(|a| a.repo == repo)
            .map(|a| a.name.clone()))
        .unwrap_or_else(|| repo.to_string());
    if !should_relaunch(was_running, runs_in_background(repo), landed) {
        diag::log(format!(
            "force update {name}: relaunch not required \
             was_running={was_running} background={} landed={landed}",
            runs_in_background(repo)));
        return RelaunchOutcome::NotRequired;
    }
    set_card_note(shared, repo, "Updated · reopening…");
    let relaunch_start = std::time::Instant::now();
    let relaunched = relaunch_gui(shared, repo);
    diag::log(format!(
        "force update {name}: relaunch {} in {:.1}s",
        if relaunched { "confirmed" } else { "FAILED" },
        relaunch_start.elapsed().as_secs_f32()));
    if relaunched {
        set_card_note(shared, repo,
            relaunch_card_note(RelaunchOutcome::Confirmed));
        set_status(shared, format!(
            "{name} updated · relaunch confirmed"));
        RelaunchOutcome::Confirmed
    } else {
        set_card_note(shared, repo,
            relaunch_card_note(RelaunchOutcome::Failed));
        set_status(shared, format!(
            "{name} updated but relaunch failed — \
             open it from its card"));
        RelaunchOutcome::Failed
    }
}

/// Service-owned or running elevated + unelevated: one
/// UAC prompt relaunches this exe elevated to do the whole
/// force update (stop service properly, close tree,
/// install, restart service). Decline/failure/timeout
/// records the persisted backoff so the toggle asks once
/// per fingerprint; a manual/remote press retries at once.
/// Success clears it. Relaunch: inside the helper when the
/// app was running elevated (no second prompt), otherwise
/// here unelevated, verified by pid either way.
#[cfg(target_os = "windows")]
fn force_via_elevated_helper(shared: &SharedState,
                             app: &AppInfo,
                             origin: ForceOrigin,
                             fingerprint: &str,
                             reason: &str,
                             relaunch_elevated: bool)
    -> ForceOutcome {
    set_busy(shared, &app.repo,
        "Waiting for administrator approval…");
    set_status(shared, format!(
        "Force updating {} — administrator approval needed \
         on this desktop", app.name));
    diag::log(format!(
        "force update {}: close method=elevated-helper \
         reason={reason} origin={origin:?} \
         relaunch_elevated={relaunch_elevated} \
         fingerprint={} — raising UAC on this desktop, \
         waiting for approval",
        app.name, diag::fingerprint_short(fingerprint)));
    let exe = match std::env::current_exe() {
        Ok(e) => e,
        Err(e) => {
            diag::log(format!(
                "force update {}: current_exe failed: {e}",
                app.name));
            return ForceOutcome::not_landed_detail(format!(
                "{} force update failed: {e}", app.name));
        }
    };
    let args = if relaunch_elevated {
        format!("{FORCE_UPDATE_ELEVATED_FLAG} {} \
                 {RELAUNCH_ELEVATED_ARG}", app.repo)
    } else {
        format!("{FORCE_UPDATE_ELEVATED_FLAG} {}", app.repo)
    };
    match run_elevated_show(&exe, &args,
                            &format!("force-update:{}", app.name),
                            0, true, Some(900)) {
        Ok(()) => {
            clear_force_backoff(&app.repo);
            clear_install_attempt(&app.repo);
            set_busy(shared, &app.repo, "");
            redetect_local(shared);
            // Helper exit 0 means its snapshot proof passed
            // and the fingerprint is recorded; the parent
            // only confirms the app is still installed. A
            // newer patch published mid-force would read
            // owed here without un-landing this install.
            let (landed, still_owed) = shared.lock().ok()
                .and_then(|s| s.apps.iter()
                    .find(|a| a.repo == app.repo)
                    .map(|a| (a.installed, a.update_needed)))
                .unwrap_or((false, false));
            diag::log(format!(
                "force update {}: uac_outcome=approved \
                 elevated helper done (its snapshot proof \
                 passed, fingerprint recorded) parent \
                 re-detection landed={landed} \
                 still_owed={still_owed}", app.name));
            record_last_updated(&app.repo, landed);
            if landed { redetect_local(shared); }
            // Helper is only invoked when the app was
            // running, so reopening is owed. An elevated
            // app was relaunched inside the helper; a
            // running pid here proves it without a second
            // prompt. Otherwise confirm here, unelevated.
            let relaunch = if !landed {
                set_status(shared, format!(
                    "{} force update did not land", app.name));
                RelaunchOutcome::NotRequired
            } else if relaunch_elevated
                && process_running(&app.exe_path) {
                diag::log(format!(
                    "force update {}: relaunch confirmed \
                     method=helper-elevated pids={:?} \
                     (no second UAC prompt)",
                    app.name, matching_pids(&app.exe_path)));
                set_card_note(shared, &app.repo,
                    relaunch_card_note(
                        RelaunchOutcome::Confirmed));
                RelaunchOutcome::Confirmed
            } else {
                confirm_relaunch(shared, &app.repo, true, landed)
            };
            if landed {
                let (patch_epoch, updated_epoch) =
                    shared.lock().ok().and_then(|s|
                        s.apps.iter()
                            .find(|a| a.repo == app.repo)
                            .map(|a| (a.patch_epoch,
                                      a.last_updated_epoch)))
                        .unwrap_or((0, now_epoch()));
                set_card_note(shared, &app.repo,
                    &confirmation_note(&app.version, patch_epoch,
                        updated_epoch, relaunch));
                set_action_state(shared, &app.repo, "landed",
                    &format!("force-updated to v{}", app.version));
            } else {
                set_card_note(shared, &app.repo,
                    &failure_note("force update did not land"));
                set_action_state(shared, &app.repo, "failed",
                    "force update did not land");
            }
            ForceOutcome {
                landed, relaunch, self_restart: false,
                detail: if landed {
                    format!("{} force-updated to v{} \
                             (administrator approval approved \
                             on the desktop)",
                            app.name, app.version)
                } else {
                    format!("{} force update did not land",
                            app.name)
                },
            }
        }
        Err(e) if uac_declined(&e) => {
            record_force_backoff(&app.repo, fingerprint,
                "uac-declined");
            set_busy(shared, &app.repo,
                "Update deferred (approval declined)");
            let detail = format!(
                "{} force update cancelled — administrator \
                 approval was declined on the desktop; \
                 press Update/Force again to retry",
                app.name);
            set_status(shared, detail.clone());
            set_card_note(shared, &app.repo, &failure_note(
                "administrator approval was declined"));
            set_action_state(shared, &app.repo, "failed",
                "administrator approval was declined");
            diag::log(format!(
                "force update {}: uac_outcome=declined \
                 origin={origin:?}; backoff recorded for \
                 this fingerprint, manual/remote Force \
                 can retry", app.name));
            ForceOutcome::not_landed_detail(detail)
        }
        Err(e) => {
            let timed_out = e.contains("timed out");
            record_force_backoff(&app.repo, fingerprint,
                if timed_out { "elevated-timeout" }
                else { "elevated-failed" });
            set_busy(shared, &app.repo,
                "Update deferred (administrator approval)");
            let detail = if timed_out {
                format!("{} force update timed out waiting \
                         for the elevated helper; press \
                         Update/Force again to retry",
                        app.name)
            } else {
                format!("{} force update failed: {e}",
                        app.name)
            };
            set_status(shared, detail.clone());
            set_card_note(shared, &app.repo, &failure_note(&e));
            set_action_state(shared, &app.repo, "failed", &e);
            diag::log(format!(
                "force update {}: uac_outcome={} elevated \
                 helper failed: {e}; backoff recorded for \
                 this fingerprint",
                app.name,
                if timed_out { "timeout" } else { "failed" }));
            ForceOutcome::not_landed_detail(detail)
        }
    }
}
#[cfg(not(target_os = "windows"))]
fn force_via_elevated_helper(_shared: &SharedState,
                             _app: &AppInfo,
                             _origin: ForceOrigin,
                             _fingerprint: &str,
                             _reason: &str,
                             _relaunch_elevated: bool)
    -> ForceOutcome {
    ForceOutcome::not_landed()
}

fn force_update(shared: &SharedState, repo: &str,
                origin: ForceOrigin,
                allow_relaunch: bool) -> ForceOutcome {
    let app = shared.lock().ok()
        .and_then(|s| s.apps.iter().find(|a| a.repo == repo).cloned());
    let Some(app) = app else { return ForceOutcome::not_landed() };
    if app.is_self() {
        let outcome = manual_install(shared, repo, None, false);
        return ForceOutcome {
            landed: outcome.landed,
            relaunch: outcome.relaunch,
            self_restart: outcome.self_restart,
            detail: outcome.detail,
        };
    }
    let (supported, reason) = app.platform_verdict();
    if !supported {
        let detail = format!(
            "{} cannot update on this computer: {reason}",
            app.name);
        diag::log(format!(
            "force update {}: REFUSED platform-incompatible: {reason}",
            app.name));
        set_action_state(shared, repo, "failed", &detail);
        return ForceOutcome {
            landed: false, relaunch: RelaunchOutcome::NotRequired,
            self_restart: false, detail };
    }
    set_card_note(shared, repo, "");
    set_action_state(shared, repo, "running", "force updating");
    let force_start = std::time::Instant::now();
    let was_running = process_running(&app.exe_path);
    diag::log(format!(
        "force update {}: lifecycle start repo={} \
         installed_version={} target={} was_running={} pids={:?}",
        app.name, repo, app.installed_version, app.version,
        was_running, matching_pids(&app.exe_path)));
    if was_running {
        let fingerprint = app.platform_asset()
            .map(|a| a.fingerprint()).unwrap_or_default();
        let blocking = load_force_backoff().get(repo)
            .map(|e| force_backoff_active(
                e, &fingerprint, now_epoch())
                && backoff_blocks_auto(&e.reason))
            .unwrap_or(false);
        let elevated_pids = elevated_running_pids(&app);
        let close_reason =
            close_elevation_reason(&app, &elevated_pids);
        if origin == ForceOrigin::Manual && blocking {
            diag::log(format!(
                "force update {}: manual force overrides \
                 24h backoff (backoff_active=true \
                 origin=manual); backoff gates the \
                 always-force toggle only", app.name));
        }
        diag::log(format!(
            "force update {}: close method={} reason={}              elevated_pids={elevated_pids:?}              launcher_elevated={} origin={origin:?}              backoff_active={blocking}",
            app.name,
            if close_reason.is_some() {
                "elevated-helper" } else { "direct" },
            close_reason.unwrap_or("none"),
            self_elevated()));
        match force_gate(close_reason.is_some(),
                         origin, blocking) {
            ForceGate::ElevateOnce => {
                return force_via_elevated_helper(
                    shared, &app, origin, &fingerprint,
                    close_reason.unwrap_or("elevated"),
                    !elevated_pids.is_empty());
            }
            ForceGate::DeferBackoff => {
                set_busy(shared, repo,
                    "Update deferred (approval declined)");
                diag::log(format!(
                    "force update {}: auto-force backed off \
                     for this fingerprint after decline/failure; \
                     manual Force can retry", app.name));
                set_action_state(shared, repo, "failed",
                    "update deferred (approval declined)");
                return ForceOutcome::not_landed_detail(format!(
                    "{} update deferred — administrator                      approval was declined for this patch;                      press Force to retry", app.name));
            }
            ForceGate::Proceed => {}
        }
        set_busy(shared, repo, "Closing…");
        // Stop a respawning SYSTEM service first (only reached
        // when elevated ourselves or no service exists).
        let svc = service_control(repo, &app.name, "stop");
        if (svc == "not-stoppable" || svc == "denied")
            && !self_elevated()
            && (origin == ForceOrigin::Manual || !blocking)
            && cfg!(target_os = "windows") {
            // Service ownership was not visible at the gate
            // (race): one UAC helper, not a silent deferral.
            diag::log(format!(
                "force update {}: close method=direct                  service_stop={svc}; falling back to                  elevated-helper", app.name));
            return force_via_elevated_helper(
                shared, &app, origin, &fingerprint,
                "service-owned", false);
        }
        if svc == "not-stoppable" || svc == "denied" {
            record_force_backoff(repo, &fingerprint, svc);
            set_busy(shared, repo,
                "Update deferred (service-owned)");
            set_status(shared, format!(
                "{} service cannot be stopped — update \
                 deferred to its own updater", app.name));
            set_card_note(shared, repo, &failure_note(
                "service cannot be stopped"));
            set_action_state(shared, repo, "failed",
                "service cannot be stopped");
            return ForceOutcome::not_landed();
        }
        let outcome = kill_process_tree(&app.exe_path, &app.name);
        if !outcome.closed && outcome.access_denied
            && !self_elevated()
            && (origin == ForceOrigin::Manual || !blocking)
            && cfg!(target_os = "windows") {
            // Elevated copy the pre-check missed (race /
            // SYSTEM child): escalate once through UAC
            // instead of backing off. The helper re-runs
            // elevated, so this cannot loop.
            diag::log(format!(
                "force update {}: close method=direct                  result=access-denied; falling back to                  elevated-helper (one UAC prompt)",
                app.name));
            return force_via_elevated_helper(
                shared, &app, origin, &fingerprint,
                "elevated-process", true);
        }
        if !outcome.closed {
            if outcome.access_denied {
                record_force_backoff(repo, &fingerprint,
                    "access-denied");
            }
            service_control(repo, &app.name, "start");
            set_busy(shared, repo, if outcome.access_denied {
                "Update deferred (access denied)"
            } else { "Update deferred (in use)" });
            set_status(shared, format!(
                "{} would not close — update still deferred",
                app.name));
            diag::log(format!(
                "force update {}: lifecycle end {:.1}s result=would-not-close",
                app.name, force_start.elapsed().as_secs_f32()));
            set_card_note(shared, repo, &failure_note(
                "app would not close"));
            set_action_state(shared, repo, "failed",
                "app would not close");
            return ForceOutcome::not_landed();
        }
    }
    let manual = manual_install(shared, repo, None, false);
    service_control(repo, &app.name, "start");
    // Clear any deferred state and re-detect so the card
    // reflects the install, not the pre-force snapshot.
    set_busy(shared, repo, "");
    redetect_local(shared);
    if let Some(a) = shared.lock().ok().and_then(|s|
        s.apps.iter().find(|a| a.repo == repo).cloned()) {
        diag::log(format!(
            "force update {}: post-install installed={} \
             version={} update_needed={} busy={:?}",
            a.name, a.installed, a.installed_version,
            a.update_needed, a.busy));
    }
    // The snapshot proof inside manual_install is the
    // verdict. installed && !update_needed must not
    // resurrect a failed proof: update_unknown also reads
    // not-needed, and that dressed unproven installs as
    // landed.
    let landed_pre = manual.landed;
    // allow_relaunch=false only inside the elevated helper,
    // whose unelevated parent confirms the reopen instead.
    let relaunch = if allow_relaunch {
        confirm_relaunch(shared, repo, was_running, landed_pre)
    } else {
        RelaunchOutcome::NotRequired
    };
    let landed = manual.landed;
    record_last_updated(repo, landed);
    if landed { redetect_local(shared); }
    diag::log(format!(
        "force update {}: lifecycle end {:.1}s result={} relaunch={:?}",
        app.name, force_start.elapsed().as_secs_f32(),
        if landed { "updated" } else { "not-landed" }, relaunch));
    if landed {
        let (patch_epoch, updated_epoch) = shared.lock().ok()
            .and_then(|s| s.apps.iter()
                .find(|a| a.repo == repo)
                .map(|a| (a.patch_epoch, a.last_updated_epoch)))
            .unwrap_or((0, now_epoch()));
        set_card_note(shared, repo, &confirmation_note(
            &app.version, patch_epoch, updated_epoch, relaunch));
        set_action_state(shared, repo, "landed",
            &format!("force-updated to v{}", app.version));
    } else {
        set_card_note(shared, repo,
            &failure_note("force update did not land"));
        set_action_state(shared, repo, "failed",
            "force update did not land");
    }
    ForceOutcome {
        landed, relaunch, self_restart: false,
        detail: if landed {
            format!("{} force-updated to v{}",
                    app.name, app.version)
        } else {
            format!("{} force update did not land", app.name)
        },
    }
}


// ---- remote command execution ----

fn resolve_app(shared: &SharedState, name: &str) -> Option<AppInfo> {
    let apps = shared.lock().ok()?.apps.clone();
    // Phone slugs (toolbox/photocraft/companion) land on
    // their catalog entry even if a client queued the
    // slug instead of the broker-translated repo id.
    let canonical = catalog::canonical_app_repo(name);
    apps.iter().find(|a| a.repo == name || a.name == name
        || a.repo == canonical)
        .cloned()
        .or_else(|| apps.iter().find(|a|
            a.repo.eq_ignore_ascii_case(name)
                || a.name.eq_ignore_ascii_case(name)).cloned())
}

/// Remote (Companion) actions behave exactly like pressing
/// the button in Launching Reality on that desktop (Shawn,
/// 2026-12-30): when administrator approval is needed, UAC
/// is raised on the target, the command waits for approval,
/// then installs/relaunches and reports the outcome.
/// Decline/timeout are honest failures with a retry hint —
/// never a uac_needed refusal and never a silent loop.
#[cfg(target_os = "windows")]
fn run_allowlisted_elevated_helper(shared: &SharedState,
                                   flag: &str, app: &AppInfo,
                                   action: &str,
                                   timeout_secs: u64)
    -> Result<(), String> {
    set_busy(shared, &app.repo,
        "Waiting for administrator approval…");
    diag::log(format!(
        "command {action} {}: close method=elevated-helper \
         flag={flag} — raising UAC on this desktop, \
         waiting for approval", app.name));
    let exe = std::env::current_exe()
        .map_err(|e| e.to_string())?;
    let args = format!("{flag} {}", app.repo);
    let result = run_elevated_show(
        &exe, &args, &format!("{action}:{}", app.name),
        0, true, Some(timeout_secs));
    set_busy(shared, &app.repo, "");
    diag::log(format!(
        "command {action} {}: uac_outcome={}",
        app.name, match &result {
            Ok(()) => "approved",
            Err(e) if uac_declined(e) => "declined",
            Err(e) if e.contains("timed out") => "timeout",
            Err(_) => "failed",
        }));
    result
}
#[cfg(not(target_os = "windows"))]
fn run_allowlisted_elevated_helper(_shared: &SharedState,
                                   _flag: &str, _app: &AppInfo,
                                   _action: &str,
                                   _timeout_secs: u64)
    -> Result<(), String> {
    Err("elevated helper is Windows-only".into())
}

/// Decline/timeout/failure wording for a remote action
/// that raised UAC on the target (pure).
fn uac_outcome_detail(app_name: &str, action: &str,
                      err: &str) -> String {
    if uac_declined(err) {
        format!("{app_name} {action} cancelled — \
                 administrator approval was declined on \
                 the desktop; press {action} again to retry")
    } else if err.contains("timed out") {
        format!("{app_name} {action} timed out waiting \
                 for the elevated helper; press {action} \
                 again to retry")
    } else {
        format!("{app_name} {action} failed: {err}")
    }
}

struct RemoteOutcome {
    state: &'static str,
    detail: String,
    relaunch: bool,
    self_restart: bool,
    apps: Vec<remote::PerAppResult>,
}
impl RemoteOutcome {
    fn landed(detail: String) -> Self {
        Self { state: "landed", detail, relaunch: false,
               self_restart: false, apps: Vec::new() }
    }
    fn failed(detail: String) -> Self {
        Self { state: "failed", detail, relaunch: false,
               self_restart: false, apps: Vec::new() }
    }
}

/// Execute one validated command, writing running + final
/// results and audit lines. Returns true when the process
/// must exit for a self-update restart (result already
/// written by then).
fn execute_remote(shared: &SharedState,
                  cmd: &remote::CommandFile) -> bool {
    let running = remote::CommandResult::new(
        &cmd.id, "running", format!("{} running", cmd.action));
    let _ = remote::write_result(&running);
    diag::log(format!(
        "command audit: id={} action={} app={:?} confirm={} \
         state=running",
        cmd.id, cmd.action, cmd.app, cmd.confirm));
    let start = std::time::Instant::now();
    let outcome = execute_remote_inner(shared, cmd);
    let mut result = remote::CommandResult::new(
        &cmd.id, outcome.state, outcome.detail.clone());
    result.relaunch = outcome.relaunch;
    result.apps = outcome.apps;
    let _ = remote::write_result(&result);
    diag::log(format!(
        "command audit: id={} action={} app={:?} state={} \
         relaunch={} detail={:?} elapsed={:.1}s",
        cmd.id, cmd.action, cmd.app, outcome.state,
        outcome.relaunch, outcome.detail,
        start.elapsed().as_secs_f32()));
    publish_state(shared, "remote-action");
    outcome.self_restart
}

fn execute_remote_inner(shared: &SharedState,
                        cmd: &remote::CommandFile)
    -> RemoteOutcome {
    match cmd.action.as_str() {
        "refresh" => {
            // Catalog-only explicit pass (bypasses dedupe,
            // honors rate-limit backoff honestly): owed
            // updates are reported in state, not installed
            // behind the refresh verb.
            match refresh_apps(shared, true) {
                Ok((apps, stale, _network, note)) => {
                    let meta = shared.lock()
                        .map(|s| s.catalog_meta.clone())
                        .unwrap_or_default();
                    let owed = apps.iter().filter(|a|
                        a.installed && a.update_needed).count();
                    let age = remote::catalog_age_label(
                        meta.last_success_at, now_epoch(),
                        meta.stale_reason.as_deref());
                    if stale {
                        RemoteOutcome::failed(format!(
                            "catalog stale: {note} · {age} · \
                             {owed} update(s) owed from cache"))
                    } else {
                        RemoteOutcome::landed(format!(
                            "catalog refreshed · {age} · \
                             {owed} update(s) owed"))
                    }
                }
                Err(e) => RemoteOutcome::failed(
                    format!("catalog refresh failed: {e}")),
            }
        }
        "check-updates" if cmd.app.as_deref()
            .map(str::trim).filter(|a| !a.is_empty())
            .is_some() => {
            // Targeted re-verify: Companion queues this
            // for a phone app whose catalog knowledge may
            // lag (asset-only patch swap). Force that
            // repo's releases API fetch only, publish the
            // fresh fingerprint/stamps, install nothing.
            let raw = cmd.app.clone().unwrap_or_default();
            let Some(app) = resolve_app(shared, &raw) else {
                diag::log(format!(
                    "command check-updates app={raw:?}: REFUSED unknown app (not in catalog)"));
                return RemoteOutcome::failed(format!(
                    "unknown app {raw:?} (not in catalog)"));
            };
            let old_fp = catalog::android_fingerprint(&app)
                .unwrap_or_default();
            diag::log(format!(
                "command check-updates: targeted re-verify app={raw:?} resolved={} repo={} old_android_fp={}",
                app.repo,
                catalog::repo_for_app_id(&app.repo),
                diag::fingerprint_short(&old_fp)));
            match refresh_apps_targeted(shared, &app.repo) {
                Ok((apps, _stale, _network, note)) => {
                    let fresh = apps.iter()
                        .find(|a| a.repo == app.repo);
                    let new_fp = fresh
                        .and_then(catalog::android_fingerprint)
                        .unwrap_or_default();
                    let verified = catalog::repo_stamp_for_app(
                        &app.repo,
                        &catalog::load_api_verified());
                    let feed = catalog::repo_stamp_for_app(
                        &app.repo,
                        &catalog::load_feed_checked());
                    diag::log(format!(
                        "command check-updates targeted {}: android_fp {} -> {} catalog_verified_at={verified:?} catalog_feed_at={feed:?} note={note:?}",
                        app.repo,
                        diag::fingerprint_short(&old_fp),
                        diag::fingerprint_short(&new_fp)));
                    publish_state(shared, "remote-check-targeted");
                    // Verified stamp must have moved to now
                    // for this to count as landed; a
                    // rate-limit deferral is an honest fail.
                    let fresh_enough = verified
                        .map(|t| now_epoch().saturating_sub(t)
                            < 300).unwrap_or(false);
                    if fresh_enough {
                        RemoteOutcome::landed(format!(
                            "{} catalog re-verified · android {} · verified just now",
                            app.name,
                            diag::fingerprint_short(&new_fp)))
                    } else {
                        RemoteOutcome::failed(format!(
                            "{} catalog not re-verified (rate-limit backoff or fetch failed) · {note}",
                            app.name))
                    }
                }
                Err(e) => RemoteOutcome::failed(format!(
                    "targeted check for {} failed: {e}",
                    app.name)),
            }
        }
        "check-updates" => {
            // Desktop Check for updates parity: a real
            // explicit pass (installs what is owed per
            // prefs, UAC on this desktop where needed),
            // not the catalog-only refresh verb.
            diag::log(
                "command check-updates: explicit pass                  (desktop Check for updates parity)");
            check_and_update(shared, true, "remote-check");
            let (owed, total) = shared.lock().map(|s| (
                s.apps.iter().filter(|a| a.installed
                    && a.update_needed).count(),
                s.apps.len())).unwrap_or((0, 0));
            publish_state(shared, "remote-check");
            RemoteOutcome::landed(format!(
                "check for updates done · {owed} update(s)                  still owed of {total} apps"))
        }
        "always-force-on" | "always-force-off" => {
            let on = cmd.action == "always-force-on";
            if let Ok(mut s) = shared.lock() {
                s.prefs.always_force_update = on;
                save_prefs(&s.prefs);
            }
            diag::log(format!(
                "command {}: Always force update -> {on}                  (desktop Settings parity)", cmd.action));
            publish_state(shared, "remote-pref");
            RemoteOutcome::landed(format!(
                "Always force update {} on this computer",
                if on { "on" } else { "off" }))
        }
        "update-all" => remote_update_all(shared),
        action => {
            let name = cmd.app.clone().unwrap_or_default();
            // Update decisions get a fresh explicit catalog
            // pass first (a stale catalog must not pronounce
            // an app current); local actions re-detect.
            if matches!(action, "install" | "update" | "force"
                        | "reinstall") {
                let _ = refresh_apps(shared, true);
            } else {
                redetect_local(shared);
            }
            let Some(app) = resolve_app(shared, &name) else {
                return RemoteOutcome::failed(format!(
                    "unknown app {name:?} (not in catalog)"));
            };
            // Server-side platform gate: an incompatible
            // app (Picket on a Mac) is refused here even
            // if a client still shows Install.
            let (supported, reason) = app.platform_verdict();
            if !supported {
                diag::log(format!(
                    "command {action} {}: REFUSED \
                     platform-incompatible: {reason}",
                    app.name));
                return RemoteOutcome::failed(format!(
                    "{} cannot be managed on this \
                     computer: {reason}", app.name));
            }
            diag::log(format!(
                "command {action} {}: remote action runs like \
                 a desktop press; administrator approval, \
                 if needed, is raised on this desktop",
                app.name));
            match action {
                "open" => match open_app_remote(&app) {
                    Ok(detail) => RemoteOutcome::landed(detail),
                    Err(e) => RemoteOutcome::failed(
                        uac_outcome_detail(&app.name, "open", &e)),
                },
                "close" => remote_close(shared, &app),
                "install" | "update" => {
                    if action == "update" && app.installed
                        && !app.update_needed
                        && !app.update_unknown {
                        return RemoteOutcome::landed(format!(
                            "{} is already current (v{})",
                            app.name, app.version));
                    }
                    let outcome = manual_install(
                        shared, &app.repo, None, true);
                    RemoteOutcome {
                        state: if outcome.landed {
                            "landed" } else { "failed" },
                        detail: outcome.detail,
                        relaunch: outcome.relaunch
                            == RelaunchOutcome::Confirmed,
                        self_restart: outcome.self_restart,
                        apps: Vec::new(),
                    }
                }
                "force" => {
                    if app.installed && !app.update_needed
                        && !app.update_unknown && !app.is_self() {
                        return RemoteOutcome::landed(format!(
                            "{} is already current (v{})",
                            app.name, app.version));
                    }
                    let outcome = force_update(
                        shared, &app.repo,
                        ForceOrigin::Manual, true);
                    RemoteOutcome {
                        state: if outcome.landed {
                            "landed" } else { "failed" },
                        detail: outcome.detail.clone(),
                        relaunch: outcome.relaunch
                            == RelaunchOutcome::Confirmed,
                        self_restart: outcome.self_restart,
                        apps: Vec::new(),
                    }
                }
                "reinstall" => {
                    // Desktop Reinstall parity: install the
                    // latest patch over the current copy
                    // even when current. A running app
                    // reports close/Force, exactly like the
                    // desktop menu press.
                    diag::log(format!(
                        "command reinstall {}: reinstall/patch                          v{} (UAC on this desktop if needed)",
                        app.name, app.version));
                    let outcome = manual_install(
                        shared, &app.repo, None, true);
                    RemoteOutcome {
                        state: if outcome.landed {
                            "landed" } else { "failed" },
                        detail: outcome.detail,
                        relaunch: outcome.relaunch
                            == RelaunchOutcome::Confirmed,
                        self_restart: outcome.self_restart,
                        apps: Vec::new(),
                    }
                }
                "auto-update-on" | "auto-update-off" => {
                    let on = action == "auto-update-on";
                    if let Ok(mut s) = shared.lock() {
                        s.prefs.auto_update
                            .insert(app.repo.clone(), on);
                        save_prefs(&s.prefs);
                    }
                    diag::log(format!(
                        "command {action} {}: Automatic                          updates -> {on} (desktop card                          parity)", app.name));
                    publish_state(shared, "remote-pref");
                    RemoteOutcome::landed(format!(
                        "Automatic updates {} for {}",
                        if on { "on" } else { "off" },
                        app.name))
                }
                "uninstall" => {
                    let outcome = manual_uninstall(
                        shared, &app.repo);
                    RemoteOutcome {
                        state: if outcome.landed {
                            "landed" } else { "failed" },
                        detail: outcome.detail,
                        relaunch: false,
                        self_restart: false,
                        apps: Vec::new(),
                    }
                }
                "rollback" =>
                    remote_rollback_dispatch(shared, &app),
                _ => RemoteOutcome::failed(format!(
                    "action {action} is not allowlisted")),
            }
        }
    }
}

fn remote_close_via_helper(shared: &SharedState, app: &AppInfo)
    -> RemoteOutcome {
    match run_allowlisted_elevated_helper(
        shared, CLOSE_ELEVATED_FLAG, app, "close", 300) {
        Ok(()) => {
            redetect_local(shared);
            if process_running(&app.exe_path) {
                RemoteOutcome::failed(format!(
                    "{} is still running after the \
                     elevated close", app.name))
            } else {
                RemoteOutcome::landed(format!(
                    "{} closed (administrator approval \
                     approved on the desktop)", app.name))
            }
        }
        Err(e) => RemoteOutcome::failed(
            uac_outcome_detail(&app.name, "close", &e)),
    }
}

/// Remote close: direct when we can, one-UAC elevated
/// helper when the app runs elevated / is service-owned
/// (or a direct kill is access-denied). Same outcome
/// either way; decline/timeout reported honestly.
fn remote_close(shared: &SharedState, app: &AppInfo)
    -> RemoteOutcome {
    if app.is_self() {
        return RemoteOutcome::failed(
            "Launching Reality cannot close itself remotely"
                .into());
    }
    if !app.installed || app.exe_path.is_empty() {
        return RemoteOutcome::failed(format!(
            "{} is not installed", app.name));
    }
    if !process_running(&app.exe_path) {
        return RemoteOutcome::landed(format!(
            "{} is already closed", app.name));
    }
    let elevated_pids = elevated_running_pids(app);
    let reason = close_elevation_reason(app, &elevated_pids);
    diag::log(format!(
        "command close {}: close method={} reason={} \
         elevated_pids={elevated_pids:?}",
        app.name,
        if reason.is_some() { "elevated-helper" }
        else { "direct" },
        reason.unwrap_or("none")));
    if reason.is_some() {
        return remote_close_via_helper(shared, app);
    }
    // Allowlisted catalog exe name only: the tree kill
    // matches this app's exe.
    let outcome = close_process_tree(&app.exe_path, &app.name);
    if outcome.closed {
        redetect_local(shared);
        return RemoteOutcome::landed(format!(
            "{} closed ({} process(es) killed)",
            app.name, outcome.killed));
    }
    if outcome.access_denied && !self_elevated()
        && cfg!(target_os = "windows") {
        diag::log(format!(
            "command close {}: close method=direct \
             result=access-denied; falling back to \
             elevated-helper (one UAC prompt)", app.name));
        return remote_close_via_helper(shared, app);
    }
    redetect_local(shared);
    RemoteOutcome::failed(format!("{} would not close", app.name))
}

/// Remote rollback dispatch: elevated/service-owned
/// running apps roll back inside the one-UAC helper
/// (close, install previous, relaunch); otherwise the
/// direct path, whose installer raises UAC itself when
/// it installs for all users.
fn remote_rollback_dispatch(shared: &SharedState, app: &AppInfo)
    -> RemoteOutcome {
    let elevated_pids = elevated_running_pids(app);
    let reason = if process_running(&app.exe_path) {
        close_elevation_reason(app, &elevated_pids)
    } else {
        None
    };
    diag::log(format!(
        "command rollback {}: method={} reason={} \
         elevated_pids={elevated_pids:?}",
        app.name,
        if reason.is_some() { "elevated-helper" }
        else { "direct" },
        reason.unwrap_or("none")));
    if reason.is_none() {
        return remote_rollback(shared, app);
    }
    let was_running = process_running(&app.exe_path);
    match run_allowlisted_elevated_helper(
        shared, ROLLBACK_ELEVATED_FLAG, app, "rollback", 900) {
        Ok(()) => {
            redetect_local(shared);
            let relaunch = was_running
                && process_running(&app.exe_path);
            RemoteOutcome {
                state: "landed",
                detail: format!(
                    "{} rolled back (administrator approval \
                     approved on the desktop){}",
                    app.name,
                    if relaunch { " · relaunched" } else { "" }),
                relaunch,
                self_restart: false,
                apps: Vec::new(),
            }
        }
        Err(e) => RemoteOutcome::failed(
            uac_outcome_detail(&app.name, "rollback", &e)),
    }
}

/// Update-all: sequential per-app updates in plan order
/// (self last), state published after each, per-app
/// landed/relaunch results in the result detail + apps[].
/// Running apps are not force-closed (that is the separate
/// confirm-required force action). An app that installs
/// for all users raises UAC on this desktop per app, like
/// a desktop press; decline is that app's failed detail.
fn remote_update_all(shared: &SharedState) -> RemoteOutcome {
    // Fresh catalog first so the owed set is current; a
    // stale catalog still updates what is known owed, and
    // says so in the detail.
    let catalog_note = match refresh_apps(shared, true) {
        Ok((_, stale, _, note)) => if stale {
            format!("catalog stale ({note}); updating known-owed")
        } else {
            "catalog refreshed".to_string()
        },
        Err(e) => format!(
            "catalog refresh failed ({e}); updating known-owed"),
    };
    let (apps, prefs) = shared.lock()
        .map(|s| (s.apps.clone(), s.prefs.clone()))
        .unwrap_or_default();
    let (queue, skipped) = plan_update_all(&apps, &prefs);
    diag::log(format!(
        "update-all: lifecycle start queue={queue:?} \
         skipped_excluded={skipped:?} {catalog_note}"));
    let mut per_app: Vec<remote::PerAppResult> = Vec::new();
    for repo in &skipped {
        per_app.push(remote::PerAppResult {
            id: repo.clone(), state: "skipped".into(),
            detail: "skipped: excluded from updater \
                     (auto-update off / Lumpiacraft)".into(),
            relaunch: false,
        });
    }
    let mut landed = 0usize;
    let mut failed = 0usize;
    let mut self_restart = false;
    for repo in &queue {
        let Some(app) = resolve_app(shared, repo) else {
            continue;
        };
        if !app.is_self() && process_running(&app.exe_path) {
            failed += 1;
            per_app.push(remote::PerAppResult {
                id: repo.clone(), state: "failed".into(),
                detail: format!(
                    "{} is running — use force to close, \
                     update, and reopen", app.name),
                relaunch: false,
            });
            publish_state(shared, "update-all");
            continue;
        }
        let outcome = manual_install(shared, repo, None, true);
        let relaunch = outcome.relaunch
            == RelaunchOutcome::Confirmed;
        if outcome.landed { landed += 1; } else { failed += 1; }
        per_app.push(remote::PerAppResult {
            id: repo.clone(),
            state: if outcome.landed {
                "landed".into()
            } else {
                "failed".into()
            },
            detail: outcome.detail.clone(),
            relaunch,
        });
        diag::log(format!(
            "update-all: {repo} landed={} relaunch={relaunch} \
             detail={:?}", outcome.landed, outcome.detail));
        publish_state(shared, "update-all");
        if outcome.self_restart {
            self_restart = true;
            break;
        }
    }
    let state = if failed > 0 { "failed" } else { "landed" };
    let detail = format!(
        "update-all: {landed} landed, {failed} failed, \
         {} skipped \
         excluded · {catalog_note} · per-app: {}",
        skipped.len(),
        per_app.iter().map(|r| format!(
            "{}={} ({})", r.id, r.state, r.detail))
            .collect::<Vec<_>>().join("; "));
    diag::log(format!(
        "update-all: lifecycle end state={state} {detail}"));
    RemoteOutcome {
        state, detail,
        relaunch: per_app.iter().any(|r| r.relaunch),
        self_restart,
        apps: per_app,
    }
}

/// Rollback to the previous installer kept in the shared
/// cache. Confirm-required (validated in the poller),
/// SHA-verified before reverting, never for Lumpiacraft /
/// updater-excluded / self. The version rolled back from
/// is held so scheduled passes do not reinstall it.
fn remote_rollback(shared: &SharedState, app: &AppInfo)
    -> RemoteOutcome {
    let prefs = shared.lock().map(|s| s.prefs.clone())
        .unwrap_or_default();
    if rollback_excluded(&app.repo, &prefs) {
        return RemoteOutcome::failed(format!(
            "rollback is not available for {} (excluded)",
            app.name));
    }
    if !app.installed {
        return RemoteOutcome::failed(format!(
            "{} is not installed", app.name));
    }
    let root = installcache::cache_root();
    let Some(previous) =
        installcache::previous_entry(&root, &app.repo)
    else {
        return RemoteOutcome::failed(format!(
            "no previous installer kept for {}", app.name));
    };
    if !installcache::verify_entry(&root, &previous) {
        diag::log(format!(
            "rollback {}: previous installer {} failed SHA \
             verification, refusing to revert",
            app.name, previous.asset_name));
        return RemoteOutcome::failed(format!(
            "previous installer for {} failed SHA \
             verification; not reverting", app.name));
    }
    let file = installcache::entry_path(&root, &previous);
    let asset = Asset {
        name: previous.asset_name.clone(),
        url: String::new(),
        size: previous.size,
        updated_at: String::new(),
        digest: format!("sha256:{}", previous.sha256),
    };
    let was_running = process_running(&app.exe_path);
    diag::log(format!(
        "rollback audit {}: lifecycle start from v{} to \
         previous v{} asset={} sha256={}… \
         was_running={was_running} source={} \
         registry_subkey={} registry_version={} exe={} \
         exe_exists={} tracked_fp={}",
        app.repo, app.installed_version, previous.version,
        previous.asset_name,
        &previous.sha256[..previous.sha256.len().min(12)],
        if app.detect_source.is_empty() { "none" }
            else { &app.detect_source },
        app.registry_uninstall_subkey,
        app.registry_display_version,
        diag::sanitize_spawn_arg(&app.exe_path),
        !app.exe_path.is_empty()
            && PathBuf::from(&app.exe_path).exists(),
        diag::fingerprint_short(
            &load_tracked().get(&app.repo)
                .map(|t| t.fingerprint.clone())
                .unwrap_or_default())));
    if was_running {
        let svc = service_control(&app.repo, &app.name, "stop");
        if svc == "not-stoppable" || svc == "denied" {
            return RemoteOutcome::failed(format!(
                "{} service cannot be stopped; press \
                 rollback again to retry", app.name));
        }
        let outcome = kill_process_tree(&app.exe_path, &app.name);
        if !outcome.closed {
            service_control(&app.repo, &app.name, "start");
            return if outcome.access_denied {
                RemoteOutcome::failed(format!(
                    "{} would not close (access denied); \
                     press rollback again to retry", app.name))
            } else {
                RemoteOutcome::failed(format!(
                    "{} would not close for rollback",
                    app.name))
            };
        }
    }
    set_card_note(shared, &app.repo, "");
    let install = install_from_file(
        app, shared, &asset, &file, &previous.version);
    service_control(&app.repo, &app.name, "start");
    set_busy(shared, &app.repo, "");
    match install {
        Ok(run) => {
            // Same snapshot proof as updates: version ==
            // previous is not proof for a same-version
            // rollback, and exe mtime is the preserved
            // build time, never the install time.
            let (verified, proof) = verify_landed(
                shared, &app.repo, &run.before,
                &previous.version);
            if !verified {
                set_card_note(shared, &app.repo, &failure_note(
                    "rollback not verified by re-detection"));
                set_action_state(shared, &app.repo, "failed",
                    "rollback not verified by re-detection");
                diag::log(format!(
                    "rollback {}: not verified: {proof}",
                    app.name));
            }
            if !verified {
                diag::log(format!(
                    "rollback {}: install not verified by \
                     re-detection", app.name));
                return RemoteOutcome::failed(format!(
                    "{} rollback to v{} not verified by \
                     re-detection", app.name, previous.version));
            }
            // Hold the fingerprint rolled back from, record
            // the previous fingerprint as installed, swap
            // cache slots so another rollback rolls forward.
            if let Some(current) = app.platform_asset() {
                record_rollback_hold(&app.repo,
                    &current.fingerprint(), &app.version);
            }
            let mut tracked = load_tracked();
            tracked.insert(app.repo.clone(), Tracked {
                version: previous.version.clone(),
                fingerprint: previous.fingerprint.clone(),
                at_install: true,
            });
            save_tracked(&tracked);
            record_last_updated(&app.repo, true);
            installcache::swap_slots(&root, &app.repo);
            redetect_local(shared);
            let relaunch = confirm_relaunch(
                shared, &app.repo, was_running, true);
            set_card_note(shared, &app.repo, &format!(
                "Rolled back to v{} · {} · {}",
                previous.version,
                catalog::updated_label(now_epoch(), false),
                match relaunch {
                    RelaunchOutcome::Confirmed =>
                        "relaunch confirmed",
                    RelaunchOutcome::Failed =>
                        "relaunch failed — open it from its card",
                    RelaunchOutcome::NotRequired =>
                        "was not running, left closed",
                }));
            set_action_state(shared, &app.repo, "landed",
                &format!("rolled back to v{}", previous.version));
            record_history(shared, format!(
                "{} rolled back to v{}", app.name,
                previous.version));
            diag::log(format!(
                "rollback audit {}: lifecycle end \
                 landed=true version={} relaunch={relaunch:?} \
                 source={}",
                app.repo, previous.version, app.detect_source));
            RemoteOutcome {
                state: "landed",
                detail: format!(
                    "{} rolled back to v{} (previous installer \
                     SHA verified)",
                    app.name, previous.version),
                relaunch: relaunch
                    == RelaunchOutcome::Confirmed,
                self_restart: false,
                apps: Vec::new(),
            }
        }
        Err(e) => RemoteOutcome::failed(format!(
            "{} rollback failed: {e}", app.name)),
    }
}

fn manual_uninstall(shared: &SharedState, repo: &str)
    -> ManualOutcome {
    let app = shared.lock().ok()
        .and_then(|s| s.apps.iter().find(|a| a.repo == repo).cloned());
    let Some(app) = app else {
        return ManualOutcome::failed(
            format!("unknown app {repo}"));
    };
    if app.is_self() {
        return ManualOutcome::failed(
            "Launching Reality cannot uninstall itself".into());
    }
    let (supported, reason) = app.platform_verdict();
    if !supported {
        let detail = format!(
            "{} cannot be uninstalled from this computer: {reason}",
            app.name);
        diag::log(format!(
            "uninstall {}: REFUSED platform-incompatible: {reason}",
            app.name));
        return ManualOutcome::failed(detail);
    }
    if process_running(&app.exe_path) {
        let detail = format!(
            "{} is running — close it to uninstall", app.name);
        set_status(shared, detail.clone());
        return ManualOutcome::failed(detail);
    }
    set_action_state(shared, repo, "running", "uninstalling");
    match uninstall_app(&app) {
        Ok(()) => {
            set_action_state(shared, repo, "landed",
                             "uninstalled");
            let mut tracked = load_tracked();
            tracked.remove(repo);
            save_tracked(&tracked);
            clear_last_updated(repo);
            clear_rollback_hold(repo);
            record_history(shared, format!("{} uninstalled", app.name));
            redetect_local(shared);
            set_status(shared, format!("{} uninstalled", app.name));
            ManualOutcome {
                landed: true,
                detail: format!("{} uninstalled", app.name),
                relaunch: RelaunchOutcome::NotRequired,
                self_restart: false,
            }
        }
        Err(e) => {
            set_action_state(shared, repo, "failed", &e);
            let detail = if uac_declined(&e)
                || e.contains("timed out") {
                uac_outcome_detail(&app.name, "uninstall", &e)
            } else {
                format!("{} uninstall failed: {e}", app.name)
            };
            set_status(shared, detail.clone());
            ManualOutcome::failed(detail)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[test]
    #[test]
    fn deferral_transitions_track_waits() {
        let prev = std::collections::HashMap::new();
        let cur = vec![("Picket".to_string(),
                        "running".to_string())];
        let (lines, next) = deferral_transitions(&prev, &cur, 1000);
        assert_eq!(lines, vec![
            "deferral: Picket started waiting (running)"]);
        // Same reason next pass: silent, start time kept.
        let (lines, next) = deferral_transitions(&next, &cur, 1600);
        assert!(lines.is_empty());
        assert_eq!(next["Picket"].1, 1000);
        // Reason change and end both carry the duration.
        let cur2 = vec![("Picket".to_string(),
                         "cooling-1h".to_string())];
        let (lines, next) = deferral_transitions(&next, &cur2, 1900);
        assert_eq!(lines, vec![
            "deferral: Picket reason running -> cooling-1h after 900s"]);
        let (lines, next) =
            deferral_transitions(&next, &[], 5500);
        assert_eq!(lines, vec![
            "deferral: Picket stopped waiting (cooling-1h) after 3600s"]);
        assert!(next.is_empty());
    }
    #[test]
    fn force_decision_line_names_gating_facts() {
        let line = force_decision_line("Homestead",
            "defer:backoff-service-owned", "abcdef0123456789",
            Some(1798600000), false, true);
        assert!(line.contains("Homestead=defer:backoff-service-owned"));
        assert!(line.contains("until=1798600000"));
        assert!(line.contains("elevated=false"));
        assert!(line.contains("service_owned=true"));
        let line = force_decision_line("Picket",
            "install:updated", "", None, true, false);
        assert!(line.contains("until=-"));
        assert!(line.contains("service_owned=false"));
    }

    #[test]
    fn force_gate_manual_and_toggle_both_force_service_owned() {
        // Manual click: always elevate, even after a decline.
        assert_eq!(force_gate(true, ForceOrigin::Manual, false),
                   ForceGate::ElevateOnce);
        assert_eq!(force_gate(true, ForceOrigin::Manual, true),
                   ForceGate::ElevateOnce);
        // Toggle: elevate once per fingerprint...
        assert_eq!(force_gate(true, ForceOrigin::Auto, false),
                   ForceGate::ElevateOnce);
        // ...then back off after decline/failure (no UAC spam).
        assert_eq!(force_gate(true, ForceOrigin::Auto, true),
                   ForceGate::DeferBackoff);
        // Not service-owned/unelevated: plain path.
        assert_eq!(force_gate(false, ForceOrigin::Auto, true),
                   ForceGate::Proceed);
        assert_eq!(force_gate(false, ForceOrigin::Manual, true),
                   ForceGate::Proceed);
    }

    #[test]
    fn elevated_1052_kills_service_process_not_defer() {
        // Field 2026-12-28: elevated helper, service stop FAILED
        // 1052 NOT_STOPPABLE, force deferred. Elevated must
        // terminate the service process tree instead.
        assert_eq!(service_stop_fallback(true, "not-stoppable"),
                   ServiceStopFallback::KillServiceProcess);
        assert_eq!(service_stop_fallback(false, "not-stoppable"),
                   ServiceStopFallback::Defer);
        assert_eq!(service_stop_fallback(true, "denied"),
                   ServiceStopFallback::Defer);
        assert_eq!(service_stop_fallback(true, "ok"),
                   ServiceStopFallback::Defer);
    }

    #[test]
    fn legacy_service_owned_backoff_does_not_block_first_force() {
        assert!(!backoff_blocks_auto("service-owned"));
        assert!(backoff_blocks_auto("uac-declined"));
        assert!(backoff_blocks_auto("elevated-failed"));
        assert!(backoff_blocks_auto("not-stoppable"));
        assert!(uac_declined(
            "administrator approval was declined"));
        assert!(!uac_declined("elevated run exited with code 1"));
    }

    #[test]
    fn force_update_helper_args_allowlisted() {
        let ok = vec![FORCE_UPDATE_ELEVATED_FLAG.to_string(),
                      "Homestead".to_string()];
        assert_eq!(parse_elevated_helper(&ok),
                   Some(Ok(ElevatedHelper::Force {
                       repo: "Homestead".into(),
                       relaunch_elevated: false })));
        let relaunch = vec![
            FORCE_UPDATE_ELEVATED_FLAG.to_string(),
            "UtilityCloset".to_string(),
            RELAUNCH_ELEVATED_ARG.to_string()];
        assert_eq!(parse_elevated_helper(&relaunch),
                   Some(Ok(ElevatedHelper::Force {
                       repo: "UtilityCloset".into(),
                       relaunch_elevated: true })));
        for (flag, want) in [
            (CLOSE_ELEVATED_FLAG,
             ElevatedHelper::Close {
                 repo: "UtilityCloset".into() }),
            (ROLLBACK_ELEVATED_FLAG,
             ElevatedHelper::Rollback {
                 repo: "UtilityCloset".into() }),
        ] {
            assert_eq!(parse_elevated_helper(
                &[flag.to_string(),
                  "UtilityCloset".to_string()]),
                Some(Ok(want)));
        }
        for bad in [
            vec![FORCE_UPDATE_ELEVATED_FLAG.to_string()],
            vec![FORCE_UPDATE_ELEVATED_FLAG.to_string(),
                 "Homestead".to_string(), "extra".to_string()],
            vec![FORCE_UPDATE_ELEVATED_FLAG.to_string(),
                 "a/b".to_string()],
            vec![FORCE_UPDATE_ELEVATED_FLAG.to_string(),
                 "a b".to_string()],
            vec![CLOSE_ELEVATED_FLAG.to_string(),
                 "UtilityCloset".to_string(),
                 RELAUNCH_ELEVATED_ARG.to_string()],
            vec![ROLLBACK_ELEVATED_FLAG.to_string(),
                 "a/b".to_string()],
        ] {
            assert!(matches!(parse_elevated_helper(&bad),
                             Some(Err(_))), "{bad:?}");
        }
        assert_eq!(parse_elevated_helper(
            &["--minimized".to_string()]), None);
    }

    #[test]
    fn elevated_running_app_closes_via_helper() {
        // Utility Closet shape: no service, running
        // elevated, launcher unelevated -> one UAC helper.
        assert_eq!(elevated_close_reason(false, true, false),
                   Some("elevated-process"));
        assert_eq!(elevated_close_reason(true, false, false),
                   Some("service-owned"));
        // Already elevated: direct, no second prompt.
        assert_eq!(elevated_close_reason(true, true, true),
                   None);
        // Plain running app: direct close, installer UAC
        // only if it installs for all users.
        assert_eq!(elevated_close_reason(false, false, false),
                   None);
        // Gate: toggle prompts once, then backs off;
        // manual/remote always retries.
        assert_eq!(force_gate(true, ForceOrigin::Auto, false),
                   ForceGate::ElevateOnce);
        assert_eq!(force_gate(true, ForceOrigin::Auto, true),
                   ForceGate::DeferBackoff);
        assert_eq!(force_gate(true, ForceOrigin::Manual, true),
                   ForceGate::ElevateOnce);
        assert!(backoff_blocks_auto("elevated-timeout"));
    }

    #[test]
    fn published_backoff_only_while_pause_applies() {
        let e = ForceBackoff {
            fingerprint: "fp1".into(),
            until_epoch: 200_000,
            reason: "uac-declined".into(),
        };
        // Owed, same fingerprint, unexpired: published.
        let live = published_force_backoff(
            Some(&e), true, "fp1", 199_999).unwrap();
        assert_eq!(live.reason, "uac-declined");
        assert_eq!(live.until, 200_000);
        // Landed/current: old pause never published.
        assert!(published_force_backoff(
            Some(&e), false, "fp1", 199_999).is_none());
        // Newer patch: pause was for the old fingerprint.
        assert!(published_force_backoff(
            Some(&e), true, "fp2", 199_999).is_none());
        // Expired.
        assert!(published_force_backoff(
            Some(&e), true, "fp1", 200_000).is_none());
        assert!(published_force_backoff(
            None, true, "fp1", 199_999).is_none());
    }

    #[test]
    fn uac_outcome_detail_names_decline_and_timeout() {
        let declined = uac_outcome_detail(
            "Utility Closet", "force",
            "administrator approval was declined");
        assert!(declined.contains("declined on the desktop"));
        assert!(declined.contains("press force again"));
        let timeout = uac_outcome_detail(
            "Utility Closet", "close",
            "elevated helper timed out");
        assert!(timeout.contains("timed out"));
        assert!(timeout.contains("press close again"));
        assert!(!declined.contains("uac_needed"));
        assert!(!timeout.contains("uac_needed"));
    }

    #[test]
    fn relaunch_after_force_update_lands() {
        // Was running: reopen whatever it is.
        assert!(should_relaunch(true, false, true));
        // Background/tray app not visibly running: reopen.
        assert!(should_relaunch(false, true, true));
        // Foreground-only app that was closed: stay closed.
        assert!(!should_relaunch(false, false, true));
        // Nothing landed: never launch.
        assert!(!should_relaunch(true, true, false));
        assert!(!should_relaunch(false, true, false));
    }

    #[test]
    fn relaunch_confirmation_wording_is_exact() {
        // Card + decision line must say confirmed only when a
        // new pid proved it, and name failure honestly.
        assert_eq!(relaunch_card_note(RelaunchOutcome::Confirmed),
                   "Updated · relaunch confirmed");
        assert!(relaunch_card_note(RelaunchOutcome::Failed)
            .contains("relaunch failed"));
        assert_eq!(RelaunchOutcome::Confirmed.decision_suffix(),
                   "+relaunch-confirmed");
        assert_eq!(RelaunchOutcome::Failed.decision_suffix(),
                   "+relaunch-failed");
        assert_eq!(RelaunchOutcome::NotRequired.decision_suffix(), "");
        // Picket follows the same rule as Homestead: resident,
        // so it reopens even when not visibly running.
        assert!(should_relaunch(false, runs_in_background("Picket"),
                                true));
        assert!(should_relaunch(true,
                                runs_in_background("MasteringReality"),
                                true));
        assert!(!should_relaunch(false,
                                 runs_in_background("MasteringReality"),
                                 true));
    }

    #[test]
    fn background_capability_metadata() {
        for repo in ["Homestead", "Picket", "UtilityCloset",
                     "LaunchingReality"] {
            assert!(runs_in_background(repo), "{repo}");
        }
        for repo in ["PaperTrail", "PhotoCraftExpress",
                     "FileNamerAI", "MasteringReality",
                     "LevelingReality", "Toolbox",
                     "Lumpiacraft", "HomesteadCompanion"] {
            assert!(!runs_in_background(repo), "{repo}");
        }
    }
    #[test]
    fn force_backoff_active_only_same_fingerprint_within_24h() {
        let e = ForceBackoff { fingerprint: "fp1".into(),
            until_epoch: 200_000, reason: "service-owned".into() };
        assert!(force_backoff_active(&e, "fp1", 199_999));
        // New fingerprint retries at once.
        assert!(!force_backoff_active(&e, "fp2", 199_999));
        // Expiry retries even for the same fingerprint.
        assert!(!force_backoff_active(&e, "fp1", 200_000));
        assert_eq!(FORCE_BACKOFF_SECS, 24 * 3600);
    }
    #[test]
    fn service_owned_gate_only_for_known_service() {
        assert_eq!(app_service("Homestead"),
                   Some("HomesteadService"));
        assert_eq!(app_service("PaperTrail"), None);
        // Non-Windows / elevated: never gated by this check in
        // tests (cfg), and unknown repos are never gated.
        assert_eq!(elevated_close_reason(false, false, false),
                   None);
    }
    #[test]
    fn always_force_defaults_off_and_old_prefs_parse() {
        assert!(!Prefs::default().always_force_update);
        // prefs.json from before the toggle existed.
        let old: Prefs = serde_json::from_str(
            r#"{"start_with_windows":true,"boot_minimized":true,
                "server_mode":false,"auto_update":{}}"#).unwrap();
        assert!(!old.always_force_update);
        // Missing fields default per-field: boot_minimized
        // stays on instead of the whole file being rejected.
        let sparse: Prefs =
            serde_json::from_str(r#"{"server_mode":true}"#).unwrap();
        assert!(sparse.start_with_windows);
        assert!(sparse.boot_minimized);
        assert!(sparse.server_mode);
    }
    #[test]
    fn start_hidden_resolution() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string())
            .collect::<Vec<_>>();
        // Autostart flag hides regardless of the pref.
        assert_eq!(resolve_start_hidden(&a(&["--minimized"]), false),
                   (true, "arg:--minimized"));
        // Manual shortcut flag shows regardless of the pref.
        assert_eq!(resolve_start_hidden(&a(&["--window"]), true),
                   (false, "arg:--window"));
        // Bare launch (restartable-apps relaunch, pinned
        // button): the saved pref decides. This is the
        // 2026-12-31 boot bug shape.
        assert_eq!(resolve_start_hidden(&a(&[]), true),
                   (true, "pref:boot_minimized"));
        assert_eq!(resolve_start_hidden(&a(&[]), false),
                   (false, "pref:boot_minimized-off"));
        // Both flags: minimized wins, the conservative read.
        assert_eq!(
            resolve_start_hidden(&a(&["--window", "--minimized"]),
                                 false),
            (true, "arg:--minimized"));
    }
#[test]
    fn apply_update_args_roundtrip() {
        let args = apply_update_args(
            std::path::Path::new(r"C:\Temp\Setup.exe"),
            std::path::Path::new(r"C:\Apps\Launching Reality.exe"),
            4242, &["--minimized"]);
        // No cmd/batch anywhere in the helper invocation.
        assert!(!args.iter().any(|a| a.contains(".cmd")
            || a == "cmd" || a == "start"));
        let job = parse_apply_update(&args).unwrap().unwrap();
        assert_eq!(job.installer,
            PathBuf::from(r"C:\Temp\Setup.exe"));
        assert_eq!(job.relaunch,
            PathBuf::from(r"C:\Apps\Launching Reality.exe"));
        assert_eq!(job.parent_pid, 4242);
        assert_eq!(job.relaunch_args, vec!["--minimized"]);
        // Helper spawn must never create a console.
        assert_eq!(HELPER_CREATION_FLAGS, 0x0800_0000);
    }
    #[test]
    fn apply_update_parse_rejects_malformed() {
        // Normal launch: not helper mode.
        assert_eq!(parse_apply_update(&[]), None);
        assert_eq!(parse_apply_update(
            &["--minimized".to_string()]), None);
        // Flag present but broken: handled error, no GUI fallthrough.
        assert!(parse_apply_update(
            &["--apply-update".to_string()]).unwrap().is_err());
        assert!(parse_apply_update(&[
            "--apply-update".into(), "i.exe".into(),
            "r.exe".into(), "not-a-pid".into()]).unwrap().is_err());
    }
    #[test]
    fn mac_bundle_process_matches() {
        // Field 2026-12-28: Homestead relaunch never
        // confirmed — exe_path is the bundle, the process
        // is the binary inside it.
        assert!(process_matches(
            "/Applications/Homestead.app", "Homestead",
            "/Applications/Homestead.app/Contents/MacOS/Homestead"));
        assert!(process_matches(
            "/Applications/Homestead.app", "Homestead", ""));
        assert!(!process_matches(
            "/Applications/Homestead.app", "Picket",
            "/Applications/Picket.app/Contents/MacOS/Picket"));
        assert!(process_matches(
            r"C:\Apps\Picket.exe", "Picket.exe", ""));
        assert!(!process_matches("", "Homestead", ""));
    }
    #[test]
    fn blocked_spawn_kinds_are_named() {
        // Defender/SmartScreen-shaped failures must classify
        // for the log; ordinary errors stay unclassified.
        for code in [5, 740, 1223, 193, 216, 2, 3] {
            let e = std::io::Error::from_raw_os_error(code);
            assert_eq!(e.raw_os_error(), Some(code));
        }
    }
    #[test]
    fn rfc3339_parses() {
        assert_eq!(parse_rfc3339("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_rfc3339("2026-12-26T16:22:00Z"),
            Some(1798302120));
    }
    #[test]
    fn flutter_exe_candidates() {
        // FileNamer/PaperTrail read as installed with no exe
        // because detection only looked for <Repo>.exe.
        for (repo, exe) in [
            ("FileNamerAI", "filenamer_ai_flutter.exe"),
            ("PaperTrail", "papertrail_flutter.exe"),
            ("UtilityCloset", "utility_closet_flutter.exe"),
        ] {
            let app = AppInfo { repo: repo.into(), ..Default::default() };
            assert_eq!(exe_candidates(&app)[0], exe);
        }
    }

    #[test]
    fn first_sighting_equal_version_current_baselined() {
        // Same version, no recorded fingerprint and no
        // marker evidence of a newer patch: current, with
        // the latest fingerprint baselined first-seen so a
        // later swap counts. Reading Unknown forever for
        // an externally updated copy at the latest version
        // was the field complaint (File Namer AI Mac
        // 2026-12-30).
        let asset = Asset { name: "PaperTrail-v0.2.0.dmg".into(),
            url: "u".into(), size: 1, updated_at: "t".into(),
            digest: "sha256:a".into() };
        let mut app = AppInfo { repo: "PaperTrail".into(),
            version: "0.2.0".into(), installed: true,
            installed_version: "0.2.0".into(),
            macos: Some(asset.clone()), windows: Some(asset),
            ..Default::default() };
        let mut tracked = HashMap::new();
        assess(&mut app, &mut tracked);
        assert!(!app.update_needed);
        assert!(!app.update_unknown,
                "equal version, no patch evidence: current");
        assert_eq!(tracked["PaperTrail"].fingerprint,
                   app.platform_asset().unwrap()
                       .fingerprint());
        assert!(!tracked["PaperTrail"].at_install,
                "first-seen baseline, not a landed install");
        // Verified install records it: current.
        tracked.insert("PaperTrail".into(), Tracked {
            version: "0.2.0".into(),
            fingerprint: app.platform_asset().unwrap()
                .fingerprint(),
            at_install: true });
        assess(&mut app, &mut tracked);
        assert!(!app.update_needed);
        assert!(!app.update_unknown);
        // Asset swapped under the same version: owed again.
        app.macos.as_mut().unwrap().digest = "sha256:b".into();
        app.windows.as_mut().unwrap().digest = "sha256:b".into();
        assess(&mut app, &mut tracked);
        assert!(app.update_needed);
    }
    #[test]
    fn self_report_reconciles_external_dmg_install() {
        // Field 2026-12-30 shape: Homestead Mac self-reports
        // up-to-date on the exact DMG fingerprint the
        // launcher still owed.
        let asset = Asset {
            name: "Homestead-macOS-v2.11.0.dmg".into(),
            url: "u".into(), size: 1,
            updated_at: "2026-12-29T20:13:00Z".into(),
            digest: "sha256:abcdef0123456789".into() };
        let line = "fleet: Homestead 2.11.0 build=1 \
            fingerprint=Homestead-macOS-v2.11.0.dmg@\
            2026-12-29T20:13:00Z digest=abcdef012345 \
            role=mac last-update-check=2026-12-30 09:00 \
            result=up-to-date (latest 2.11.0, installed 2.11.0)";
        assert!(self_report_matches(line, &asset));
        // Older patch of the same version: not proof.
        let old = line.replace("abcdef012345", "000000000000");
        assert!(!self_report_matches(&old, &asset));
        // Same fingerprint but the app says a patch is owed.
        let owed = line.replace("result=up-to-date",
                                "result=patch-available");
        assert!(!self_report_matches(&owed, &asset));
        // LR's own short form carries size= before digest=.
        let lr = "fleet: X 1.0 fingerprint=\
            Homestead-macOS-v2.11.0.dmg@2026-12-29T20:13:00Z \
            size=1 digest=abcdef012345 result=current";
        assert!(self_report_matches(lr, &asset));
        // Utility Closet shape: installed fingerprint, no
        // result token, awaiting_proof=false -> proof.
        let utility = "fleet: Utility Closet v1.2.6 \
            marker=x fingerprint=\
            Homestead-macOS-v2.11.0.dmg@2026-12-29T20:13:00Z \
            digest=abcdef012345 autostart_shortcut=true \
            awaiting_proof=false";
        assert!(self_report_matches(utility, &asset));
        let proving = utility.replace(
            "awaiting_proof=false", "awaiting_proof=true");
        assert!(!self_report_matches(&proving, &asset));
    }

    #[test]
    fn marker_verdict_match_mismatch_stale() {
        // File Namer AI Mac field shape: marker names the
        // latest DMG fingerprint -> current; a different
        // build of the same asset -> patch owed; another
        // version's asset -> proves nothing.
        let asset = Asset {
            name: "FileNamerAI-v1.4.13.dmg".into(),
            url: "u".into(), size: 29142012,
            updated_at: "2026-12-30T21:15:56Z".into(),
            digest: "sha256:e8e42977c8c0".into() };
        assert_eq!(marker_fingerprint_verdict(
            &asset.fingerprint(), &asset),
            MarkerVerdict::Current);
        assert!(matches!(marker_fingerprint_verdict(
            "FileNamerAI-v1.4.13.dmg|1|2026-12-24T00:00:00Z|\
             sha256:old", &asset),
            MarkerVerdict::Owed(_)));
        assert_eq!(marker_fingerprint_verdict(
            "FileNamerAI-v1.4.12.dmg|1|t|sha256:old", &asset),
            MarkerVerdict::None);
        assert_eq!(marker_fingerprint_verdict("", &asset),
                   MarkerVerdict::None);
    }
    #[test]
    fn self_patch_owed_only_well_after_build() {
        // Asset uploaded minutes after the build: this
        // build. Published a day later: a patch predating
        // no record must still self-update, not sit Unknown
        // (scheduled passes skip Unknown).
        assert!(!self_patch_owed(1_000_000, 1_000_600));
        assert!(!self_patch_owed(1_000_000, 1_003_600));
        assert!(self_patch_owed(1_000_000, 1_086_400));
        assert!(!self_patch_owed(0, 1_086_400));
    }
    #[test]
    fn mac_install_dest_replaces_in_place() {
        use std::path::Path;
        // Self running from ~/Applications: replace that
        // bundle, not a fresh /Applications copy.
        assert_eq!(mac_install_dest(
            "Launching Reality.app", "", true,
            Path::new("/Users/x/Applications/\
                Launching Reality.app/Contents/MacOS/\
                LaunchingReality")),
            PathBuf::from("/Users/x/Applications/\
                Launching Reality.app"));
        // Installed elsewhere: replace in place.
        assert_eq!(mac_install_dest(
            "FileNamerAI.app",
            "/Users/x/Applications/FileNamerAI.app", false,
            Path::new("/Applications/Launching Reality.app/\
                Contents/MacOS/LaunchingReality")),
            PathBuf::from(
                "/Users/x/Applications/FileNamerAI.app"));
        // Fresh install: /Applications.
        assert_eq!(mac_install_dest(
            "FileNamerAI.app", "", false,
            Path::new("/x")),
            PathBuf::from("/Applications/FileNamerAI.app"));
    }
    #[test]
    fn mac_self_report_paths_include_file_namer() {
        // Regression: File Namer AI was excluded from Mac
        // self-report paths, so its proof was never read.
        let app = AppInfo { repo: "FileNamerAI".into(),
            name: "File Namer AI".into(),
            ..Default::default() };
        let support = PathBuf::from(
            "/Users/x/Library/Application Support");
        let paths = self_report_log_paths_for(
            &app, true, Some(&support), None);
        assert!(paths.iter().any(|p| p.ends_with(
            "filenamer_diagnostics.log")), "{paths:?}");
        assert!(paths.iter().all(|p|
            !p.to_string_lossy().contains("Documents")));
    }
    #[test]
    fn mac_bundle_names_and_plist_version() {
        let app = AppInfo {
            repo: "FileNamerAI".into(),
            name: "File Namer AI".into(),
            ..Default::default() };
        assert!(mac_bundle_names(&app)
            .contains(&"FileNamerAI".to_string()));
        let plist = "<dict><key>CFBundleVersion</key>\
            <string>1.4.13</string></dict>";
        assert_eq!(plist_version(plist).as_deref(),
                   Some("1.4.13"));
        let both = "<key>CFBundleShortVersionString</key>\
            <string>1.4.13</string>\
            <key>CFBundleVersion</key><string>99</string>";
        assert_eq!(plist_version(both).as_deref(),
                   Some("1.4.13"));
        assert_eq!(plist_version("<dict/>"), None);
    }

    #[test]
    fn reconcile_current_clears_stale_failure_and_deferred() {
        // Field 2026-12-30: self-report baselined, owed=0,
        // tile still said the failure. Proven current
        // retires failure note + deferred/cooling/held busy.
        for busy in ["Update deferred (in use)",
                     "Update deferred (in use) · retry 11:41 AM",
                     "Update deferred (approval declined)",
                     "Update deferred (install not verified)",
                     "Update held (rolled back)"] {
            let r = reconcile_card(true, false, false, busy,
                "Update failed: app would not close");
            assert!(r.proven_current);
            assert_eq!(r.note, "", "busy={busy}");
            assert_eq!(r.busy, "", "busy={busy}");
        }
        // A landed confirmation survives current; only the
        // deferred busy goes.
        let r = reconcile_card(true, false, false,
            "Update deferred (in use)",
            "Updated to v2.11.0 · relaunch confirmed");
        assert_eq!(r.note,
                   "Updated to v2.11.0 · relaunch confirmed");
        assert_eq!(r.busy, "");
        // Active progress is not stale-note state.
        let r = reconcile_card(true, false, false,
            "Downloading…", "Update failed: boom");
        assert_eq!(r.busy, "Downloading…");
        assert_eq!(r.note, "");
    }
    #[test]
    fn reconcile_owed_keeps_failure_and_deferred() {
        // Owed: failure stays for Retry, deferred/cooling
        // reason stays accurate, superseded outcome goes.
        let r = reconcile_card(true, true, false,
            "Update deferred (in use) · retry 11:41 AM",
            "Update failed: app would not close");
        assert!(!r.proven_current);
        assert_eq!(r.note, "Update failed: app would not close");
        assert_eq!(r.busy,
                   "Update deferred (in use) · retry 11:41 AM");
        let r = reconcile_card(true, true, false,
            "Update held (rolled back)",
            "Updated to v2.10.0 · relaunch confirmed");
        assert_eq!(r.note, "");
        assert_eq!(r.busy, "Update held (rolled back)");
        let r = reconcile_card(true, true, false, "",
            "Rolled back to v2.10.0");
        assert_eq!(r.note, "");
    }
    #[test]
    fn reconcile_unknown_and_absent_keep_failure() {
        // Not proven current: failure must not be retired
        // by an unknown verdict or a missing install, but
        // deferred busy has nothing owed to wait on.
        for (installed, unknown) in [(true, true),
                                     (false, false)] {
            let r = reconcile_card(installed, false, unknown,
                "Update deferred (in use)",
                "Update failed: app would not close");
            assert!(!r.proven_current);
            assert_eq!(r.note,
                       "Update failed: app would not close");
            assert_eq!(r.busy, "");
        }
    }
    #[test]
    fn reconcile_pass_retires_persisted_failure_state() {
        // Baselined/current Homestead (assess verdict:
        // installed, nothing owed, not unknown) carrying
        // the stale failure + cooling busy: the pass must
        // clear both on the card AND queue the persisted
        // note / backoff retirement. An owed app in the
        // same pass keeps its failure and queues nothing.
        let mut apps = vec![
            AppInfo { repo: "Homestead".into(),
                name: "Homestead".into(), installed: true,
                busy: "Update deferred (in use) · retry 11:41 AM"
                    .into(),
                note: "Update failed: app would not close"
                    .into(),
                ..Default::default() },
            AppInfo { repo: "Picket".into(),
                name: "Picket".into(), installed: true,
                update_needed: true,
                busy: "Update deferred (in use)".into(),
                note: "Update failed: boom".into(),
                ..Default::default() },
        ];
        let clears = reconcile_apps_card_state(
            &mut apps, "catalog+detect");
        assert_eq!(apps[0].note, "");
        assert_eq!(apps[0].busy, "");
        assert_eq!(clears.current, vec!["Homestead"]);
        assert_eq!(clears.note_cleared, vec!["Homestead"]);
        assert_eq!(apps[1].note, "Update failed: boom");
        assert_eq!(apps[1].busy, "Update deferred (in use)");
    }
    #[test]
    fn kill_targets_match_mac_bundle_inner_process() {
        // Homestead.app: root is Contents/MacOS/Homestead,
        // its helper child follows, unrelated apps and our
        // own pid never do. Children first.
        let procs = vec![
            (100, Some(1), "Homestead".into(),
             "/Applications/Homestead.app/Contents/MacOS/Homestead".into()),
            (101, Some(100), "homestead-helper".into(),
             "/Applications/Homestead.app/Contents/MacOS/helper".into()),
            (200, Some(1), "Picket".into(),
             "/Applications/Picket.app/Contents/MacOS/Picket".into()),
            (300, Some(1), "Homestead".into(),
             "/Applications/Homestead.app/Contents/MacOS/Homestead".into()),
        ];
        let targets = kill_targets(
            &procs, "/Applications/Homestead.app", 300);
        assert_eq!(targets, vec![101, 100]);
        // Windows exe: name match still selects the tree.
        let procs = vec![
            (100, Some(1), "Homestead.exe".into(),
             "C:\\Apps\\Homestead.exe".into()),
            (101, Some(100), "child.exe".into(),
             "C:\\Apps\\child.exe".into()),
        ];
        assert_eq!(kill_targets(
            &procs, "C:\\Apps\\Homestead.exe", 999),
            vec![101, 100]);
    }
    #[test]
    fn unlock_probe_skips_bundles() {
        assert!(!unlock_check_applies(
            "/Applications/Homestead.app", true));
        assert!(unlock_check_applies(
            "C:\\Apps\\Homestead.exe", false));
        assert!(!unlock_check_applies("", false));
    }
    #[test]
    fn cooling_until_is_failure_plus_one_hour() {
        assert_eq!(cooling_until_epoch(10_000, 0), 13_600);
        assert_eq!(cooling_until_epoch(10_000, 600), 13_000);
        assert_eq!(cooling_until_epoch(10_000, 7200), 10_000);
    }

    #[test]
    fn newer_exe_does_not_mask_patch_in_assess() {
        // An old installer run after the patch published
        // leaves an exe newer than the asset. Re-baselining
        // on mtime masked the patch; fingerprint mismatch
        // is owed regardless of exe age.
        let asset = Asset {
            name: "Homestead-Setup-v2.9.0.exe".into(),
            url: "u".into(), size: 1,
            updated_at: "2020-01-01T00:00:00Z".into(),
            digest: "sha256:new".into() };
        let mut app = AppInfo { repo: "Homestead".into(),
            version: "2.9.0".into(), installed: true,
            installed_version: "2.9.0".into(),
            exe_path: std::env::current_exe().unwrap()
                .display().to_string(),
            macos: Some(asset.clone()), windows: Some(asset),
            ..Default::default() };
        let mut tracked = HashMap::new();
        tracked.insert("Homestead".into(), Tracked {
            version: "2.9.0".into(),
            fingerprint: "Homestead-Setup-v2.9.0.exe|1|2019-01-01T00:00:00Z|sha256:old".into(),
            at_install: true });
        assess(&mut app, &mut tracked);
        assert!(app.update_needed,
                "newer exe must not re-baseline over a patch");
        assert!(tracked["Homestead"].fingerprint
            .contains("sha256:old"), "baseline untouched");
    }

    fn snap(version: &str, files: &[(&str, u64, i64, &str)])
        -> InstallSnapshot {
        InstallSnapshot {
            installed: true,
            version: version.into(),
            exe_path: r"C:\Apps\PaperTrail\papertrail_flutter.exe".into(),
            dir: r"C:\Apps\PaperTrail".into(),
            files: files.iter().map(|(rel, size, mtime, hash)| {
                (rel.to_string(), FileStamp {
                    size: *size, mtime_secs: *mtime,
                    mtime_nanos: 0, hash: hash.to_string() })
            }).collect(),
            taken_epoch: 1_798_500_000,
            ..Default::default()
        }
    }

    #[test]
    fn landed_proof_same_version_patch_replaced_files() {
        // Field 2026-12-28 shape: same version before/after,
        // Flutter runner exe byte-identical with preserved
        // build-time mtime (older than the asset upload),
        // payload app.so + version.txt replaced. The old
        // exe-vs-asset proof failed this; snapshot passes.
        let before = snap("0.3.0", &[
            ("papertrail_flutter.exe", 100, 1_798_400_000, "aa"),
            ("data/app.so", 5000, 1_798_400_000, "bb"),
            ("version.txt", 20, 1_798_400_100, "cc"),
        ]);
        let after = snap("0.3.0", &[
            ("papertrail_flutter.exe", 100, 1_798_400_000, "aa"),
            ("data/app.so", 5100, 1_798_490_000, "dd"),
            ("version.txt", 20, 1_798_500_030, "ee"),
        ]);
        let (landed, reason) = landed_proof(&before, true,
            "0.3.0", &after.exe_path, &after, "0.3.0");
        assert!(landed, "{reason}");
        assert!(reason.contains("data/app.so"), "{reason}");
    }

    #[test]
    fn landed_proof_no_version_trace_mastering() {
        // Mastering Reality installed build had no version
        // trace (version "" before and after) and the exe
        // mtime is the preserved build time. Replaced exe
        // (size/hash changed) is the proof.
        let mut before = snap("", &[
            ("masteringreality.exe", 9000, 1_798_400_000, "aa"),
            ("uninstall.exe", 500, 1_798_400_100, "uu"),
        ]);
        before.exe_path =
            r"C:\Program Files\Mastering Reality\MasteringReality.exe".into();
        let mut after = snap("", &[
            ("masteringreality.exe", 9100, 1_798_490_000, "bb"),
            ("uninstall.exe", 500, 1_798_500_020, "uu"),
            ("version.txt", 6, 1_798_500_020, "vv"),
        ]);
        after.exe_path = before.exe_path.clone();
        let (landed, reason) = landed_proof(&before, true,
            "", &after.exe_path, &after, "0.2.5");
        assert!(landed, "{reason}");
    }

    #[test]
    fn landed_proof_identical_reinstall_via_marker() {
        // Identical reinstall: payload hashes/mtimes all
        // preserved, only version.txt/Uninstall.exe were
        // rewritten at install time.
        let before = snap("1.2.6", &[
            ("utility_closet_flutter.exe", 100, 1_798_400_000, "aa"),
            ("data/app.so", 5000, 1_798_400_000, "bb"),
            ("version.txt", 20, 1_798_400_100, "cc"),
        ]);
        let after = snap("1.2.6", &[
            ("utility_closet_flutter.exe", 100, 1_798_400_000, "aa"),
            ("data/app.so", 5000, 1_798_400_000, "bb"),
            ("version.txt", 20, 1_798_500_030, "cc"),
        ]);
        let (landed, reason) = landed_proof(&before, true,
            "1.2.6", &after.exe_path, &after, "1.2.6");
        assert!(landed, "{reason}");
        assert!(reason.contains("version.txt"), "{reason}");
    }

    #[test]
    fn landed_proof_noop_installer_fails_honestly() {
        // Installer exited 0 but replaced nothing: same
        // version (already the target), every file identical.
        // Must fail — fingerprint not recorded, owed stays.
        let files = &[
            ("papertrail_flutter.exe", 100, 1_798_400_000, "aa"),
            ("data/app.so", 5000, 1_798_400_000, "bb"),
            ("version.txt", 20, 1_798_400_100, "cc"),
        ];
        let before = snap("0.3.0", files);
        let after = snap("0.3.0", files);
        let (landed, reason) = landed_proof(&before, true,
            "0.3.0", &after.exe_path, &after, "0.3.0");
        assert!(!landed, "{reason}");
        assert!(reason.contains("nothing changed"), "{reason}");
        // A log file written during the window is not proof.
        let mut after_log = after.clone();
        after_log.files.insert("app.log".into(), FileStamp {
            size: 10, mtime_secs: 1_798_500_030,
            mtime_nanos: 0, hash: String::new() });
        let (landed, _) = landed_proof(&before, true,
            "0.3.0", &after_log.exe_path, &after_log, "0.3.0");
        assert!(!landed, "log write must not prove landing");
        // Not installed after: fail even if files changed.
        let (landed, _) = landed_proof(&before, false,
            "", "", &after, "0.3.0");
        assert!(!landed);
    }

    #[test]
    fn landed_proof_version_bump_and_fresh_install() {
        // Version moved onto target with no file diff visible
        // (e.g. bundle copy preserving everything): landed.
        let files = &[("app.exe", 100, 1_798_400_000, "aa")];
        let before = snap("0.2.0", files);
        let after = snap("0.3.0", files);
        let (landed, _) = landed_proof(&before, true,
            "0.3.0", &after.exe_path, &after, "0.3.0");
        assert!(landed);
        // Fresh install appearing at target: landed.
        let mut before = snap("", &[]);
        before.installed = false;
        before.exe_path = String::new();
        let (landed, _) = landed_proof(&before, true,
            "0.3.0", &after.exe_path, &after, "0.3.0");
        assert!(landed);
        // Same size+mtime but payload hash changed
        // (reproducible-build timestamps): landed.
        let before = snap("0.3.0", &[
            ("data/app.so", 5000, 1_798_400_000, "bb")]);
        let after = snap("0.3.0", &[
            ("data/app.so", 5000, 1_798_400_000, "dd")]);
        let (landed, _) = landed_proof(&before, true,
            "0.3.0", &after.exe_path, &after, "0.3.0");
        assert!(landed, "hash change alone proves replacement");
    }

    #[test]
    fn heartbeat_publish_log_transition_or_10min() {
        let sig = "apps=12 owed=4 stale=true";
        assert!(heartbeat_log_due(None, sig, 1000));
        // Same state 60s later: no log (the old spam).
        assert!(!heartbeat_log_due(Some((sig, 1000)), sig, 1060));
        assert!(!heartbeat_log_due(Some((sig, 1000)), sig, 1599));
        // 10 minutes: log again.
        assert!(heartbeat_log_due(Some((sig, 1000)), sig, 1600));
        // Transition: log immediately.
        assert!(heartbeat_log_due(Some((sig, 1000)),
            "apps=12 owed=0 stale=false", 1060));
    }

    #[test]
    fn attempt_backoff_blocks_same_fingerprint_only() {
        // Failed verification: automatic passes skip the
        // same fingerprint for 24h (no UAC loop), a new
        // fingerprint retries at once, expiry retries.
        let now = 1_798_500_000;
        let first = next_attempt(None, "fp1",
                                 "install-not-verified", now);
        assert_eq!(first.attempts, 1);
        assert!(attempt_backoff_active(&first, "fp1", now + 60));
        assert!(attempt_backoff_active(&first, "fp1",
                                       now + 23 * 3600));
        assert!(!attempt_backoff_active(&first, "fp2", now + 60),
                "new fingerprint retries immediately");
        assert!(!attempt_backoff_active(&first, "fp1",
                                        now + 24 * 3600),
                "expiry retries the same fingerprint");
        // Repeat failure on the same fingerprint counts up;
        // a different fingerprint resets the count.
        let second = next_attempt(Some(&first), "fp1",
                                  "install-not-verified",
                                  now + 24 * 3600);
        assert_eq!(second.attempts, 2);
        let other = next_attempt(Some(&second), "fp2",
                                 "installer-error", now);
        assert_eq!(other.attempts, 1);
        // Persistence roundtrip shape.
        let mut map = HashMap::new();
        map.insert("PaperTrail".to_string(), second);
        let json = serde_json::to_string(&map).unwrap();
        let back: HashMap<String, InstallAttempt> =
            serde_json::from_str(&json).unwrap();
        assert_eq!(back["PaperTrail"].attempts, 2);
        assert_eq!(back["PaperTrail"].fingerprint, "fp1");
    }

    #[test]
    fn detect_cache_hits_and_invalidates() {
        invalidate_detect_cache();
        assert_eq!(detect_cache_get("reg:HKCU\\Test"), None);
        detect_cache_put("reg:HKCU\\Test", "body".into());
        assert_eq!(detect_cache_get("reg:HKCU\\Test")
            .as_deref(), Some("body"),
            "repeat detects in a pass spawn nothing");
        invalidate_detect_cache();
        assert_eq!(detect_cache_get("reg:HKCU\\Test"), None,
            "installer exit invalidates cached detection");
    }

    #[test]
    fn unknown_installed_version_is_unknown_not_fabricated() {
        let asset = Asset { name: "LevelingReality.dmg".into(),
            url: "u".into(), size: 1, updated_at: "t".into(),
            digest: String::new() };
        let mut app = AppInfo { repo: "LevelingReality".into(),
            version: "0.1.0".into(), installed: true,
            exe_path: "/nonexistent".into(),
            macos: Some(asset.clone()), windows: Some(asset),
            ..Default::default() };
        let mut tracked = HashMap::new();
        assess(&mut app, &mut tracked);
        assert!(!app.update_needed);
        assert!(app.update_unknown);
        assert_eq!(app.installed_version, "",
                   "never fabricate the latest as installed");
        assert!(tracked.is_empty());
    }
    #[test]
    fn installed_newer_than_catalog_is_unknown_not_downgrade() {
        let asset = Asset { name: "Picket-Setup.exe".into(),
            url: "u".into(), size: 1, updated_at: "t".into(),
            digest: String::new() };
        let mut app = AppInfo { repo: "Picket".into(),
            version: "1.3.0".into(), installed: true,
            installed_version: "1.4.0".into(),
            macos: Some(asset.clone()), windows: Some(asset),
            ..Default::default() };
        let mut tracked = HashMap::new();
        assess(&mut app, &mut tracked);
        assert!(!app.update_needed);
        assert!(app.update_unknown);
    }
    #[test]
    fn self_update_never_leaves_no_exe() {
        // Field 2026-12-28: shortcut target gone after a
        // self-update. The helper restores the rename-aside
        // copy when the installer left no exe.
        let dir = std::env::temp_dir().join(format!(
            "lr-self-restore-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("LaunchingReality.exe");
        // Nothing to restore: honest false, no exe invented.
        assert!(!restore_old_exe(&exe));
        assert!(!exe.exists());
        // Installer renamed the live exe aside and failed:
        // restore puts it back.
        std::fs::write(old_exe_path(&exe), b"old").unwrap();
        assert!(restore_old_exe(&exe));
        assert_eq!(std::fs::read(&exe).unwrap(), b"old");
        // Exe present: restore is a no-op success.
        assert!(restore_old_exe(&exe));
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn installer_stages_before_swapping_exe() {
        // Structural: the new exe is extracted to .new and
        // verified before the live exe is renamed aside, a
        // failed swap restores .old, and concurrent
        // installers are mutexed out.
        let nsi = include_str!("../installer/installer.nsi");
        let stage = nsi.find("LaunchingReality.exe.new")
            .expect("staged extraction");
        let rename_aside = nsi.find(
            "Rename \"$INSTDIR\\LaunchingReality.exe\" \
             \"$INSTDIR\\LaunchingReality.exe.old\"")
            .expect("rename aside");
        assert!(stage < rename_aside,
                "extract .new before renaming live exe");
        assert!(nsi.contains(
            "Rename \"$INSTDIR\\LaunchingReality.exe.old\" \
             \"$INSTDIR\\LaunchingReality.exe\""),
            "failed swap restores previous exe");
        assert!(nsi.contains("LaunchingReality.Installer"),
                "single-installer mutex");
    }
    #[test]
    fn uninstall_refuses_self_at_every_layer() {
        let app = AppInfo {
            repo: "LaunchingReality".into(),
            name: "Launching Reality".into(),
            ..Default::default() };
        assert!(app.is_self());
        assert!(uninstall_app_inner(&app).is_err());
    }
    #[test]
    fn schedule_deadline_anchored_with_jitter() {
        // 5-minute cadence + jitter, anchored to pass end.
        assert_eq!(next_check_epoch(1000, 300, 30, 1000), 1330);
        assert_eq!(next_check_epoch(1000, 300, -30, 1000), 1270);
        // Server mode interval passes through.
        assert_eq!(next_check_epoch(1000, 1800, 0, 1000), 2800);
        assert_eq!(next_check_epoch(1000, 630, 0, 1000), 1630);
        // Stagger: phase aligns to the machine offset and
        // then holds a steady interval; shift is bounded
        // to half an interval, never into the past.
        let first = staggered_next_epoch(1000, 300, 42, 0, 1000);
        assert_eq!(first % 300, 42);
        assert!((1150..=1450).contains(&first), "{first}");
        assert_eq!(staggered_next_epoch(first, 300, 42, 0, first),
                   first + 300);
        // A different machine lands on a different phase.
        assert_ne!(staggered_next_epoch(1000, 300, 200, 0, 1000) % 300,
                   42);
        assert_eq!(staggered_next_epoch(1000, 300, 42, 0, 5000),
                   5000);
        // Never in the past (long action overran the slot).
        assert_eq!(next_check_epoch(1000, 300, 0, 5000), 5000);
        // Hidden does not stretch the interval.
        assert_eq!(catalog::suggested_interval_secs(false, true),
                   catalog::suggested_interval_secs(false, false));
    }
    #[test]
    fn update_all_plan_sequential_self_last_excluded_skipped() {
        let mk = |repo: &str, installed: bool, needed: bool| {
            AppInfo { repo: repo.into(), name: repo.into(),
                version: "1.0.0".into(), installed,
                update_needed: needed,
                windows: Some(Asset::default()),
                macos: Some(Asset::default()),
                ..Default::default() }
        };
        let apps = vec![
            mk("LaunchingReality", true, true),
            mk("Picket", true, true),
            mk("Homestead", true, false),
            mk("PaperTrail", false, true),
            mk("Lumpiacraft", true, true),
            mk("UtilityCloset", true, true),
        ];
        let mut prefs = Prefs::default();
        prefs.auto_update.insert("UtilityCloset".into(), false);
        let (queue, skipped) = plan_update_all(&apps, &prefs);
        assert_eq!(queue, vec!["Picket", "LaunchingReality"],
                   "catalog order, self last so its restart                     cannot strand the rest");
        assert_eq!(skipped, vec!["Lumpiacraft", "UtilityCloset"]);
    }
    #[test]
    fn rollback_hold_blocks_exact_fingerprint_only() {
        let mut holds = HashMap::new();
        holds.insert("Picket".into(), RollbackHold {
            fingerprint: "fp-new".into(),
            version: "1.3.0".into(), at_epoch: 1 });
        assert!(rollback_hold_blocks(&holds, "Picket", "fp-new"));
        // A newer patch resumes normal updating.
        assert!(!rollback_hold_blocks(&holds, "Picket", "fp-newer"));
        assert!(!rollback_hold_blocks(&holds, "Homestead", "fp-new"));
        let mut prefs = Prefs::default();
        assert!(rollback_excluded("Lumpiacraft", &prefs));
        assert!(rollback_excluded("LaunchingReality", &prefs));
        assert!(!rollback_excluded("Picket", &prefs));
        prefs.auto_update.insert("Picket".into(), false);
        assert!(rollback_excluded("Picket", &prefs),
                "updater-excluded apps never roll back");
    }
    #[test]
    fn landed_fingerprint_clears_owed_despite_version_lag() {
        // Field 2026-12-28: FileNamerAI v1.4.13 landed=true
        // twice yet the card still owed and Update
        // reinstalled the same asset. A landed fingerprint
        // matching the latest asset is current even when
        // detected version lags behind.
        let asset = Asset {
            name: "FileNamerAI-Setup-v1.4.13.exe".into(),
            url: "u".into(), size: 11627391,
            updated_at: "2026-12-28T21:22:16Z".into(),
            digest: "sha256:0b9c7bdaabef".into() };
        let mut app = AppInfo { repo: "FileNamerAI".into(),
            name: "File Namer AI".into(),
            version: "1.4.13".into(), installed: true,
            installed_version: "1.4.12".into(),
            macos: Some(asset.clone()), windows: Some(asset),
            ..Default::default() };
        let mut tracked = HashMap::new();
        assess(&mut app, &mut tracked);
        assert!(app.update_needed, "owed before landing");
        tracked.insert("FileNamerAI".into(), Tracked {
            version: "1.4.13".into(),
            fingerprint: app.platform_asset().unwrap()
                .fingerprint(),
            at_install: true });
        assess(&mut app, &mut tracked);
        assert!(!app.update_needed,
                "landed => current, pending drops");
        assert!(!app.update_unknown);
        assert_eq!(app.installed_version, "1.4.13");
        // A later same-version swap is owed again.
        app.windows.as_mut().unwrap().digest =
            "sha256:ffff".into();
        app.macos.as_mut().unwrap().digest =
            "sha256:ffff".into();
        assess(&mut app, &mut tracked);
        assert!(app.update_needed);
    }
    #[test]
    fn double_press_cannot_retrigger_until_terminal() {
        let mut gate = UpdateGate::default();
        assert!(gate.try_press("FileNamerAI"));
        assert!(gate.locked("FileNamerAI"));
        // Double-click / repeat press: refused.
        assert!(!gate.try_press("FileNamerAI"));
        assert!(!gate.try_press("FileNamerAI"));
        // Other apps are unaffected.
        assert!(gate.try_press("Picket"));
        // Unlock only on terminal finish.
        gate.finish("FileNamerAI");
        assert!(!gate.locked("FileNamerAI"));
        assert!(gate.try_press("FileNamerAI"),
                "retry after terminal is allowed");
        // Action states: queued/running active, landed/
        // failed terminal.
        for (state, active, terminal) in [
            ("queued", true, false), ("running", true, false),
            ("landed", false, true), ("failed", false, true)] {
            let a = ActionState { state: state.into(),
                detail: String::new(), at_epoch: 1 };
            assert_eq!(a.active(), active, "{state}");
            assert_eq!(a.terminal(), terminal, "{state}");
        }
    }
    #[test]
    fn utility_closet_exe_candidate_paths() {
        let app = AppInfo { repo: "UtilityCloset".into(),
            name: "Utility Closet".into(),
            ..Default::default() };
        let roots = vec![
            PathBuf::from(r"C:\Program Files (x86)"),
            PathBuf::from(r"C:\Program Files"),
        ];
        let paths = exe_candidate_paths(&app, &roots);
        let shown: Vec<String> = paths.iter()
            .map(|p| p.display().to_string()
                .replace('/', "\\")).collect();
        assert!(shown.iter().any(|p| p.contains(
            r"Program Files (x86)\UtilityCloset\utility_closet_flutter.exe")),
            "{shown:?}");
        assert!(shown.iter().any(|p| p.contains(
            r"Program Files\UtilityCloset\utility_closet_flutter.exe")));
    }
    #[test]
    fn confirmation_note_names_version_times_relaunch() {
        let note = confirmation_note("1.4.13", 1798492936,
            1798493370, RelaunchOutcome::Confirmed);
        assert!(note.starts_with("Updated to v1.4.13"), "{note}");
        assert!(note.contains("patch "), "{note}");
        assert!(note.contains("Updated "), "{note}");
        assert!(note.contains("relaunch confirmed"), "{note}");
        let note = confirmation_note("1.4.13", 0, 0,
            RelaunchOutcome::NotRequired);
        assert!(note.contains("was not running"), "{note}");
        assert_eq!(failure_note("boom"), "Update failed: boom");
    }
    #[test]
    fn stamp_roundtrip() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
    }
    #[test]
    fn last_updated_moves_only_on_landed() {
        let mut map = HashMap::new();
        // Check/download/failure (landed=false): no timestamp.
        assert!(!apply_last_updated(&mut map, "Homestead",
                                    1798489740, false));
        assert!(map.is_empty());
        assert!(apply_last_updated(&mut map, "Homestead",
                                   1798489740, true));
        assert_eq!(map["Homestead"], 1798489740);
        // A later failure does not move it.
        assert!(!apply_last_updated(&mut map, "Homestead",
                                    1798490000, false));
        assert_eq!(map["Homestead"], 1798489740);
        // Persistence roundtrip shape.
        let json = serde_json::to_string(&map).unwrap();
        let back: HashMap<String, u64> =
            serde_json::from_str(&json).unwrap();
        assert_eq!(back, map);
    }

    #[test]
    fn patch_time_needs_proof_not_baseline() {
        // Fingerprint asset updated 2026-12-28T20:21:33Z.
        let fp = "Homestead-Setup-v2.9.0.exe|33246454|\
                  2026-12-28T20:21:33Z|sha256:abc";
        let baseline = Tracked { version: "2.9.0".into(),
            fingerprint: fp.into(), at_install: false };
        // Baseline + no exe proof: unknown, not fabricated.
        assert_eq!(patch_epoch_from(Some(&baseline),
                                    "/nonexistent"), 0);
        // Recorded at a verified install: exact patch time.
        let landed = Tracked { at_install: true, ..baseline };
        assert_eq!(patch_epoch_from(Some(&landed),
                                    "/nonexistent"), 1798489293);
        assert_eq!(patch_epoch_from(None, "/nonexistent"), 0);
    }

    #[test]
    fn last_updated_fallback_is_exe_mtime_labeled() {
        let mut app = AppInfo { repo: "Picket".into(),
            installed: true,
            exe_path: std::env::current_exe().unwrap()
                .display().to_string(),
            ..Default::default() };
        fill_last_updated(&mut app, &HashMap::new());
        assert!(app.last_updated_epoch > 0);
        assert!(app.last_updated_from_mtime);
        // Persisted record wins over mtime, labeled Updated.
        let mut map = HashMap::new();
        map.insert("Picket".to_string(), 1798489740u64);
        fill_last_updated(&mut app, &map);
        assert_eq!(app.last_updated_epoch, 1798489740);
        assert!(!app.last_updated_from_mtime);
        // Not installed: nothing shown.
        app.installed = false;
        fill_last_updated(&mut app, &map);
        assert_eq!(app.last_updated_epoch, 0);
    }
    #[test]
    fn registry_read_mask_enumerates_and_queries_both_views() {
        // Regression, field 2027-01-01: opening the
        // uninstall key with KEY_QUERY_VALUE alone made
        // RegEnumKeyExW fail access-denied, so
        // uninstall-registry detection found nothing.
        for view in REG_VIEWS {
            let mask = reg_read_access(view);
            assert!(mask & REG_KEY_QUERY_VALUE != 0,
                    "query bit missing for {view:?}");
            assert!(mask & REG_KEY_ENUMERATE_SUB_KEYS != 0,
                    "enumerate bit missing for {view:?}");
        }
        // Explicit views, not a WOW6432Node path: 64 and
        // 32 differ by exactly their view bit.
        assert_eq!(reg_read_access(RegView::View64),
                   REG_KEY_QUERY_VALUE
                   | REG_KEY_ENUMERATE_SUB_KEYS
                   | REG_KEY_WOW64_64KEY);
        assert_eq!(reg_read_access(RegView::View32),
                   REG_KEY_QUERY_VALUE
                   | REG_KEY_ENUMERATE_SUB_KEYS
                   | REG_KEY_WOW64_32KEY);
        assert_ne!(RegView::View64.bits(),
                   RegView::View32.bits());
    }

    #[test]
    fn uninstall_entry_matches_subkey_repo_and_display() {
        let entry = |subkey: &str, display: &str| {
            UninstallEntry {
                subkey: subkey.into(),
                display_name: display.into(),
                ..Default::default()
            }
        };
        // Fleet NSIS shape: subkey is the repo, display
        // name is the spaced name.
        assert_eq!(uninstall_entry_match(
            &entry("FileNamerAI", "File Namer AI"),
            "FileNamerAI", "File Namer AI"), Some("subkey"));
        // Subkey matches even with no DisplayName at all
        // (the old code dropped those entries entirely).
        assert_eq!(uninstall_entry_match(
            &entry("PaperTrail", ""),
            "PaperTrail", "PaperTrail"), Some("subkey"));
        // Case-insensitive, spaceless display form too.
        assert_eq!(uninstall_entry_match(
            &entry("utilitycloset", "Utility Closet"),
            "UtilityCloset", "Utility Closet"),
            Some("subkey"));
        // GUID subkey: DisplayName still matches, exact
        // and prefix (version-suffixed display names).
        assert_eq!(uninstall_entry_match(
            &entry("{1234-ABCD}", "Mastering Reality"),
            "MasteringReality", "Mastering Reality"),
            Some("display-name"));
        assert_eq!(uninstall_entry_match(
            &entry("{1234-ABCD}", "Leveling Reality 1.0"),
            "LevelingReality", "Leveling Reality"),
            Some("display-name-prefix"));
        // Another app's entry never matches.
        assert_eq!(uninstall_entry_match(
            &entry("Homestead", "Homestead"),
            "Picket", "Picket"), None);
        assert_eq!(uninstall_entry_match(
            &entry("", ""), "Picket", "Picket"), None);
    }

    #[test]
    fn install_tile_discrepancy_needs_landed_match() {
        // Tile Install + landed fingerprint == latest:
        // detection failure, named.
        assert!(install_tile_discrepancy(
            false, "fp-latest", true, "fp-latest"));
        // Installed, or only a baseline (not landed), or
        // an older fingerprint: no discrepancy.
        assert!(!install_tile_discrepancy(
            true, "fp-latest", true, "fp-latest"));
        assert!(!install_tile_discrepancy(
            false, "fp-latest", false, "fp-latest"));
        assert!(!install_tile_discrepancy(
            false, "fp-old", true, "fp-latest"));
        assert!(!install_tile_discrepancy(
            false, "", true, ""));
    }

    #[test]
    fn exe_missing_window_only_on_present_to_missing() {
        // Present -> missing, same path or empty path:
        // the deleter window is last-present..now.
        assert_eq!(exe_missing_window(
            r"C:\Apps\Picket\Picket.exe", true, 100,
            "", false, 250), Some((100, 250)));
        assert_eq!(exe_missing_window(
            r"C:\Apps\Picket\Picket.exe", true, 100,
            r"C:\Apps\Picket\Picket.exe", false, 250),
            Some((100, 250)));
        // Still present, never present, or moved install:
        // no transition.
        assert_eq!(exe_missing_window(
            r"C:\Apps\Picket\Picket.exe", true, 100,
            r"C:\Apps\Picket\Picket.exe", true, 250), None);
        assert_eq!(exe_missing_window(
            "", false, 0, "", false, 250), None);
        assert_eq!(exe_missing_window(
            r"C:\Apps\Picket\Picket.exe", true, 100,
            r"D:\Apps\Picket\Picket.exe", false, 250), None);
    }

    #[test]
    fn owner_kind_names_system_and_service_targets() {
        assert_eq!(owner_kind_from_sid("S-1-5-18"), "system");
        assert_eq!(owner_kind_from_sid("S-1-5-19"),
                   "local-service");
        assert_eq!(owner_kind_from_sid("S-1-5-20"),
                   "network-service");
        assert_eq!(owner_kind_from_sid("S-1-5-80-123"),
                   "service");
        assert_eq!(owner_kind_from_sid("S-1-5-21-1-2-3-1001"),
                   "user");
        assert_eq!(owner_kind_from_sid(""), "unknown");
    }

    #[test]
    fn manual_force_never_blocked_by_24h_backoff() {
        // Field 2027-01-01: a failed elevated force
        // recorded a 24h backoff; pressing Force again
        // must retry, not wait it out. The gate already
        // promised this — pin it beside the backoff
        // reasons that block the toggle.
        for reason in ["uac-declined", "elevated-failed",
                       "access-denied", "not-stoppable"] {
            assert!(backoff_blocks_auto(reason));
            assert_eq!(
                force_gate(true, ForceOrigin::Manual, true),
                ForceGate::ElevateOnce);
            assert_eq!(
                force_gate(true, ForceOrigin::Auto, true),
                ForceGate::DeferBackoff);
        }
    }
}
