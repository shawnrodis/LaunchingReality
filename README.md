<img src="assets/icon-readme.png" width="96" alt="Launching Reality icon">

# Launching Reality

One place for all my apps. It pulls them from GitHub, shows
what's installed and what version, and keeps everything up to
date in the background — including itself. New apps show up on
their own when I publish them.

**[Download the latest release](https://github.com/shawnrodis/LaunchingReality/releases/latest)**

![Launching Reality](assets/screenshots/launching-reality-main-v3.png)

**Patched 2027-01-01 (v0.1.0):** installed apps could
read as not installed on Windows — File Namer AI,
Leveling Reality, Mastering Reality, and PaperTrail
showed Install while installed. My uninstall-registry
read opened the key without the enumerate permission
Windows requires to list its subkeys, so that whole
detection path silently found nothing and only known
install folders matched. I open both registry views
(64-bit and 32-bit) with query + enumerate permission,
match uninstall entries by their subkey name (the repo
name my installers write) as well as display name, and
log the enumeration tally, each tile's detection
source, registry traces, exe presence, and tracked vs
latest fingerprint on every verdict change. A tile
reading Install while my records say the latest patch
already landed here now logs a named discrepancy, and
an exe that disappears logs the window it vanished in
and drops a diagnostic copy in Downloads. Force
updates: the elevated helper now enables
SeDebugPrivilege before killing (a SYSTEM-owned copy
could still refuse an elevated kill with access
denied), retries once after enabling it, and logs the
target's session and owner; pressing Force manually
still retries immediately instead of waiting out the
24-hour backoff, which only gates the automatic
toggle. Missing-exe log lines no longer claim a
quarantine I have not proven, the installer keeps the
previous exe as a backup until the new one launches
healthy, and a reconstructed delta installer replaces
the cached one in a single rename. Same v0.1.0,
rebuilt in place.

**Patched 2026-12-31 (v0.1.0):** updates can download a
small delta instead of the whole installer when a release
carries a `delta-manifest.json` and my installer cache
holds the exact previous installer it was made from. I
rebuild the full installer locally and verify its SHA-256
before installing; anything that does not check out falls
back to the full download, and the log and `state.json`
say which path each update took. While the window is
hidden in the tray or minimized I also stop drawing frames
entirely — checks, updates, and remote commands keep
running in the background, and the window redraws fresh
when it comes back. Patched 2026-12-31: my own icon is
written into the icon cache like every other app's, so
Companion's Launching Reality tile can show it instead
of an initial-letter placeholder. Patched 2026-12-31:
the first show after a hidden period could come up black
— the UI composed but the surface stayed stale, and a
focus gain while hidden was fought instead of adopted.
Now an OS-presented window is adopted as shown, a focused
window never gates painting, gated frames always schedule
a re-check, and every show runs a repaint burst with a
1px surface nudge that forces the swapchain to
reconfigure. Visibility transitions, frame-skip reasons,
first composed frame latency, and composed/skipped/
repaint counters are logged; a show that composes nothing
within 2 seconds logs a named visible-no-paint error,
drops a diagnostic copy in Downloads, and self-heals.
Same v0.1.0, rebuilt in place.

## How it works

- Card grid of every app: icon, description, download size,
  installed version next to the latest. Open what's installed,
  Install what isn't. Search with Ctrl+K, filter by Installed,
  Updates, or Phone & web.
- Click a card's menu for details and release notes.
- Android and web apps (Toolbox, PhotoCraft Express,
  Lumpiacraft, the Homestead companion) get a QR code and link
  instead of an Install button.
- It lives in the tray/menu bar and starts minimized.
  Every few minutes it checks GitHub and silently installs
  updates and same-version patches for everything installed.
  If an app is running, its update waits until it's closed —
  unless Always force update is on in Settings, in which case
  the app is closed, updated, and reopened automatically.
  Apps that install for all users, or run as
  administrator, ask for administrator approval when they
  update — one prompt covers close, install, and reopen.
  Automatic updates can be turned off per app.
- The launcher updates itself the same way, from the tray,
  no window needed.
- Settings has
  Check for updates, Reinstall / patch, screenshot capture
  (saves to Downloads), a diagnostics log toggle with Copy log,
  Send log (prefilled GitHub issue), and Export all logs (one
  sanitized zip of every installed app's logs). Server mode slows
  checks down for quiet machines.
- Downloads are verified (size and SHA-256 digest) before
  anything installs, and interrupted downloads resume.
  Verified installers are kept in one shared cache, so a
  repeat update does not download the same file again and
  the previous version stays available for rollback.
- It publishes `state.json` for Companion/Homestead and
  takes remote commands (update-all and rollback included)
  from a commands folder next to it — in
  `~/Library/Application Support/Launching Reality` on
  Mac, `Documents\Launching Reality` on Windows. Other apps
  read that state instead of polling GitHub themselves.
  Remote install, update, force, reinstall, check for
  updates, open, close, rollback, uninstall, and the
  Automatic updates / Always force update toggles work
  like pressing the button on that computer:
  administrator approval is asked for there, and the
  result says whether it was approved, declined, or
  timed out.

## Install

Windows: run the Setup exe. It's unsigned, so SmartScreen may
warn the first time: More info, then Run anyway.

Mac: open the DMG and drag Launching Reality into
Applications. Unsigned, so the first launch needs right-click,
Open (or
`xattr -dr com.apple.quarantine "/Applications/Launching Reality.app"`).

Closing the window hides it to the tray — that's the point,
it keeps your apps current back there. Quit is on the tray
icon's right-click menu.

## Donations

Free and open source, and staying that way. Donations are optional,
any amount, none expected.

- **Venmo:** [@Shawn-Rodis](https://venmo.com/u/Shawn-Rodis)
- **Cash App:** [$ShawnRodis](https://cash.app/$ShawnRodis)

## License

GPL-3.0. See [LICENSE](LICENSE).
