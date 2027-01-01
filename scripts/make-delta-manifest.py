#!/usr/bin/env python3
"""Make bsdiff delta assets + delta-manifest.json for a release.

Shared fleet format (schema 1): the manifest names each full
asset by SHA-256/size and, per delta, the exact previous
asset it applies to (from_sha256/from_size), the delta file,
and its SHA-256/size. Consumers reconstruct locally and
hash-verify before installing; any mismatch falls back to
the full download.

Usage:
  pip install bsdiff4
  python3 scripts/make-delta-manifest.py \
      --app launching-reality --version 0.1.0 \
      --out-dir dist-delta \
      --pair windows=prev/LaunchingReality-Setup-0.1.0.exe:new/LaunchingReality-Setup-0.1.0.exe \
      --pair macos=prev/LaunchingReality-macOS-v0.1.0.dmg:new/LaunchingReality-macOS-v0.1.0.dmg

Writes <new-asset>.bsdiff per pair plus delta-manifest.json
into --out-dir, verifying each delta reconstructs the new
asset byte-for-byte before writing the manifest. A delta
that is not smaller than the full asset is skipped (the
manifest entry still lists the asset with no deltas, so
consumers log a clean no-usable-delta fallback).
"""
import argparse
import hashlib
import json
import os
import sys


def sha256(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--app", required=True)
    ap.add_argument("--version", required=True)
    ap.add_argument("--out-dir", required=True)
    ap.add_argument("--pair", action="append", required=True,
                    metavar="PLATFORM=PREV:NEW")
    args = ap.parse_args()

    try:
        import bsdiff4
    except ImportError:
        print("bsdiff4 missing: pip install bsdiff4",
              file=sys.stderr)
        return 2

    os.makedirs(args.out_dir, exist_ok=True)
    assets = []
    for pair in args.pair:
        platform, _, paths = pair.partition("=")
        prev_path, sep, new_path = paths.rpartition(":")
        if not platform or not sep:
            print(f"bad --pair {pair!r}", file=sys.stderr)
            return 2
        with open(prev_path, "rb") as f:
            prev = f.read()
        with open(new_path, "rb") as f:
            new = f.read()
        entry = {
            "platform": platform,
            "asset_name": os.path.basename(new_path),
            "full_sha256": sha256(new),
            "full_size": len(new),
            "deltas": [],
        }
        if sha256(prev) == sha256(new):
            print(f"{platform}: previous == new, no delta")
            assets.append(entry)
            continue
        delta = bsdiff4.diff(prev, new)
        # Prove it before publishing it: reconstruction must
        # be byte-identical, or the manifest never ships.
        if bsdiff4.patch(prev, delta) != new:
            print(f"{platform}: delta does not reconstruct, "
                  "aborting", file=sys.stderr)
            return 1
        if len(delta) >= len(new):
            print(f"{platform}: delta {len(delta)} not smaller "
                  f"than full {len(new)}, skipped")
            assets.append(entry)
            continue
        # Fleet naming: the delta asset names the exact
        # previous asset it applies to, by hash prefix.
        delta_name = (os.path.basename(new_path)
                      + ".delta-" + sha256(prev)[:12]
                      + ".bsdiff")
        with open(os.path.join(args.out_dir, delta_name),
                  "wb") as f:
            f.write(delta)
        entry["deltas"].append({
            "from_sha256": sha256(prev),
            "from_size": len(prev),
            "delta_asset": delta_name,
            "delta_sha256": sha256(delta),
            "delta_size": len(delta),
            "algorithm": "bsdiff",
        })
        print(f"{platform}: {delta_name} {len(delta)} bytes "
              f"vs full {len(new)} "
              f"({100 * len(delta) // len(new)}%)")
        assets.append(entry)

    manifest = {"schema": 1, "app": args.app,
                "version": args.version, "assets": assets}
    out = os.path.join(args.out_dir, "delta-manifest.json")
    with open(out, "w") as f:
        json.dump(manifest, f, indent=2)
        f.write("\n")
    print(f"wrote {out}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
