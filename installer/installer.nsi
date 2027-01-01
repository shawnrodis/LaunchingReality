; Launching Reality installer (per-user, no admin)
!define APP_NAME "Launching Reality"
!define APP_VERSION "0.1.0"
!define PUBLISHER "Shawn Rodis"

Name "${APP_NAME} ${APP_VERSION}"
; Version info on the installer exe itself: an unsigned
; installer with no CompanyName/ProductName/FileVersion is
; a Defender/SmartScreen false-positive shape.
VIProductVersion "0.1.0.0"
VIAddVersionKey "CompanyName" "${PUBLISHER}"
VIAddVersionKey "FileDescription" "Launching Reality installer"
VIAddVersionKey "FileVersion" "${APP_VERSION}"
VIAddVersionKey "InternalName" "LaunchingReality-Setup"
VIAddVersionKey "LegalCopyright" "Copyright (c) ${PUBLISHER}"
VIAddVersionKey "OriginalFilename" "LaunchingReality-Setup-${APP_VERSION}.exe"
VIAddVersionKey "ProductName" "${APP_NAME}"
VIAddVersionKey "ProductVersion" "${APP_VERSION}"
OutFile "LaunchingReality-Setup-${APP_VERSION}.exe"
Unicode True
RequestExecutionLevel user
SetCompressor /SOLID lzma
InstallDir "$LOCALAPPDATA\Programs\Launching Reality"
InstallDirRegKey HKCU "Software\LaunchingReality" "InstallDir"

!include "MUI2.nsh"
!define MUI_ABORTWARNING
!define MUI_ICON "..\assets\icon.ico"
!define MUI_UNICON "..\assets\icon.ico"
!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "English"

Function .onInit
  ; One installer at a time: concurrent silent self-updates
  ; racing the exe swap can leave no exe behind at all
  ; (field 2026-12-28, shortcut target gone). A second
  ; installer aborts; the update helper retries once.
  System::Call 'kernel32::CreateMutex(p 0, i 0, t "LaunchingReality.Installer") p .r0'
  System::Call 'kernel32::GetLastError() i .r1'
  StrCmp $1 183 0 done
    Abort
  done:
FunctionEnd

Section "Launching Reality"
  SetOutPath "$INSTDIR"
  ; Stage the new exe beside the live one FIRST and only
  ; swap once it is fully extracted. The old order renamed
  ; the live exe away, then extracted: any extraction
  ; failure after the rename left no LaunchingReality.exe
  ; for the shortcut to find (field 2026-12-28).
  Delete "$INSTDIR\LaunchingReality.exe.new"
  File "/oname=LaunchingReality.exe.new" "..\bundle\LaunchingReality.exe"
  IfFileExists "$INSTDIR\LaunchingReality.exe.new" staged 0
    Abort
  staged:
  Delete "$INSTDIR\LaunchingReality.exe.old"
  IfFileExists "$INSTDIR\LaunchingReality.exe" 0 swap
    Rename "$INSTDIR\LaunchingReality.exe" "$INSTDIR\LaunchingReality.exe.old"
  swap:
  ClearErrors
  Rename "$INSTDIR\LaunchingReality.exe.new" "$INSTDIR\LaunchingReality.exe"
  IfErrors 0 swapped
    ; Swap failed: put the previous exe back, never leave
    ; the install folder without one.
    IfFileExists "$INSTDIR\LaunchingReality.exe.old" 0 +2
      Rename "$INSTDIR\LaunchingReality.exe.old" "$INSTDIR\LaunchingReality.exe"
    Abort
  swapped:
  ; Keep .old as the previous-exe backup until the new
  ; exe launches healthy (the app removes it then). If
  ; the new exe is quarantined before first launch, the
  ; folder still holds a restorable copy instead of
  ; nothing. The next installer deletes a stale .old
  ; before its own swap, above.
  File /oname=LaunchingReality-icon.ico "..\assets\icon.ico"
  WriteUninstaller "$INSTDIR\Uninstall.exe"
  WriteRegStr HKCU "Software\LaunchingReality" "InstallDir" "$INSTDIR"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\LaunchingReality" "DisplayName" "Launching Reality"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\LaunchingReality" "DisplayVersion" "${APP_VERSION}"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\LaunchingReality" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\LaunchingReality" "UninstallString" '"$INSTDIR\Uninstall.exe"'
  ; Tray autostart via Startup shortcut, not the Run key:
  ; unsigned exe + Run-key persistence + remote commands
  ; reads as a RAT to Defender (quarantined 2026-12-28).
  ; Remove the old Run value on upgrade.
  DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "LaunchingReality"
  ; Keep an existing Startup entry as the app last wrote it
  ; (it carries the user's boot-minimized choice); only a
  ; fresh install gets the default minimized entry. The app
  ; reconciles it against Settings on every launch anyway.
  IfFileExists "$SMSTARTUP\Launching Reality.lnk" startup_done 0
    CreateShortcut "$SMSTARTUP\Launching Reality.lnk" "$INSTDIR\LaunchingReality.exe" "--minimized" "$INSTDIR\LaunchingReality-icon.ico"
  startup_done:
  CreateDirectory "$SMPROGRAMS\Launching Reality"
  ; Manual shortcuts ask for the window explicitly: a bare
  ; launch follows the boot-minimized setting instead.
  CreateShortcut "$SMPROGRAMS\Launching Reality\Launching Reality.lnk" "$INSTDIR\LaunchingReality.exe" "--window" "$INSTDIR\LaunchingReality-icon.ico"
  CreateShortcut "$DESKTOP\Launching Reality.lnk" "$INSTDIR\LaunchingReality.exe" "--window" "$INSTDIR\LaunchingReality-icon.ico"
  System::Call 'shell32::SHChangeNotify(i 0x08000000, i 0, i 0, i 0)'
SectionEnd

Section "Uninstall"
  Delete "$INSTDIR\LaunchingReality.exe"
  Delete "$INSTDIR\LaunchingReality.exe.old"
  Delete "$INSTDIR\LaunchingReality.exe.new"
  Delete "$INSTDIR\LaunchingReality-icon.ico"
  Delete "$INSTDIR\Uninstall.exe"
  RMDir "$INSTDIR"
  Delete "$SMPROGRAMS\Launching Reality\Launching Reality.lnk"
  RMDir "$SMPROGRAMS\Launching Reality"
  Delete "$DESKTOP\Launching Reality.lnk"
  Delete "$SMSTARTUP\Launching Reality.lnk"
  DeleteRegKey HKCU "Software\LaunchingReality"
  DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\LaunchingReality"
  DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "LaunchingReality"
SectionEnd
