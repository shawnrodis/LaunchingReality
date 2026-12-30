<img src="assets/icon-readme.png" width="96" alt="Launching Reality icon">

# Launching Reality

One place for all my apps. It pulls them from GitHub, shows
what's installed and what version, and keeps everything up to
date in the background — including itself. New apps show up on
their own when I publish them.

**[Download the latest release](https://github.com/shawnrodis/LaunchingReality/releases/latest)**

![Launching Reality](assets/screenshots/launching-reality-main-v3.png)

**Patched 2026-12-30 (v0.1.0):** On Mac my state, cache,
icons, logs, and prefs moved out of Documents (which macOS
guards with a permission prompt) into
`~/Library/Application Support/Launching Reality`. The
the old Documents folder is never touched at all — not
read, copied, or scanned — so no permission prompt can
come from it; state and prefs regenerate in Application
Support, and a marker there records the legacy path. Windows paths are unchanged
(`Documents\Launching Reality`), and the
`LAUNCHING_REALITY_DIR` override still wins everywhere.
Same v0.1.0, rebuilt in place.

**Patched 2026-12-30 (v0.1.0):** Launching Reality is the
one GitHub catalog authority per machine, and it now spends
the shared unauthenticated quota (60/hr per IP) like it.
Periodic checks phase-stagger per machine (hostname hash)
so several machines on one IP don't align; local detection,
feed checks, installs, and `state.json` publishing stay at
roughly five minutes whatever the quota, while the
API-spending work (hourly repo list and full releases
refresh) stretches to every 2–4 hours as the rate limit
runs low, the full refresh only runs with healthy quota
and skips repos the API verified within the hour, and a
hard backoff still serves cache until reset. A manual
check always runs a real pass. Freshness is honest: a
cache-only pass no longer moves "last successful check"
or reads fresh, and `state.json` now also carries each
app's latest asset fingerprint plus the catalog's last
API verification and rate remaining, so my other apps can
defer to it instead of calling GitHub themselves (a stale
catalog still says so, with the reason).

**Patched 2026-12-28 (v0.1.0):** Defender false-positive
audit, second pass. The recovery build still spawned
reg.exe at startup for the OS version and on every
detection pass for the uninstall registry, and PowerShell
to read exe versions and shortcut targets — I replaced all
of those with the registry API, the version-resource API,
and IShellLink COM, so no reg/PowerShell/cmd/taskkill/
sc/rundll32 child is ever spawned. Service stop/start and
process-tree kills go through the SCM and TerminateProcess
APIs, uninstalls run their exe directly instead of through
cmd, URLs open through ShellExecute, downloads land in the
LocalAppData installer cache instead of Temp, and the
self-update helper copy is LaunchingRealityUpdateHelper.exe
in that cache with no detached flag. The installer exe
itself carries version info now too. Logs name the
Defender-shaped states: an app the registry calls
installed whose exe is gone (Utility Closet, shortcut
remaining) logs quarantine_suspected, as do a missing
Startup shortcut target, a missing installer/uninstaller,
and blocked spawns (access denied, bad image, UAC
declined); startup logs the exe, recorded fingerprint,
and cache path, and autostart/cache changes are logged.
Homestead Companion also read as v0.12.0 while v0.14.0 was
published, because Companion releases are
prerelease-flagged and I filtered prereleases out — its
track counts them now. Mac relaunch confirmation also matches the process
inside the .app bundle now (a hidden/menu-bar Homestead
read as not running and could never confirm), and an
already-running bundle confirms as already-running
hidden instead of failing. Remote commands unchanged.
Quarantine-suspected, blocked spawns and update failures
also drop a timestamped LaunchingReality-diagnostic-*.log
(sanitized tail, newest 10 kept) in the real Downloads
folder for upload, naming the affected app; Export all
logs remains the manual path. Partial downloads are
stem.download in the cache (never .exe.part in Temp,
which Defender blocked as a trojan on 2026-12-28); the
real exe name appears only after size+SHA-256 verify,
and a download that vanishes logs quarantine_suspected.
Same v0.1.0, rebuilt in
place.

**Patched 2026-12-28 (v0.1.0):** a self-update can no
longer leave Launching Reality missing. My installer
renamed the live exe aside before extracting the new one,
so a failed or racing install could leave the shortcut
pointing at nothing. It now extracts the new exe beside
the old one first, swaps only once that succeeds, puts
the previous exe back if the swap fails, and refuses to
run two installers at once; the update helper also
checks the exe exists after the installer and restores
the previous copy or retries once if it does not. Force
on Launching Reality itself now actually exits so the
helper can install, the uninstall path refuses itself at
every layer, and the Mac install stages the new bundle
before swapping instead of deleting the old app first.
Defender also quarantined this build as a Trojan the
same evening: an unsigned exe with no version info,
Run-key autostart rewritten via reg.exe on every launch,
a remote command channel, and cached installers stored
in Documents under bare SHA-256 filenames. The exe now
carries proper version info, autostart is a Startup
shortcut (the Run value is migrated away), and the
installer cache lives in LocalAppData (Application
Support on Mac) keeping each installer's real filename. Remote update/force/install/
uninstall/open/close/rollback from Companion is
unchanged. Same v0.1.0, rebuilt in place.

**Patched 2026-12-28 (v0.1.0):** same-version patches
actually land now. Mastering Reality, PaperTrail, and
Utility Closet installers were exiting fine with their
files replaced, but I called every one "install not
verified by re-detection", left the update owed, and
still wrote "updated" in the history — my proof compared
the exe's timestamp against the release asset's upload
time, and installers preserve the build-time timestamp,
which is always older than the upload. I now snapshot
the whole install folder (file sizes, timestamps, and
hashes of the payload files) right before the installer
runs and compare after it exits: replaced files, a
rewritten version.txt, or the version moving onto the
target proves it landed, and an installer that changes
nothing still fails honestly with the reason named.
History, the per-pass decision summary, the card, and
the owed count all follow that one verdict. If an
install ever does fail that proof, automatic passes now
back off that exact update for a day instead of
reinstalling it (and re-prompting for administrator
approval) every pass; updating manually still retries
any time, and a newer patch retries on its own. Each
install also logs its full proof — exe path, size,
timestamp and version resource, registry version and
install location, detection source, recorded
fingerprint, installer path and elevation, running
processes, and every sub-check — before and after, and
detection results are cached within a pass instead of
spawning registry and PowerShell probes per app per
re-detect. The catalog
"last successful check" also moves when a pass verifies
fresh data even if another repo rate-limited (it read
"never" while fresh updates were installing), and the
tray heartbeat no longer logs a state-published line
every minute — only on a change or every ten minutes.
Same v0.1.0, rebuilt in place.

**Patched 2026-12-28 (v0.1.0):** I added the shared state
and command channel for Companion: after every catalog
pass, detection, and action I write `state.json` in
Documents\\Launching Reality (schema 1: catalog last
successful/attempted check, rate-limit and stale reason,
next scheduled check, and per app installed/latest
version, patch and updated times, current/owed/unknown,
force backoff, and rollback availability), so Homestead
and Companion read that instead of calling GitHub
themselves. Commands dropped in `commands\\` (refresh,
update, force, install, uninstall, open, close,
update-all, rollback) are polled every few seconds even
in the tray, allowlisted, audit-logged, and idempotent by
id, with results in `results\\`; uninstall, force, and
rollback need confirm=true, and anything that would need
an administrator prompt remotely reports uac_needed
instead of raising one. Update-all updates owed apps one
at a time (itself last) with per-app landed/relaunch
results. I keep one previous installer per app in a
shared content-addressed cache (deduplicated by SHA-256,
bounded, oldest pruned first); updates reuse a verified
cached installer instead of downloading it again, and
rollback verifies the previous installer's SHA before
reverting and holds that newer version so the next
scheduled pass does not reinstall it. Scheduled checks
run quietly in the tray on a deadline with jitter,
honoring rate-limit backoff, and the footer and tiles
show the last successful check, its age, and
stale/unknown instead of calling a cached catalog
current. I also fixed detection holes that hid patches:
cache fallbacks and unreachable feeds no longer read as
verified, prereleases and old-branch hotfixes are never
picked over stable, an installer rename still classifies,
first sighting and a newer exe no longer baseline over a
same-version patch, explicit refresh is never deduped
away, log rotation deletes the old log first, and the
log exporter descends into Flutter's com.example folders.
Update buttons lock once pressed or once updating starts
(disabled with progress, double-clicks cannot retrigger,
unlocking only when the update lands or fails with its
reason on the card); afterwards there is no Update button,
just Open and a persistent confirmation naming the
version, patch time, updated time, and relaunch verdict,
or the failure reason with a Retry button. A landed
install's fingerprint is persisted atomically and read
back before I claim it landed, and it clears the owed
state even when version detection lags, so the same asset
is not reinstalled. Utility Closet's exe under Program
Files (x86) resolves again. Same v0.1.0, rebuilt in place.

**Patched 2026-12-30 (v0.1.0):** a tile no longer keeps a
stale failure after the app proves current. If an app
updated itself and self-reports up-to-date, or a check
pass finds it current, the old "Update failed" note and
any deferred/cooling reason clear with it (persisted
note and backoffs included); while an update is still
owed, the failure and deferred reason stay on the card.
Force-closing a Mac app also works now: it asks the app
to quit, waits, asks again, and only then force-kills
the process inside the .app bundle, which the close
path never matched before. Same v0.1.0, rebuilt in place.

**Patched 2026-12-28 (v0.1.0):** Force means force.
Homestead's desktop process belongs to its SYSTEM service,
and force update used to defer to Homestead's own updater
instead of actually forcing — the card said "Update
deferred (service-owned)" next to a Force update button.
Now both the Force update button and the always-force
toggle push service-owned apps through: one administrator
prompt relaunches the launcher elevated to stop the
service properly, close the app, install, and restart the
service, with no kill/respawn loop and no second prompt.
The toggle asks once per update — if I decline the prompt
or the elevated run fails, that update backs off for
24 hours instead of prompting every pass, and the card
says why; clicking Force update myself always retries.
After a force update lands, apps with a
run-in-background/tray mode (Homestead, Picket, Utility
Closet) reopen even if they weren't visibly running,
verified by a new process appearing; other apps reopen
only if they were running before, never cold-launched
just because they updated. Install fingerprints are
recorded only after re-detection verifies the install
landed, and each check pass ends with one force-decisions
summary line naming every owed app's decision,
fingerprint, backoff expiry, launcher elevation, and
service ownership. The reopen rule is now confirmed, not
assumed, on every route — auto force, the Force button,
the elevated helper, a plain auto-install, and a manual
update: if an app was running it is closed, updated, and
reopened, and background apps (Homestead, Picket, Utility
Closet) reopen even if they were hidden or not visibly
running, while foreground apps that weren't running stay
closed. The reopen is verified by a new process appearing
(one retry), the card keeps an "Updated · relaunch
confirmed" line until the next update is owed — or says
"relaunch failed" plainly if no new process appeared —
and the log records "relaunch confirmed new_pid=…" or
"relaunch failed" with the reason. If the elevated helper
still gets "sc stop FAILED 1052" (service not accepting
stop), it no longer defers: it looks up the service pid,
turns off restart-on-failure so Windows can't respawn it
mid-install, terminates the service process tree, waits
for the service to report stopped, then installs,
restarts the service, restores restart-on-failure, and
the reopen is confirmed as above. Each tile now also
shows its times in the version row, local time: the
installed version with its patch's publish time
("v2.9.0 · patch Dec 28, 3:21 PM") and when that copy was
last updated on this machine ("Updated Dec 28, 3:29 PM").
The updated time is recorded only after an install is
verified landed — auto, manual, force, elevated helper,
and self-update confirmed on the next launch — and
persists across restarts; apps never updated through the
launcher show their exe/bundle time labeled "Installed"
instead, and an unknown patch time is left off rather
than guessed. Same v0.1.0, rebuilt in place.

**Patched 2026-12-28 (v0.1.0):** Settings is now a
full-window page inside the main window — back arrow and
heading in the top bar, same General / Updates / Storage /
Diagnostics categories — instead of a floating popup over
the card grid. Force updates that need administrator
approval no longer elevate console tools directly: a hidden
copy of the app runs them with no console window at any
point, and every program the launcher starts is now logged
with its process id, arguments, and creation flags so a
stray console window can be traced to the launch that made
it. Same v0.1.0, rebuilt in place.

**Patched 2026-12-27 (v0.1.0):** app icons are cached on disk
at card size for your display scale instead of decoding the
full-size source on every open, so the grid appears faster
and still shows icons offline. A changed icon refreshes
itself; the cache is size-bounded and repairs itself if an
entry is damaged. Tray-hidden checks and installs (itself
included) now run at the same roughly five-minute cadence
as when the window is open; only Server mode slows checks
to 30 minutes, and rate-limit backoff still applies.

**Patched 2026-12-27 (v0.1.0):** Send log (card menu and
Settings) opens a prefilled GitHub issue draft in that app's own
repo with the newest sanitized log lines — nothing is uploaded
until you review and submit it. The diagnostics log now records
OS build, GPU, display scale, session start/end reason, update
fingerprints, and OS/HTTP error codes.

**Patched 2026-12-27 (v0.1.0):** catalog checks are atom-feed-first
(the releases API is only hit when a feed changed), rate-limit backoff persists
across restarts, 304 responses reuse the cached catalog instead of
gutting it, and an unknown install fingerprint baselines instead of
reinstalling the same version.

## How it works

- Card grid of every app: icon, description, download size,
  installed version next to the latest. Open what's installed,
  Install what isn't. Search with Ctrl+K, filter by Installed,
  Updates, or Phone & web.
- Click a card's menu for details and release notes.
- Android and web apps (Toolbox, PhotoCraft Express,
  Lumpiacraft, the Homestead companion) get a QR code and link
  instead of an Install button.
- It lives in the tray and starts with Windows, minimized.
  Every few minutes it checks GitHub and silently installs
  updates and same-version patches for everything installed.
  If an app is running, its update waits until it's closed —
  unless Always force update is on in Settings, in which case
  the app is closed, updated, and reopened automatically.
  Apps that install for all users ask for administrator
  approval when they update.
  Automatic updates can be turned off per app.
- The launcher updates itself the same way, from the tray,
  no window needed.
- History tab shows what updated and when. Settings has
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
  Mac, `Documents\Launching Reality` on Windows; see the
  patch note above.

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
