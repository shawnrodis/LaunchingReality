; Launching Reality installer (per-user, no admin)
!define APP_NAME "Launching Reality"
!define APP_VERSION "0.1.0"
!define PUBLISHER "Shawn Rodis"

Name "${APP_NAME} ${APP_VERSION}"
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

Section "Launching Reality"
  SetOutPath "$INSTDIR"
  ; Locked exe (silent update race): rename the running copy away
  ; first so the new file always lands.
  IfFileExists "$INSTDIR\LaunchingReality.exe" 0 +2
    Rename "$INSTDIR\LaunchingReality.exe" "$INSTDIR\LaunchingReality.exe.old"
  File "..\bundle\LaunchingReality.exe"
  Delete "$INSTDIR\LaunchingReality.exe.old"
  File /oname=LaunchingReality-icon.ico "..\assets\icon.ico"
  WriteUninstaller "$INSTDIR\Uninstall.exe"
  WriteRegStr HKCU "Software\LaunchingReality" "InstallDir" "$INSTDIR"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\LaunchingReality" "DisplayName" "Launching Reality"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\LaunchingReality" "DisplayVersion" "${APP_VERSION}"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\LaunchingReality" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\LaunchingReality" "UninstallString" '"$INSTDIR\Uninstall.exe"'
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "LaunchingReality" '"$INSTDIR\LaunchingReality.exe" --minimized' 
  CreateDirectory "$SMPROGRAMS\Launching Reality"
  CreateShortcut "$SMPROGRAMS\Launching Reality\Launching Reality.lnk" "$INSTDIR\LaunchingReality.exe" "" "$INSTDIR\LaunchingReality-icon.ico"
  CreateShortcut "$DESKTOP\Launching Reality.lnk" "$INSTDIR\LaunchingReality.exe" "" "$INSTDIR\LaunchingReality-icon.ico"
  System::Call 'shell32::SHChangeNotify(i 0x08000000, i 0, i 0, i 0)'
SectionEnd

Section "Uninstall"
  Delete "$INSTDIR\LaunchingReality.exe"
  Delete "$INSTDIR\LaunchingReality.exe.old"
  Delete "$INSTDIR\LaunchingReality-icon.ico"
  Delete "$INSTDIR\Uninstall.exe"
  RMDir "$INSTDIR"
  Delete "$SMPROGRAMS\Launching Reality\Launching Reality.lnk"
  RMDir "$SMPROGRAMS\Launching Reality"
  Delete "$DESKTOP\Launching Reality.lnk"
  DeleteRegKey HKCU "Software\LaunchingReality"
  DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\LaunchingReality"
  DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "LaunchingReality"
SectionEnd
