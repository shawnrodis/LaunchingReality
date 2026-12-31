//! One content-addressed installer cache shared by updates
//! and rollback. Files live under the app-local data dir
//! (%LOCALAPPDATA%\Launching Reality\installer-cache on
//! Windows, ~/Library/Application Support on Mac) at
//! installer-cache\<repo>\<real installer name>.<short
//! hash>.<ext> — never Documents, never a bare SHA filename
//! (Defender quarantined both shapes on 2026-12-28).
//! index.json maps each app to its current / previous /
//! pending installer by SHA, so the previous installer for
//! rollback is just a cache entry — the same bytes are never
//! stored twice, an update whose installer is already cached
//! (verified by SHA) is not downloaded again, and the whole
//! cache is bounded: pruning drops unreferenced entries
//! first, then oldest previous installers, then oldest
//! current ones.

use crate::catalog::Asset;
use crate::diag;
use serde::{Deserialize, Serialize};
use sha2::Digest;
use std::collections::BTreeMap;
use std::path::PathBuf;

/// Total cache bound across every app (current + previous).
pub const CACHE_CAP_BYTES: u64 = 768 * 1024 * 1024;
/// A single installer bigger than this is never cached.
pub const MAX_INSTALLER_BYTES: u64 = 128 * 1024 * 1024;

pub fn cache_root() -> PathBuf {
    // Not Documents: a folder of executables under Documents
    // reads as dropped payloads to Defender (field
    // 2026-12-28, cached Homestead installer quarantined).
    // App-local data is where installer caches belong.
    #[cfg(target_os = "windows")]
    if let Ok(d) = std::env::var("LOCALAPPDATA") {
        if !d.trim().is_empty() {
            return PathBuf::from(d)
                .join("Launching Reality").join("installer-cache");
        }
    }
    #[cfg(target_os = "macos")]
    if let Ok(d) = std::env::var("HOME") {
        if !d.trim().is_empty() {
            return PathBuf::from(d)
                .join("Library/Application Support")
                .join("Launching Reality").join("installer-cache");
        }
    }
    diag::app_dir().join("installer-cache")
}
fn index_path(root: &PathBuf) -> PathBuf { root.join("index.json") }

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Entry {
    pub sha256: String,
    pub size: u64,
    pub asset_name: String,
    pub repo: String,
    pub version: String,
    pub fingerprint: String,
    pub stored_at: u64,
    pub last_used_at: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Slot {
    pub current_sha: Option<String>,
    pub previous_sha: Option<String>,
    pub pending_sha: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Index {
    pub entries: BTreeMap<String, Entry>,
    pub slots: BTreeMap<String, Slot>,
}

pub fn now_epoch() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs()).unwrap_or(0)
}

pub fn sha256_file(path: &PathBuf) -> Option<String> {
    use std::io::Read;
    let mut f = std::fs::File::open(path).ok()?;
    let mut h = sha2::Sha256::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = f.read(&mut buf).ok()?;
        if n == 0 { break; }
        h.update(&buf[..n]);
    }
    Some(format!("{:x}", h.finalize()))
}

fn ext_of(asset_name: &str) -> String {
    let lower = asset_name.to_ascii_lowercase();
    if lower.ends_with(".dmg") { "dmg".into() }
    else if lower.ends_with(".apk") { "apk".into() }
    else { "exe".into() }
}
pub fn entry_path(root: &PathBuf, entry: &Entry) -> PathBuf {
    // Keep the installer's real name, with a short hash
    // suffix to tell same-version patches apart. A bare
    // 64-hex-char .exe name is exactly what Defender
    // quarantined on 2026-12-28 (Homestead-Setup-v2.11.0
    // cached as df1ea43a….exe in Documents).
    let ext = ext_of(&entry.asset_name);
    let stem = entry.asset_name
        .strip_suffix(&format!(".{ext}"))
        .unwrap_or(&entry.asset_name);
    // Index data is local, but never let a name escape the
    // cache root.
    let clean = |s: &str| s.chars()
        .map(|c| if matches!(c, '/' | '\\' | ':') { '_' }
                 else { c })
        .collect::<String>();
    let short = &entry.sha256[..entry.sha256.len().min(8)];
    root.join(clean(&entry.repo))
        .join(format!("{}.{short}.{ext}", clean(stem)))
}

pub fn load_index(root: &PathBuf) -> Index {
    std::fs::read_to_string(index_path(root)).ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}
pub fn save_index(root: &PathBuf, index: &Index) {
    // Skip the write when nothing changed (heartbeat and
    // no-op promotions were rewriting index.json).
    if let Ok(new) = serde_json::to_string(index) {
        if std::fs::read_to_string(index_path(root))
            .map(|old| old == new).unwrap_or(false) {
            return;
        }
    }
    let _ = crate::remote::write_json_atomic(
        &index_path(root), index);
}

pub fn total_size(index: &Index) -> u64 {
    index.entries.values().map(|e| e.size).sum()
}

/// Reference rank for pruning: unreferenced goes first,
/// then previous (rollback) entries, then current; pending
/// and the protected entry are never pruned.
fn reference_rank(index: &Index, sha: &str) -> u8 {
    let mut rank = 0u8;
    for slot in index.slots.values() {
        if slot.pending_sha.as_deref() == Some(sha) {
            return 3;
        }
        if slot.current_sha.as_deref() == Some(sha) {
            rank = rank.max(2);
        }
        if slot.previous_sha.as_deref() == Some(sha) {
            rank = rank.max(1);
        }
    }
    rank
}

/// Pure prune plan: SHAs to evict, in order, until the total
/// fits the cap. Oldest (least recently used) first within
/// each reference rank; protected/pending never evicted.
pub fn prune_plan(index: &Index, cap: u64,
                  protect: Option<&str>) -> Vec<String> {
    let mut total = total_size(index);
    if total <= cap {
        return Vec::new();
    }
    let mut candidates: Vec<&Entry> = index.entries.values()
        .filter(|e| Some(e.sha256.as_str()) != protect
            && reference_rank(index, &e.sha256) < 3)
        .collect();
    candidates.sort_by_key(|e| (
        reference_rank(index, &e.sha256), e.last_used_at));
    let mut evict = Vec::new();
    for entry in candidates {
        if total <= cap { break; }
        total = total.saturating_sub(entry.size);
        evict.push(entry.sha256.clone());
    }
    evict
}

/// Evict per the plan: delete files, drop entries, clear any
/// slot that pointed at an evicted installer (that app's
/// rollback simply becomes unavailable, honestly).
pub fn prune(root: &PathBuf, index: &mut Index, cap: u64,
             protect: Option<&str>) -> Vec<String> {
    let evict = prune_plan(index, cap, protect);
    for sha in &evict {
        if let Some(entry) = index.entries.remove(sha) {
            let _ = std::fs::remove_file(entry_path(root, &entry));
            diag::log(format!(
                "installer cache: pruned {} {} v{} ({} bytes) \
                 to stay under {} byte cap",
                entry.repo, entry.asset_name, entry.version,
                entry.size, cap));
        }
        for slot in index.slots.values_mut() {
            if slot.current_sha.as_deref() == Some(sha) {
                slot.current_sha = None;
            }
            if slot.previous_sha.as_deref() == Some(sha) {
                slot.previous_sha = None;
            }
        }
    }
    evict
}

/// Verify a cached entry's bytes still hash to its SHA and
/// match its recorded size. The only proof trusted before
/// reusing an installer for an update or a rollback.
pub fn verify_entry(root: &PathBuf, entry: &Entry) -> bool {
    let path = entry_path(root, entry);
    std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0)
        == entry.size
        && entry.size > 0
        && sha256_file(&path).as_deref()
            == Some(entry.sha256.as_str())
}

/// A verified cached installer for this exact asset, if one
/// is already here: matched by the asset's published SHA-256
/// digest, or by fingerprint when GitHub gave no digest.
/// Corrupt entries are dropped, never reused.
pub fn find_reusable(root: &PathBuf, asset: &Asset)
    -> Option<PathBuf> {
    let mut index = load_index(root);
    let want_sha = asset.digest.strip_prefix("sha256:")
        .map(|s| s.to_ascii_lowercase());
    let sha = match &want_sha {
        Some(sha) if index.entries.contains_key(sha) =>
            Some(sha.clone()),
        _ => index.entries.values()
            .find(|e| e.fingerprint == asset.fingerprint()
                && e.size == asset.size)
            .map(|e| e.sha256.clone()),
    }?;
    let entry = index.entries.get(&sha)?.clone();
    if entry.size != asset.size {
        return None;
    }
    if !verify_entry(root, &entry) {
        diag::log(format!(
            "installer cache: {} failed SHA verification, \
             dropping it instead of reusing",
            entry.asset_name));
        index.entries.remove(&sha);
        let _ = std::fs::remove_file(entry_path(root, &entry));
        save_index(root, &index);
        return None;
    }
    if let Some(e) = index.entries.get_mut(&sha) {
        e.last_used_at = now_epoch();
    }
    save_index(root, &index);
    diag::log(format!(
        "installer cache: reusing verified {} (sha256 {}…, \
         {} bytes) at {} instead of downloading",
        asset.name, &sha[..sha.len().min(12)], entry.size,
        diag::sanitize_spawn_arg(
            &entry_path(root, &entry).to_string_lossy())));
    Some(entry_path(root, &entry))
}

/// Store a downloaded, verified installer in the cache and
/// mark it pending for the app. Dedupe: identical bytes
/// already cached are kept once (the copy is skipped).
/// Returns the SHA, or None when the file is too big to
/// cache. Promotion to current/previous happens only after
/// the install is verified landed (promote_pending).
pub fn store_pending(root: &PathBuf, src: &PathBuf, repo: &str,
                     version: &str, asset: &Asset)
    -> Option<String> {
    let size = std::fs::metadata(src).map(|m| m.len()).ok()?;
    if size == 0 || size > MAX_INSTALLER_BYTES {
        diag::log(format!(
            "installer cache: {} is {size} bytes, over the \
             per-installer cap, not caching", asset.name));
        return None;
    }
    let sha = sha256_file(src)?;
    if let Some(want) = asset.digest.strip_prefix("sha256:") {
        if !sha.eq_ignore_ascii_case(want) {
            diag::log(format!(
                "installer cache: {} SHA does not match the \
                 published digest, not caching", asset.name));
            return None;
        }
    }
    let mut index = load_index(root);
    let now = now_epoch();
    // Identical bytes already cached keep their original
    // entry identity (name/repo define the path); storing
    // the same SHA under a renamed asset must not write a
    // second copy.
    let existing = index.entries.get(&sha)
        .filter(|e| verify_entry(root, e)).cloned();
    let entry = Entry {
        sha256: sha.clone(), size,
        asset_name: existing.as_ref()
            .map(|e| e.asset_name.clone())
            .unwrap_or_else(|| asset.name.clone()),
        repo: existing.as_ref()
            .map(|e| e.repo.clone())
            .unwrap_or_else(|| repo.to_string()),
        version: version.to_string(),
        fingerprint: asset.fingerprint(),
        stored_at: existing.as_ref()
            .map(|e| e.stored_at).unwrap_or(now),
        last_used_at: now,
    };
    let dest = entry_path(root, &entry);
    if existing.is_some() {
        diag::log(format!(
            "installer cache: {} already cached by SHA \
             (dedupe, no second copy)", asset.name));
    } else {
        let _ = std::fs::create_dir_all(root);
        if let Some(parent) = dest.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let tmp = dest.with_extension(
            format!("tmp-{}", std::process::id()));
        if std::fs::copy(src, &tmp).is_err()
            || std::fs::rename(&tmp, &dest).is_err() {
            let _ = std::fs::remove_file(&tmp);
            diag::log(format!(
                "installer cache: could not store {}",
                asset.name));
            return None;
        }
        if !verify_entry(root, &entry) {
            let _ = std::fs::remove_file(&dest);
            diag::log(format!(
                "installer cache: stored {} failed SHA \
                 verification, dropped", asset.name));
            return None;
        }
    }
    diag::log(format!(
        "installer cache: stored {} v{version} ({} bytes, \
         sha256 {}…) at {} pending promotion",
        asset.name, size, &sha[..sha.len().min(12)],
        diag::sanitize_spawn_arg(&dest.to_string_lossy())));
    index.entries.insert(sha.clone(), entry);
    index.slots.entry(repo.to_string()).or_default()
        .pending_sha = Some(sha.clone());
    prune(root, &mut index, CACHE_CAP_BYTES, Some(&sha));
    save_index(root, &index);
    Some(sha)
}

/// The pending installer landed: it becomes current, and the
/// installer it replaced becomes the one previous entry
/// kept for rollback. Same SHA reinstalled: slots unchanged.
pub fn promote_pending(root: &PathBuf, repo: &str) {
    let mut index = load_index(root);
    let Some(slot) = index.slots.get_mut(repo) else { return };
    let Some(pending) = slot.pending_sha.take() else { return };
    if slot.current_sha.as_deref() != Some(pending.as_str()) {
        slot.previous_sha = slot.current_sha.take();
        slot.current_sha = Some(pending.clone());
    }
    if let Some(e) = index.entries.get_mut(&pending) {
        e.last_used_at = now_epoch();
    }
    prune(root, &mut index, CACHE_CAP_BYTES, Some(&pending));
    save_index(root, &index);
    diag::log(format!(
        "installer cache: {repo} current installer promoted, \
         previous kept for rollback"));
}

/// Install did not land: forget the pending mark. The entry
/// itself stays as an unreferenced, pruneable cache entry.
pub fn clear_pending(root: &PathBuf, repo: &str) {
    let mut index = load_index(root);
    if let Some(slot) = index.slots.get_mut(repo) {
        if slot.pending_sha.take().is_some() {
            save_index(root, &index);
        }
    }
}

/// A cached installer by exact SHA-256, fully verified
/// (size + hash of the bytes on disk). The delta path's
/// "previous installer": reconstruction only ever starts
/// from bytes proven to be the delta's from_sha256.
pub fn verified_entry_by_sha(root: &PathBuf, sha: &str)
    -> Option<(Entry, PathBuf)> {
    let index = load_index(root);
    let entry = index.entries.get(
        &sha.to_ascii_lowercase())?.clone();
    if verify_entry(root, &entry) {
        let path = entry_path(root, &entry);
        Some((entry, path))
    } else {
        diag::log(format!(
            "installer cache: entry {}… failed SHA \
             verification, not usable as a delta base",
            &sha[..sha.len().min(12)]));
        None
    }
}

/// The previous installer kept for rollback, if its entry
/// and file are present at the recorded size. (Full SHA
/// verification runs at rollback time, not on every state
/// publish.)
pub fn previous_entry(root: &PathBuf, repo: &str)
    -> Option<Entry> {
    previous_entry_in(&load_index(root), root, repo)
}
pub fn previous_entry_in(index: &Index, root: &PathBuf,
                         repo: &str) -> Option<Entry> {
    let sha = index.slots.get(repo)?.previous_sha.clone()?;
    let entry = index.entries.get(&sha)?.clone();
    let path = entry_path(root, &entry);
    if std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0)
        == entry.size && entry.size > 0 {
        Some(entry)
    } else {
        None
    }
}

pub fn rollback_available(root: &PathBuf, repo: &str,
                          excluded: bool) -> bool {
    !excluded && previous_entry(root, repo).is_some()
}
pub fn rollback_available_in(index: &Index, root: &PathBuf,
                             repo: &str, excluded: bool)
    -> bool {
    !excluded && previous_entry_in(index, root, repo).is_some()
}

/// Rollback landed: current and previous swap, so rolling
/// back again rolls forward to the version just left.
pub fn swap_slots(root: &PathBuf, repo: &str) {
    let mut index = load_index(root);
    if let Some(slot) = index.slots.get_mut(repo) {
        std::mem::swap(&mut slot.current_sha,
                       &mut slot.previous_sha);
        slot.pending_sha = None;
        save_index(root, &index);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "lr-installcache-test-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
    fn asset(name: &str, bytes: &[u8]) -> Asset {
        Asset {
            name: name.into(), url: "u".into(),
            size: bytes.len() as u64,
            updated_at: "2026-12-28T00:00:00Z".into(),
            digest: format!("sha256:{:x}",
                            sha2::Sha256::digest(bytes)),
        }
    }
    fn write_src(root: &PathBuf, name: &str, bytes: &[u8])
        -> PathBuf {
        let p = root.join(name);
        std::fs::write(&p, bytes).unwrap();
        p
    }

    #[test]
    fn entry_path_keeps_real_name_never_bare_sha() {
        // Defender quarantined a cached installer stored as
        // <64-hex>.exe in Documents (2026-12-28). The cached
        // name must carry the real installer name.
        let entry = Entry {
            sha256: "df1ea43a8abfaab35125f091a692a5c86fbd1642\
                     475ae7d06274f467ac3625a8".replace(' ', ""),
            asset_name: "Homestead-Setup-v2.11.0.exe".into(),
            repo: "Homestead".into(),
            ..Default::default()
        };
        let root = PathBuf::from("cache");
        let path = entry_path(&root, &entry);
        assert_eq!(path, root.join("Homestead").join(
            "Homestead-Setup-v2.11.0.df1ea43a.exe"));
        // A hostile index entry cannot escape the root.
        let evil = Entry {
            asset_name: "..\\..\\evil.exe".into(),
            repo: "../evil".into(),
            ..entry.clone()
        };
        let path = entry_path(&root, &evil);
        assert!(path.starts_with(&root), "{path:?}");
        assert!(!path.to_string_lossy().contains("..\\"),
                "{path:?}");
    }

    #[test]
    fn dedupe_same_bytes_one_entry_and_reuse() {
        let root = test_root("dedupe");
        let bytes = b"installer-bytes-v1".to_vec();
        let a = asset("Picket-Setup-v1.3.0.exe", &bytes);
        let src = write_src(&root, "dl1.exe", &bytes);
        let sha = store_pending(&root, &src, "Picket", "1.3.0",
                                &a).unwrap();
        // Same bytes under another name/app: still one file.
        let b = asset("Picket-Setup-v1.3.0-renamed.exe", &bytes);
        let src2 = write_src(&root, "dl2.exe", &bytes);
        let sha2 = store_pending(&root, &src2, "Picket", "1.3.0",
                                 &b).unwrap();
        assert_eq!(sha, sha2);
        let index = load_index(&root);
        assert_eq!(index.entries.len(), 1);
        // One file, keeping the installer's real name (a
        // bare SHA-named .exe is what Defender quarantined).
        let entry = index.entries.get(&sha).unwrap();
        let path = entry_path(&root, entry);
        assert!(path.exists(), "cached file at {path:?}");
        assert!(path.file_name().unwrap().to_string_lossy()
            .starts_with("Picket-Setup-v1.3.0."),
            "real installer name kept: {path:?}");
        // Update download reuse: verified cache hit by digest.
        let reused = find_reusable(&root, &a).unwrap();
        assert_eq!(std::fs::read(&reused).unwrap(), bytes);
        // Wrong digest/size never reuses.
        let mut wrong = a.clone();
        wrong.size += 1;
        assert!(find_reusable(&root, &wrong).is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn corrupt_entry_never_reused_or_rolled_back() {
        let root = test_root("corrupt");
        let bytes = b"good-installer".to_vec();
        let a = asset("App-Setup.exe", &bytes);
        let src = write_src(&root, "dl.exe", &bytes);
        let sha = store_pending(&root, &src, "App", "1.0.0", &a)
            .unwrap();
        promote_pending(&root, "App");
        // A second version pushes v1 into previous.
        let bytes2 = b"good-installer-v2".to_vec();
        let a2 = asset("App-Setup.exe", &bytes2);
        let src2 = write_src(&root, "dl2.exe", &bytes2);
        store_pending(&root, &src2, "App", "2.0.0", &a2).unwrap();
        promote_pending(&root, "App");
        let prev = previous_entry(&root, "App").unwrap();
        assert_eq!(prev.sha256, sha);
        assert!(verify_entry(&root, &prev));
        // Corrupt the previous file in place (same size).
        let path = entry_path(&root, &prev);
        std::fs::write(&path, vec![b'x'; bytes.len()]).unwrap();
        assert!(!verify_entry(&root, &prev),
                "SHA mismatch must fail verification");
        // Reuse path drops the corrupt entry outright.
        assert!(find_reusable(&root, &a).is_none());
        assert!(!load_index(&root).entries.contains_key(&sha));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn promotion_keeps_one_previous_and_swap_rolls_forward() {
        let root = test_root("slots");
        for (version, bytes) in [("1.0.0", &b"v1"[..]),
                                 ("2.0.0", &b"v2-longer"[..]),
                                 ("3.0.0", &b"v3"[..])] {
            let a = asset("App-Setup.exe", bytes);
            let src = write_src(&root,
                &format!("dl-{version}.exe"), bytes);
            store_pending(&root, &src, "App", version, &a)
                .unwrap();
            promote_pending(&root, "App");
        }
        let index = load_index(&root);
        let slot = &index.slots["App"];
        let cur = &index.entries[slot.current_sha.as_ref().unwrap()];
        let prev = &index.entries[slot.previous_sha.as_ref().unwrap()];
        assert_eq!(cur.version, "3.0.0");
        assert_eq!(prev.version, "2.0.0",
                   "only the one previous installer is kept");
        // Rollback swap: previous becomes current and back.
        swap_slots(&root, "App");
        let index = load_index(&root);
        let slot = &index.slots["App"];
        assert_eq!(index.entries[slot.current_sha.as_ref().unwrap()]
                   .version, "2.0.0");
        assert_eq!(index.entries[slot.previous_sha.as_ref().unwrap()]
                   .version, "3.0.0");
        // Excluded apps never advertise rollback.
        assert!(rollback_available(&root, "App", false));
        assert!(!rollback_available(&root, "App", true));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn prune_bounds_total_oldest_unreferenced_first() {
        let mut index = Index::default();
        let add = |index: &mut Index, sha: &str, size: u64,
                       used: u64| {
            index.entries.insert(sha.into(), Entry {
                sha256: sha.into(), size,
                asset_name: "App-Setup.exe".into(),
                repo: "App".into(), version: "1.0.0".into(),
                fingerprint: String::new(),
                stored_at: used, last_used_at: used,
            });
        };
        add(&mut index, "old-unref", 400, 10);
        add(&mut index, "new-unref", 400, 20);
        add(&mut index, "prev", 400, 5);
        add(&mut index, "cur", 400, 1);
        add(&mut index, "pend", 400, 1);
        index.slots.insert("App".into(), Slot {
            current_sha: Some("cur".into()),
            previous_sha: Some("prev".into()),
            pending_sha: Some("pend".into()),
        });
        // 2000 total, cap 1200: drop both unreferenced
        // (oldest first), keep previous/current/pending even
        // though previous is older than the unreferenced.
        assert_eq!(prune_plan(&index, 1200, None),
                   vec!["old-unref", "new-unref"]);
        // Tighter: previous goes before current; pending and
        // protected never go.
        assert_eq!(prune_plan(&index, 800, None),
                   vec!["old-unref", "new-unref", "prev"]);
        assert_eq!(prune_plan(&index, 400, Some("cur")),
                   vec!["old-unref", "new-unref", "prev"]);
        assert!(prune_plan(&index, 2000, None).is_empty());
    }

    #[test]
    fn store_prunes_to_cap_on_disk() {
        let root = test_root("cap");
        // Fill with an unreferenced entry, then store a new
        // pending installer; prune runs on store. Use the
        // real cap logic via prune() directly with a small
        // cap to keep the test tiny.
        let bytes = vec![7u8; 1000];
        let a = asset("App-Setup.exe", &bytes);
        let src = write_src(&root, "dl.exe", &bytes);
        let sha = store_pending(&root, &src, "App", "1.0.0", &a)
            .unwrap();
        clear_pending(&root, "App");
        let mut index = load_index(&root);
        let evicted = prune(&root, &mut index, 500, None);
        assert_eq!(evicted, vec![sha]);
        assert!(index.entries.is_empty());
        assert!(total_size(&index) <= 500);
        let _ = std::fs::remove_dir_all(&root);
    }
}
