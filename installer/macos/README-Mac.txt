Launching Reality for Mac

Launcher and updater for Shawn Rodis apps. Sits in the menu
bar, keeps everything installed up to date in the background.

Install
1. Open the DMG and drag "Launching Reality.app" onto the
   Applications shortcut in the same window.
2. The build is unsigned, so macOS will block it the first
   time. Either right-click the app and choose Open, or run
   this in Terminal:
     xattr -dr com.apple.quarantine "/Applications/Launching Reality.app"

Updates: the app checks in the background every few minutes
and installs updates itself, including its own. Settings has
Check for updates and Reinstall / patch.
