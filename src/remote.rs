//! Shared state + file command channel for Companion /
//! Homestead. Launching Reality is the one GitHub catalog
//! poller on the machine; consumers read `state.json`
//! from its app dir — ~/Library/Application Support/
//! Launching Reality on macOS (Documents is
//! TCC-protected there), <Documents>\Launching Reality
//! on Windows — instead of calling GitHub themselves,
//! and drop command files in `commands\`.
//! Results land in `results\<id>.json`. A command id that
//! already has a result is never executed again.

use crate::catalog::AppInfo;
use crate::diag;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub fn state_path() -> PathBuf { diag::app_dir().join("state.json") }
pub fn commands_dir() -> PathBuf { diag::app_dir().join("commands") }
pub fn results_dir() -> PathBuf { diag::app_dir().join("results") }

pub fn now_epoch() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs()).unwrap_or(0)
}

/// Atomic JSON write: unique tmp beside the target, then
/// rename over it, so a reader never sees a torn file.
pub fn write_json_atomic<T: Serialize>(path: &PathBuf, value: &T)
    -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let text = serde_json::to_string_pretty(value)
        .map_err(|e| e.to_string())?;
    write_text_atomic(path, &text)
}
pub fn write_text_atomic(path: &PathBuf, text: &str)
    -> Result<(), String> {
    if std::fs::read_to_string(path)
        .map(|old| old == text).unwrap_or(false) {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    static COUNTER: std::sync::atomic::AtomicU64 =
        std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = path.with_extension(format!(
        "tmp-{}-{n}", std::process::id()));
    std::fs::write(&tmp, text).map_err(|e| e.to_string())?;
    match std::fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(e.to_string())
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CatalogState {
    pub last_success_at: Option<u64>,
    pub last_attempt_at: Option<u64>,
    pub rate_limit_until: Option<u64>,
    pub stale_reason: Option<String>,
    #[serde(default)]
    pub stale_since: Option<u64>,
    #[serde(default)]
    pub next_check_at: Option<u64>,
    #[serde(default)]
    pub repo_list_at: Option<u64>,
    /// Last GitHub API (200/304) verification; feed-only
    /// verification moves last_success_at, not this.
    #[serde(default)]
    pub api_verified_at: Option<u64>,
    /// Last seen GitHub rate-limit remaining, when known.
    #[serde(default)]
    pub rate_remaining: Option<i64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ForceBackoffState {
    pub reason: String,
    pub until: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AppState {
    pub id: String,
    pub label: String,
    pub installed: bool,
    pub installed_version: Option<String>,
    pub latest_version: Option<String>,
    /// Publish time of the latest platform asset (the patch
    /// a consumer would install), epoch secs.
    pub patch_at: Option<u64>,
    /// Publish time of the patch actually installed here,
    /// when a verified fingerprint proves it.
    #[serde(default)]
    pub installed_patch_at: Option<u64>,
    pub last_updated_at: Option<u64>,
    /// "current" | "owed" | "unknown". Unknown means the
    /// catalog is stale or the installed copy cannot be
    /// proven current — never dressed up as current.
    pub update_state: String,
    pub force_backoff: Option<ForceBackoffState>,
    #[serde(default)]
    pub rollback_available: bool,
    #[serde(default)]
    pub rollback_version: Option<String>,
    #[serde(default)]
    pub rollback_hold: bool,
    #[serde(default)]
    pub download_size: Option<u64>,
    /// Latest platform asset fingerprint
    /// (name|size|updated_at|digest): a consumer app
    /// compares its own installed fingerprint against
    /// this instead of calling GitHub itself. Only
    /// meaningful while the catalog is not stale.
    #[serde(default)]
    pub latest_fingerprint: Option<String>,
    #[serde(default)]
    pub busy: String,
    #[serde(default)]
    pub note: String,
    /// Card details for Companion parity: description,
    /// links, latest release notes (capped), and the
    /// per-app Automatic updates toggle state.
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub homepage: String,
    #[serde(default)]
    pub html_url: String,
    #[serde(default)]
    pub web_url: String,
    #[serde(default)]
    pub notes: String,
    #[serde(default = "default_true")]
    pub auto_update: bool,
    /// Android APK for Companion phone install (verified
    /// size + digest from the catalog, never guessed).
    #[serde(default)]
    pub android_url: String,
    #[serde(default)]
    pub android_size: u64,
    #[serde(default)]
    pub android_digest: String,
    /// Chosen Android asset fingerprint
    /// (name|size|updated_at|digest); null when the app
    /// has no Android asset. Companion judges the phone
    /// copy against this, not the version alone — a
    /// same-version patch swap moves only this.
    #[serde(default)]
    pub android_fingerprint: Option<String>,
    /// Publish epoch of the chosen Android asset; null
    /// when none / unparsable.
    /// Every Android variant fingerprint
    /// (name|size|updated_at|digest per .apk asset,
    /// universal + per-ABI). Companion matches the
    /// installed APK digest against any variant; the
    /// primary android_* fields stay the universal pick.
    /// Empty when no Android asset / older catalog.
    #[serde(default)]
    pub android_variants: Vec<String>,
    #[serde(default)]
    pub android_patch_at: Option<u64>,
    /// Epoch this app's repo releases were last verified
    /// against the GitHub API (200/304); null = never.
    /// Per-app trust stamp: a fresh value proves the
    /// Android fingerprint current even when the wider
    /// catalog is stale.
    #[serde(default)]
    pub catalog_verified_at: Option<u64>,
    /// Epoch this app's repo atom feed was last checked
    /// (changed or unchanged verdict); null = never.
    /// Feed-fresh is weaker than API-verified: an
    /// asset-only swap can slip past the feed.
    #[serde(default)]
    pub catalog_feed_at: Option<u64>,
    /// Platform verdict on this computer: Companion hides
    /// install actions and shows the reason when false.
    #[serde(default = "default_true")]
    pub platform_supported: bool,
    #[serde(default)]
    pub platform_reason: String,
    /// How the last installer for this app was acquired:
    /// "delta-applied …", "full …", "fallback …", or
    /// "cache …"; null when nothing was acquired this
    /// session. Companion shows delta-vs-full from this.
    #[serde(default)]
    pub download_path: Option<String>,
}

fn default_true() -> bool { true }

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StateFile {
    pub schema: u32,
    pub schema_version: u32,
    pub generated_at: u64,
    pub lr_version: String,
    pub catalog: CatalogState,
    pub updates_owed_count: usize,
    /// Settings parity for Companion: Always force update
    /// toggle state on this computer.
    #[serde(default)]
    pub always_force_update: bool,
    pub apps: Vec<AppState>,
}

/// Pure update-state decision. Owed wins (a known patch is
/// owed even from a stale catalog); otherwise anything we
/// cannot prove current is unknown, not current.
pub fn update_state(app: &AppInfo, catalog_stale: bool,
                    catalog_never_succeeded: bool) -> &'static str {
    if app.installed && app.update_needed {
        return "owed";
    }
    if catalog_stale || catalog_never_succeeded
        || app.update_unknown {
        return "unknown";
    }
    if app.platform_asset().is_some() && app.version.is_empty() {
        return "unknown";
    }
    "current"
}

pub fn write_state(state: &StateFile) -> Result<(), String> {
    write_json_atomic(&state_path(), state)
}

/// "checked 4m ago" / "last successful check 2h ago (stale:
/// rate-limit)" for tiles, footer, and log lines.
pub fn catalog_age_label(last_success_at: Option<u64>, now: u64,
                         stale_reason: Option<&str>) -> String {
    let age = match last_success_at {
        None => "never".to_string(),
        Some(t) => {
            let secs = now.saturating_sub(t);
            if secs < 90 { "just now".to_string() }
            else if secs < 3600 {
                format!("{}m ago", (secs + 30) / 60)
            } else if secs < 86400 {
                format!("{}h ago", (secs + 1800) / 3600)
            } else {
                format!("{}d ago", secs / 86400)
            }
        }
    };
    match stale_reason {
        Some(reason) if !reason.is_empty() => format!(
            "last successful catalog check {age} — stale ({reason}), update status unknown"),
        _ => format!("last successful catalog check {age}"),
    }
}

// ---- command channel ----

pub const ACTIONS: [&str; 15] = [
    "refresh", "update", "force", "install", "uninstall",
    "open", "close", "update-all", "rollback",
    // Desktop parity (Companion Apps): reinstall/patch,
    // Check for updates, per-app Automatic updates and
    // Always force update toggles.
    "reinstall", "check-updates",
    "auto-update-on", "auto-update-off",
    "always-force-on", "always-force-off",
];
/// Destructive actions need confirm=true in the command.
pub fn confirm_required(action: &str) -> bool {
    matches!(action, "uninstall" | "force" | "rollback"
             | "reinstall" | "close" | "always-force-on")
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CommandFile {
    pub id: String,
    pub action: String,
    #[serde(default)]
    pub app: Option<String>,
    #[serde(default)]
    pub requested_at: Option<serde_json::Value>,
    #[serde(default)]
    pub confirm: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PerAppResult {
    pub id: String,
    pub state: String,
    pub detail: String,
    pub relaunch: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CommandResult {
    pub id: String,
    /// queued | running | landed | failed
    /// (uac_needed is only read back from old result
    /// files; remote actions now raise UAC on the
    /// target instead of refusing)
    pub state: String,
    pub detail: String,
    pub relaunch: bool,
    pub finished_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub apps: Vec<PerAppResult>,
}

impl CommandResult {
    pub fn new(id: &str, state: &str, detail: impl Into<String>)
        -> Self {
        let finished = matches!(state,
            "landed" | "failed" | "uac_needed");
        Self {
            id: id.to_string(),
            state: state.to_string(),
            detail: detail.into(),
            relaunch: false,
            finished_at: finished.then(now_epoch),
            apps: Vec::new(),
        }
    }
}

pub fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 128
        && id.chars().all(|c| c.is_ascii_alphanumeric()
            || matches!(c, '-' | '_' | '.'))
        && !id.starts_with('.')
        && !id.contains("..")
}

pub fn canonical_action(action: &str) -> Option<&'static str> {
    match action.trim().to_ascii_lowercase().as_str() {
        "refresh" => Some("refresh"),
        "update" => Some("update"),
        "force" => Some("force"),
        "install" => Some("install"),
        "uninstall" => Some("uninstall"),
        "open" => Some("open"),
        "close" => Some("close"),
        "update-all" | "update_all" | "updateall" =>
            Some("update-all"),
        "rollback" => Some("rollback"),
        "reinstall" => Some("reinstall"),
        "check-updates" | "check_updates" | "checkupdates" =>
            Some("check-updates"),
        "auto-update-on" => Some("auto-update-on"),
        "auto-update-off" => Some("auto-update-off"),
        "always-force-on" => Some("always-force-on"),
        "always-force-off" => Some("always-force-off"),
        _ => None,
    }
}

/// Parse + validate one command file's text against its
/// filename stem. Err(detail) is written as a failed result
/// under the stem id; the command never executes.
pub fn parse_command(text: &str, stem: &str)
    -> Result<CommandFile, String> {
    if !valid_id(stem) {
        return Err("invalid command id".into());
    }
    let mut cmd: CommandFile = serde_json::from_str(text)
        .map_err(|e| format!("invalid command JSON: {e}"))?;
    if cmd.id != stem {
        return Err(format!(
            "command id {:?} does not match filename {stem:?}",
            cmd.id));
    }
    let action = canonical_action(&cmd.action)
        .ok_or_else(|| format!(
            "action {:?} is not allowlisted", cmd.action))?;
    cmd.action = action.to_string();
    if confirm_required(action) && !cmd.confirm {
        return Err("confirm-required".into());
    }
    if !matches!(action, "refresh" | "update-all"
                 | "check-updates" | "always-force-on"
                 | "always-force-off")
        && cmd.app.as_deref().map(str::trim)
            .unwrap_or("").is_empty() {
        return Err(format!("action {action} needs an app"));
    }
    Ok(cmd)
}

pub fn result_path(id: &str) -> PathBuf {
    results_dir().join(format!("{id}.json"))
}
pub fn read_result(id: &str) -> Option<CommandResult> {
    std::fs::read_to_string(result_path(id)).ok()
        .and_then(|s| serde_json::from_str(&s).ok())
}
pub fn result_exists(id: &str) -> bool {
    result_path(id).exists()
}
pub fn write_result(result: &CommandResult) -> Result<(), String> {
    write_json_atomic(&result_path(&result.id), result)
}

/// Command files waiting in commands\, oldest first by
/// filename (ids are expected to sort or carry timestamps;
/// execution order only matters within a burst).
pub fn command_files() -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(commands_dir())
        .map(|entries| entries.flatten().map(|e| e.path())
            .filter(|p| p.extension()
                .map(|e| e == "json").unwrap_or(false))
            .collect())
        .unwrap_or_default();
    files.sort();
    files
}

/// Bound the channel dirs: drop oldest command+result pairs
/// past `max_pairs`, together, so pruning can never make a
/// surviving command re-executable. Pure selection helper.
pub fn prune_candidates(mut ids_by_age: Vec<String>,
                        max_pairs: usize) -> Vec<String> {
    if ids_by_age.len() <= max_pairs {
        return Vec::new();
    }
    let drop_n = ids_by_age.len() - max_pairs;
    ids_by_age.drain(..drop_n).collect()
}

pub fn prune_channel(max_pairs: usize) {
    let mut pairs: Vec<(std::time::SystemTime, String)> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(results_dir()) {
        for e in entries.flatten() {
            let p = e.path();
            if p.extension().map(|x| x == "json").unwrap_or(false) {
                if let Some(stem) = p.file_stem()
                    .map(|s| s.to_string_lossy().into_owned()) {
                    let mtime = e.metadata()
                        .and_then(|m| m.modified())
                        .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
                    pairs.push((mtime, stem));
                }
            }
        }
    }
    pairs.sort();
    let ids: Vec<String> =
        pairs.into_iter().map(|(_, id)| id).collect();
    for id in prune_candidates(ids, max_pairs) {
        if valid_id(&id) {
            let _ = std::fs::remove_file(result_path(&id));
            let _ = std::fs::remove_file(
                commands_dir().join(format!("{id}.json")));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::Asset;

    #[test]
    fn phone_command_allowlist_and_digest() {
        let ok = PhoneCommand {
            id: "phone-1".into(), kind: "apk".into(),
            action: "install".into(),
            repo: "Toolbox".into(), name: "Toolbox".into(),
            version: "1.3.22".into(),
            url: "https://github.com/shawnrodis/Toolbox/releases/download/v1.3.22/Toolbox_v1.3.22.apk".into(),
            size: 10,
            digest: format!("sha256:{}", "a".repeat(64)),
            requested_at: 1,
        };
        assert!(valid_phone_command(&ok));
        let mut bad = ok.clone();
        bad.url = "https://example.com/x.apk".into();
        assert!(!valid_phone_command(&bad));
        bad = ok.clone(); bad.repo = "Other".into();
        assert!(!valid_phone_command(&bad));
        bad = ok.clone(); bad.digest = "sha256:short".into();
        assert!(!valid_phone_command(&bad));
        bad = ok.clone();
        bad.repo = "Lumpiacraft".into();
        assert!(!valid_phone_command(&bad));
        bad.kind = "web".into();
        bad.url = "https://shawnrodis.github.io/Lumpiacraft/".into();
        assert!(valid_phone_command(&bad));
    }

    fn app(installed: bool, needed: bool, unknown: bool)
        -> AppInfo {
        AppInfo {
            repo: "Picket".into(), name: "Picket".into(),
            version: "1.3.0".into(), installed,
            update_needed: needed, update_unknown: unknown,
            windows: Some(Asset::default()),
            macos: Some(Asset::default()),
            ..Default::default()
        }
    }

    #[test]
    fn state_unknown_never_dresses_as_current() {
        // Fresh catalog, proven current.
        assert_eq!(update_state(&app(true, false, false),
                                false, false), "current");
        // Known owed wins even when the catalog is stale.
        assert_eq!(update_state(&app(true, true, false),
                                true, false), "owed");
        // Stale catalog hiding a possible patch: unknown.
        assert_eq!(update_state(&app(true, false, false),
                                true, false), "unknown");
        // Never succeeded: unknown.
        assert_eq!(update_state(&app(true, false, false),
                                false, true), "unknown");
        // Unprovable installed copy: unknown.
        assert_eq!(update_state(&app(true, false, true),
                                false, false), "unknown");
        // Not installed, fresh catalog: nothing owed.
        assert_eq!(update_state(&app(false, false, false),
                                false, false), "current");
    }

    #[test]
    fn command_validation_allowlist_and_confirm() {
        let ok = parse_command(
            r#"{"id":"c1","action":"update","app":"Picket",
                "requested_at":1798489740,"confirm":false}"#,
            "c1").unwrap();
        assert_eq!(ok.action, "update");
        // Destructive without confirm: refused, exact detail.
        for action in ["uninstall", "force", "rollback"] {
            let text = format!(
                r#"{{"id":"c2","action":"{action}","app":"Picket"}}"#);
            assert_eq!(parse_command(&text, "c2").unwrap_err(),
                       "confirm-required", "{action}");
            let text = format!(
                r#"{{"id":"c2","action":"{action}","app":"Picket",
                    "confirm":true}}"#);
            assert!(parse_command(&text, "c2").is_ok(), "{action}");
        }
        // Not allowlisted / id mismatch / missing app / bad id.
        assert!(parse_command(
            r#"{"id":"c3","action":"shell","app":"Picket"}"#,
            "c3").is_err());
        assert!(parse_command(
            r#"{"id":"other","action":"open","app":"Picket"}"#,
            "c4").is_err());
        assert!(parse_command(
            r#"{"id":"c5","action":"open"}"#, "c5").is_err());
        assert!(parse_command(
            r#"{"id":"../evil","action":"refresh"}"#,
            "../evil").is_err());
        // Refresh / update-all need no app; aliases canonicalize.
        assert_eq!(parse_command(
            r#"{"id":"c6","action":"update_all"}"#, "c6")
            .unwrap().action, "update-all");
        assert!(parse_command(
            r#"{"id":"c7","action":"refresh","app":null}"#,
            "c7").is_ok());
        assert!(parse_command("not json", "c8").is_err());
        // Desktop-parity actions: reinstall + toggles need
        // an app, check-updates/always-force do not, and
        // arming always-force needs confirm.
        for action in ["auto-update-on", "auto-update-off"] {
            let text = format!(
                r#"{{"id":"c9","action":"{action}","app":"Picket"}}"#);
            assert_eq!(parse_command(&text, "c9").unwrap().action,
                       action);
        }
        // Reinstall/close are destructive: confirm required.
        for action in ["reinstall", "close"] {
            let text = format!(
                r#"{{"id":"c9","action":"{action}","app":"Picket"}}"#);
            assert_eq!(parse_command(&text, "c9").unwrap_err(),
                       "confirm-required");
            let text = format!(
                r#"{{"id":"c9","action":"{action}","app":"Picket","confirm":true}}"#);
            assert!(parse_command(&text, "c9").is_ok());
        }
        assert_eq!(parse_command(
            r#"{"id":"c10","action":"check-updates"}"#, "c10")
            .unwrap().action, "check-updates");
        // Targeted check-updates keeps its app (the broker
        // translates slugs; LR resolves repo/name/alias).
        for app in ["Toolbox", "PhotoCraftExpress",
                    "HomesteadCompanion", "toolbox",
                    "photocraft", "companion"] {
            let text = format!(
                r#"{{"id":"c10","action":"check-updates","app":"{app}"}}"#);
            let cmd = parse_command(&text, "c10").unwrap();
            assert_eq!(cmd.app.as_deref(), Some(app));
        }
        assert_eq!(parse_command(
            r#"{"id":"c11","action":"always-force-on"}"#, "c11")
            .unwrap_err(), "confirm-required");
        assert!(parse_command(
            r#"{"id":"c11","action":"always-force-on","confirm":true}"#,
            "c11").is_ok());
        assert!(parse_command(
            r#"{"id":"c12","action":"always-force-off"}"#, "c12")
            .is_ok());
    }

    #[test]
    fn result_states_and_finished_at() {
        let queued = CommandResult::new("c1", "queued", "waiting");
        assert_eq!(queued.finished_at, None);
        let running = CommandResult::new("c1", "running", "go");
        assert_eq!(running.finished_at, None);
        for state in ["landed", "failed", "uac_needed"] {
            let r = CommandResult::new("c1", state, "done");
            assert!(r.finished_at.is_some(), "{state}");
            let json = serde_json::to_string(&r).unwrap();
            let back: CommandResult =
                serde_json::from_str(&json).unwrap();
            assert_eq!(back.state, state);
        }
    }

    #[test]
    fn state_file_schema_shape() {
        let state = StateFile {
            schema: 1, schema_version: 1,
            generated_at: 1798489740,
            lr_version: "0.1.0".into(),
            catalog: CatalogState {
                last_success_at: Some(1798489700),
                last_attempt_at: Some(1798489740),
                rate_limit_until: None,
                stale_reason: None,
                stale_since: None,
                next_check_at: Some(1798490040),
                repo_list_at: Some(1798489700),
                api_verified_at: Some(1798489700),
                rate_remaining: Some(42),
            },
            updates_owed_count: 1,
            always_force_update: true,
            apps: vec![AppState {
                id: "Picket".into(), label: "Picket".into(),
                installed: true,
                installed_version: Some("1.3.0".into()),
                latest_version: Some("1.3.0".into()),
                patch_at: Some(1798489293),
                installed_patch_at: Some(1798489293),
                last_updated_at: Some(1798489740),
                update_state: "owed".into(),
                force_backoff: None,
                rollback_available: true,
                rollback_version: Some("1.2.0".into()),
                rollback_hold: false,
                download_size: Some(123),
                latest_fingerprint: Some(
                    "Picket-Setup.exe|123|2026-12-30T00:00:00Z|sha256:abc".into()),
                busy: String::new(), note: String::new(),
                description: "Panels".into(),
                homepage: String::new(),
                html_url: "https://github.com/shawnrodis/Picket".into(),
                web_url: String::new(),
                notes: "Fixed things".into(),
                auto_update: false,
                android_url: "https://example.invalid/Picket.apk".into(),
                android_size: 42,
                android_digest: "sha256:abc".into(),
                android_fingerprint: Some(
                    "Picket.apk|42|2026-12-30T00:00:00Z|sha256:abc".into()),
                android_variants: vec![
                    "Picket.apk|42|2026-12-30T00:00:00Z|sha256:abc".into(),
                    "Picket-arm64.apk|40|2026-12-30T00:00:00Z|sha256:def".into()],
                android_patch_at: Some(1798489293),
                catalog_verified_at: Some(1798489700),
                catalog_feed_at: Some(1798489600),
                platform_supported: true,
                platform_reason: String::new(),
                download_path: Some(
                    "delta-applied 900000 of 33000000 bytes"
                        .into()),
            }],
        };
        let v: serde_json::Value =
            serde_json::to_value(&state).unwrap();
        assert_eq!(v["schema"], 1);
        assert_eq!(v["catalog"]["last_success_at"], 1798489700);
        assert_eq!(v["apps"][0]["update_state"], "owed");
        assert_eq!(v["apps"][0]["rollback_available"], true);
        assert!(v["apps"][0]["latest_fingerprint"].as_str()
            .unwrap().starts_with("Picket-Setup.exe|123|"));
        assert_eq!(v["catalog"]["api_verified_at"], 1798489700);
        assert_eq!(v["apps"][0]["android_fingerprint"],
            "Picket.apk|42|2026-12-30T00:00:00Z|sha256:abc");
        assert_eq!(v["apps"][0]["android_patch_at"], 1798489293);
        assert_eq!(v["apps"][0]["android_variants"]
            .as_array().unwrap().len(), 2);
        assert!(v["apps"][0]["android_variants"][1].as_str()
            .unwrap().starts_with("Picket-arm64.apk|40|"));
        assert_eq!(v["apps"][0]["catalog_verified_at"], 1798489700);
        assert_eq!(v["apps"][0]["catalog_feed_at"], 1798489600);
        assert_eq!(v["catalog"]["rate_remaining"], 42);
        // Older state.json without the new fields parses.
        let old: AppState = serde_json::from_value(serde_json::json!({
            "id": "Picket", "label": "Picket", "installed": true,
            "installed_version": "1.3.0",
            "latest_version": "1.3.0", "patch_at": null,
            "last_updated_at": null, "update_state": "current",
            "force_backoff": null })).unwrap();
        assert_eq!(old.latest_fingerprint, None);
        // Pre-patch state.json: new fields default null.
        assert_eq!(old.android_fingerprint, None);
        assert_eq!(old.android_patch_at, None);
        assert!(old.android_variants.is_empty());
        assert_eq!(old.catalog_verified_at, None);
        assert_eq!(old.catalog_feed_at, None);
        assert!(old.auto_update);
        assert_eq!(v["always_force_update"], true);
        assert_eq!(v["apps"][0]["auto_update"], false);
        assert_eq!(v["apps"][0]["notes"], "Fixed things");
        assert_eq!(v["updates_owed_count"], 1);
    }

    #[test]
    fn catalog_age_label_honest() {
        assert!(catalog_age_label(Some(1000), 1030, None)
            .contains("just now"));
        assert!(catalog_age_label(Some(1000), 1000 + 7200,
                                  Some("rate-limit"))
            .contains("stale (rate-limit)"));
        assert!(catalog_age_label(None, 1000, Some("offline"))
            .contains("never"));
    }

    #[test]
    fn prune_drops_oldest_pairs_only() {
        let ids: Vec<String> =
            (0..5).map(|i| format!("c{i}")).collect();
        assert_eq!(prune_candidates(ids.clone(), 5),
                   Vec::<String>::new());
        assert_eq!(prune_candidates(ids, 3), vec!["c0", "c1"]);
    }

    #[test]
    fn atomic_write_roundtrip() {
        let dir = std::env::temp_dir().join(format!(
            "lr-remote-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("state.json");
        write_json_atomic(&path,
            &serde_json::json!({"a": 1})).unwrap();
        write_json_atomic(&path,
            &serde_json::json!({"a": 2})).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"a\": 2"), "{text}");
        // No tmp litter.
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Desktop -> phone install (Send to phone): LR writes one
/// command file per press; Homestead desktop (the paired
/// side) forwards it to Companion over its authenticated
/// reverse channel and writes the outcome to phone-results.
/// LR itself holds no pairing token, so an unpaired computer
/// gets an honest unpaired result, never a silent drop.
pub fn phone_commands_dir() -> PathBuf {
    diag::app_dir().join("phone-commands")
}
pub fn phone_results_dir() -> PathBuf {
    diag::app_dir().join("phone-results")
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PhoneCommand {
    pub id: String,
    /// apk | web | open | uninstall | status.
    pub kind: String,
    /// install | reinstall (apk only; prompt wording).
    #[serde(default)]
    pub action: String,
    pub repo: String,
    pub name: String,
    pub version: String,
    pub url: String,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub digest: String,
    pub requested_at: u64,
}

/// The only repos a phone command may name, with the Android
/// package Companion must verify inside the APK. Web-only
/// Lumpiacraft has no package.
pub fn phone_package(repo: &str) -> Option<Option<&'static str>> {
    match repo {
        "Toolbox" => Some(Some("com.shawnrodis.toolbox")),
        "PhotoCraftExpress" =>
            Some(Some("com.shawnrodis.photocraftexpress")),
        "Homestead" =>
            Some(Some("com.shawnrodis.homesteadcompanion")),
        "Lumpiacraft" => Some(None),
        _ => None,
    }
}

/// Pure validation shared by LR (write side) and tests;
/// Homestead and Companion re-validate independently.
pub fn valid_phone_command(cmd: &PhoneCommand) -> bool {
    if !valid_id(&cmd.id) { return false; }
    let Some(pkg) = phone_package(&cmd.repo) else {
        return false;
    };
    match cmd.kind.as_str() {
        "apk" => pkg.is_some()
            && cmd.url.starts_with(&format!(
                "https://github.com/shawnrodis/{}/releases/download/",
                cmd.repo))
            && cmd.url.ends_with(".apk")
            && cmd.size > 0
            && cmd.digest.strip_prefix("sha256:")
                .map(|d| d.len() == 64
                    && d.chars().all(|c| c.is_ascii_hexdigit()))
                .unwrap_or(false),
        "web" => matches!(cmd.repo.as_str(),
                    "Toolbox" | "Lumpiacraft")
            && cmd.url.starts_with(&format!(
                "https://shawnrodis.github.io/{}/", cmd.repo)),
        // Reverse manage: prompt on the phone first;
        // status is a read-only fleet report.
        "open" | "uninstall" => pkg.is_some(),
        "status" => true,
        _ => false,
    }
}
