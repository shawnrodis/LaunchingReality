//! Delta updates: a release may carry `delta-manifest.json`
//! (schema 1, shared fleet format) plus bsdiff delta assets.
//! When the installer cache holds the exact previous
//! installer a delta was made from (matched by SHA-256), the
//! small delta is downloaded instead of the full installer,
//! the full asset is reconstructed locally, and its SHA-256
//! must match the manifest (and the catalog digest) before
//! anything installs. Any mismatch, missing piece, or error
//! falls back to the full download — a partial or unverified
//! reconstruction is never installed.
//!
//! The patch format is standard BSDIFF40 (bzip2-compressed
//! control/diff/extra blocks), so deltas made by any fleet
//! producer apply here. Only the apply side lives in the
//! app; producing deltas is a release-time script
//! (scripts/make-delta-manifest.py).

use serde::Deserialize;
use sha2::Digest;

pub const MANIFEST_NAME: &str = "delta-manifest.json";
/// A manifest is small JSON; anything bigger is not one.
pub const MAX_MANIFEST_BYTES: u64 = 1_000_000;
/// Reconstruction cap: no fleet installer is near this, and
/// a hostile/broken manifest must not allocate unbounded.
pub const MAX_FULL_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Clone, Debug, Deserialize)]
pub struct Manifest {
    pub schema: u32,
    #[serde(default)]
    pub app: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub assets: Vec<ManifestAsset>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ManifestAsset {
    pub platform: String,
    pub asset_name: String,
    pub full_sha256: String,
    pub full_size: u64,
    #[serde(default)]
    pub deltas: Vec<ManifestDelta>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ManifestDelta {
    pub from_sha256: String,
    pub from_size: u64,
    pub delta_asset: String,
    pub delta_sha256: String,
    pub delta_size: u64,
    pub algorithm: String,
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", sha2::Sha256::digest(bytes))
}

fn is_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The manifest entry for this platform + asset, validated
/// against the catalog asset it claims to reconstruct.
/// Android (and any other platform) entries are ignored
/// gracefully — this launcher installs Windows/Mac only.
/// Err(reason) is a fallback reason, never a hard failure.
pub fn select<'a>(manifest: &'a Manifest, platform: &str,
                  asset_name: &str, asset_size: u64,
                  asset_digest: &str)
    -> Result<&'a ManifestAsset, String> {
    if manifest.schema != 1 {
        return Err(format!(
            "manifest-schema-{}-unsupported", manifest.schema));
    }
    let entry = manifest.assets.iter().find(|a|
        a.platform == platform && a.asset_name == asset_name)
        .ok_or_else(|| format!(
            "no-manifest-entry platform={platform} \
             asset={asset_name}"))?;
    if entry.full_size != asset_size
        || entry.full_size == 0
        || entry.full_size > MAX_FULL_BYTES {
        return Err(format!(
            "manifest-full-size-mismatch manifest={} \
             catalog={asset_size}", entry.full_size));
    }
    if !is_sha256(&entry.full_sha256) {
        return Err("manifest-full-sha-malformed".into());
    }
    if let Some(want) = asset_digest.strip_prefix("sha256:") {
        if !entry.full_sha256.eq_ignore_ascii_case(want) {
            return Err(
                "manifest-full-sha-vs-catalog-mismatch".into());
        }
    }
    Ok(entry)
}

/// Deltas from this entry that are usable at all (bsdiff,
/// sane sizes, well-formed hashes, delta actually smaller
/// than the full asset). Unusable ones are skipped with
/// their reason kept for the fallback log.
pub fn usable_deltas(entry: &ManifestAsset)
    -> Vec<&ManifestDelta> {
    entry.deltas.iter().filter(|d|
        d.algorithm == "bsdiff"
        && is_sha256(&d.from_sha256)
        && is_sha256(&d.delta_sha256)
        && d.from_size > 0
        && d.from_size <= MAX_FULL_BYTES
        && d.delta_size > 0
        && d.delta_size < entry.full_size
        && safe_asset_name(&d.delta_asset))
        .collect()
}

/// A delta asset name must be a bare filename: it becomes a
/// path in the downloads cache, so no separators, no "..".
pub fn safe_asset_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && !name.contains(['/', '\\', ':'])
        && name != "." && name != ".."
        && !name.starts_with('.')
}

// ---- BSDIFF40 apply ----

/// bsdiff's sign-magnitude little-endian offset encoding.
fn offtin(buf: &[u8]) -> i64 {
    let mut y = (buf[7] & 0x7F) as i64;
    for i in (0..7).rev() {
        y = y * 256 + buf[i] as i64;
    }
    if buf[7] & 0x80 != 0 { -y } else { y }
}

fn bunzip(data: &[u8], cap: usize) -> Result<Vec<u8>, String> {
    use std::io::Read;
    let mut out = Vec::new();
    let mut dec = bzip2::read::BzDecoder::new(data);
    // Read one byte past the cap so an over-cap stream is
    // detected instead of silently truncated.
    let mut limited = dec.by_ref().take(cap as u64 + 1);
    limited.read_to_end(&mut out)
        .map_err(|e| format!("bsdiff bzip2 block: {e}"))?;
    if out.len() > cap {
        return Err("bsdiff block over size cap".into());
    }
    Ok(out)
}

/// Apply a BSDIFF40 patch to `old`, producing the new
/// bytes. Every offset/length from the patch is bounds
/// checked; a malformed patch is an Err (the caller falls
/// back to the full download), never a panic or a partial
/// result. The caller still hash-verifies the output.
pub fn bsdiff_apply(old: &[u8], patch: &[u8])
    -> Result<Vec<u8>, String> {
    if patch.len() < 32 || &patch[..8] != b"BSDIFF40" {
        return Err("bsdiff bad header".into());
    }
    let ctrl_len = offtin(&patch[8..16]);
    let diff_len = offtin(&patch[16..24]);
    let new_size = offtin(&patch[24..32]);
    if ctrl_len < 0 || diff_len < 0 || new_size < 0
        || new_size as u64 > MAX_FULL_BYTES {
        return Err(format!(
            "bsdiff bad lengths ctrl={ctrl_len} \
             diff={diff_len} new={new_size}"));
    }
    let (ctrl_len, diff_len, new_size) =
        (ctrl_len as usize, diff_len as usize,
         new_size as usize);
    let ctrl_end = 32usize.checked_add(ctrl_len)
        .filter(|e| *e <= patch.len())
        .ok_or("bsdiff ctrl block past patch end")?;
    let diff_end = ctrl_end.checked_add(diff_len)
        .filter(|e| *e <= patch.len())
        .ok_or("bsdiff diff block past patch end")?;
    // Decompressed caps: ctrl triples are 24 bytes each and
    // each covers at least... a hostile patch could claim
    // many tiny steps; cap ctrl at 24 bytes per output byte
    // plus slack, diff/extra at the output size.
    let ctrl = bunzip(&patch[32..ctrl_end],
        new_size.saturating_mul(24).saturating_add(24))?;
    let diff = bunzip(&patch[ctrl_end..diff_end], new_size)?;
    let extra = bunzip(&patch[diff_end..], new_size)?;
    if ctrl.len() % 24 != 0 {
        return Err("bsdiff ctrl not a multiple of 24".into());
    }
    let mut new = vec![0u8; new_size];
    let (mut new_pos, mut old_pos) = (0usize, 0i64);
    let (mut diff_pos, mut extra_pos) = (0usize, 0usize);
    for triple in ctrl.chunks_exact(24) {
        let x = offtin(&triple[0..8]);   // diff bytes
        let y = offtin(&triple[8..16]);  // extra bytes
        let z = offtin(&triple[16..24]); // old seek
        if x < 0 || y < 0 {
            return Err("bsdiff negative step".into());
        }
        let (x, y) = (x as usize, y as usize);
        // Diff step: new[i] = old[old_pos+i] + diff[i],
        // with old bytes outside the old file reading as 0
        // (standard bspatch semantics).
        if new_pos.checked_add(x).map(|e| e > new_size)
            .unwrap_or(true)
            || diff_pos.checked_add(x)
                .map(|e| e > diff.len()).unwrap_or(true) {
            return Err("bsdiff diff step out of bounds".into());
        }
        for i in 0..x {
            let o = old_pos + i as i64;
            let old_byte = if o >= 0
                && (o as usize) < old.len() {
                old[o as usize]
            } else { 0 };
            new[new_pos + i] =
                old_byte.wrapping_add(diff[diff_pos + i]);
        }
        new_pos += x;
        diff_pos += x;
        old_pos += x as i64;
        // Extra step: literal bytes.
        if new_pos.checked_add(y).map(|e| e > new_size)
            .unwrap_or(true)
            || extra_pos.checked_add(y)
                .map(|e| e > extra.len()).unwrap_or(true) {
            return Err("bsdiff extra step out of bounds".into());
        }
        new[new_pos..new_pos + y]
            .copy_from_slice(&extra[extra_pos..extra_pos + y]);
        new_pos += y;
        extra_pos += y;
        old_pos += z;
    }
    if new_pos != new_size {
        return Err(format!(
            "bsdiff produced {new_pos} of {new_size} bytes"));
    }
    Ok(new)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Real BSDIFF40 patch (bsdiff4) old -> new, pinned so a
    // format drift in either direction fails here.
    fn old() -> Vec<u8> {
        "hello world, this is the previous installer payload. "
            .repeat(20).into_bytes()
    }
    fn fixture_patch() -> Vec<u8> {
        let hex = "425344494646343048000000000000003000000000000000ca03000000000000425a6839314159265359e062b34c0000a77044584c10200002400010002000508069a68114d498d4f496885cbe450be22839a048225551fd086086284f0bb9229c2848703159a600425a68393141592653592f3e0e5f0000005000c00000c00800200020a9320cd34ba428454378bb9229c2848179f072f8425a6839314159265359241c4ea1000015178060000201008022241440200021249a7a8d3210340d086d822120ae023d75db99ccf8bb9229c2848120e27508";
        let hex: String = hex.chars()
            .filter(|c| !c.is_whitespace()).collect();
        (0..hex.len()).step_by(2).map(|i|
            u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn bsdiff_apply_reconstructs_fixture() {
        let new = bsdiff_apply(&old(), &fixture_patch()).unwrap();
        let expect = format!("{}extra tail",
            "hello world, this is the NEW installer payload! "
                .repeat(20));
        assert_eq!(new, expect.as_bytes());
    }

    #[test]
    fn bsdiff_apply_rejects_garbage_never_panics() {
        assert!(bsdiff_apply(&old(), b"").is_err());
        assert!(bsdiff_apply(&old(), b"BSDIFF40").is_err());
        let mut p = fixture_patch();
        p[10] = 0xFF; // ctrl length blows up
        assert!(bsdiff_apply(&old(), &p).is_err());
        let p = fixture_patch();
        assert!(bsdiff_apply(&old(), &p[..p.len() / 2]).is_err());
        // Wrong old bytes still "apply" mechanically; the
        // caller's SHA-256 check is what rejects them.
        let wrong = bsdiff_apply(b"different old bytes",
                                 &fixture_patch()).unwrap();
        assert_ne!(sha256_hex(&wrong),
                   sha256_hex(&bsdiff_apply(&old(),
                       &fixture_patch()).unwrap()));
    }

    fn manifest() -> Manifest {
        serde_json::from_str(&format!(r#"{{
            "schema": 1, "app": "homestead",
            "version": "2.12.0",
            "assets": [
              {{"platform": "android",
                "asset_name": "Homestead.apk",
                "full_sha256": "{}",
                "full_size": 5000, "deltas": []}},
              {{"platform": "windows",
                "asset_name": "Homestead-Setup-v2.12.0.exe",
                "full_sha256": "{}",
                "full_size": 33000000,
                "deltas": [
                  {{"from_sha256": "{}",
                    "from_size": 32000000,
                    "delta_asset":
                      "Homestead-Setup-v2.12.0.exe.bsdiff",
                    "delta_sha256": "{}",
                    "delta_size": 900000,
                    "algorithm": "bsdiff"}},
                  {{"from_sha256": "{}",
                    "from_size": 1,
                    "delta_asset": "../evil.bsdiff",
                    "delta_sha256": "{}",
                    "delta_size": 99999999,
                    "algorithm": "bsdiff"}}
                ]}}
            ]}}"#,
            "a".repeat(64), "b".repeat(64), "c".repeat(64),
            "d".repeat(64), "e".repeat(64), "f".repeat(64)))
            .unwrap()
    }

    #[test]
    fn select_validates_and_ignores_android() {
        let m = manifest();
        let digest = format!("sha256:{}", "b".repeat(64));
        let e = select(&m, "windows",
            "Homestead-Setup-v2.12.0.exe", 33_000_000,
            &digest).unwrap();
        // Only the sane delta is usable: the traversal name
        // and not-smaller delta are filtered out.
        assert_eq!(usable_deltas(e).len(), 1);
        // Catalog digest disagreement -> fallback reason.
        assert!(select(&m, "windows",
            "Homestead-Setup-v2.12.0.exe", 33_000_000,
            &format!("sha256:{}", "0".repeat(64))).is_err());
        // Size disagreement -> fallback reason.
        assert!(select(&m, "windows",
            "Homestead-Setup-v2.12.0.exe", 1, &digest)
            .is_err());
        // No mac entry -> graceful fallback, android entry
        // never selected for a desktop install.
        assert!(select(&m, "macos",
            "Homestead-Setup-v2.12.0.exe", 33_000_000,
            &digest).is_err());
        let mut m2 = manifest();
        m2.schema = 2;
        assert!(select(&m2, "windows",
            "Homestead-Setup-v2.12.0.exe", 33_000_000,
            &digest).is_err());
    }

    #[test]
    fn safe_names_only() {
        assert!(safe_asset_name("App-Setup.exe.bsdiff"));
        assert!(!safe_asset_name("../evil.bsdiff"));
        assert!(!safe_asset_name("a/b.bsdiff"));
        assert!(!safe_asset_name("a\\b.bsdiff"));
        assert!(!safe_asset_name(".hidden"));
        assert!(!safe_asset_name(""));
    }
}
