; MyMusicServer installer.
;
; Mirrors the MyPlayer (electron-builder) assisted NSIS installer:
;   1. Choose Installation Options  (Only for me / Anyone who uses this computer)
;   2. Choose Install Location      (default %LOCALAPPDATA%\Programs\MyMusicServer)
;   3. Installing
;   4. Finish with "Run MyMusicServer" checked
; and an uninstaller with Welcome, optional installation choice, progress and Finish.

Unicode true
SetCompressor /SOLID lzma
RequestExecutionLevel user

!ifndef PRODUCT_VERSION
  !define PRODUCT_VERSION "0.4.0"
!endif

!define PROJECT_DIR "${__FILEDIR__}"
!addincludedir "${PROJECT_DIR}\installer\include"
!addplugindir /x86-unicode "${PROJECT_DIR}\installer\plugins\x86-unicode"

!include "MUI2.nsh"
!include "LogicLib.nsh"
!include "FileFunc.nsh"
!include "WinVer.nsh"
!include "WinMessages.nsh"
!include "x64.nsh"
!include "nsDialogs.nsh"
!include "UAC.nsh"

!ifndef BCM_SETSHIELD
  !define BCM_SETSHIELD 0x160C
!endif

!define APP_NAME "MyMusicServer"
!define APP_VERSION "${PRODUCT_VERSION}"
!define APP_EXE "MyMusicServer.exe"
!define APP_FILENAME "MyMusicServer"
!define APP_PUBLISHER "RAKESH"
!define APP_DESCRIPTION "A small Windows music server for up to two paired phones"
!define APP_ICON "${PROJECT_DIR}\assets\MyMusicServer.ico"
!define UNINSTALLER_FILENAME "Uninstall MyMusicServer.exe"
!define INSTALL_REGISTRY_KEY "Software\MyMusicServer"
!define UNINSTALL_REGISTRY_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\MyMusicServer"
!define SETUP_FILENAME "MyMusicServer-Setup-${APP_VERSION}.exe"

Name "${APP_NAME}"
Caption "${APP_NAME} Setup"
OutFile "${PROJECT_DIR}\dist\${SETUP_FILENAME}"
BrandingText "${APP_NAME} ${APP_VERSION}"
ShowInstDetails nevershow
ShowUninstDetails nevershow
InstallDir "$LOCALAPPDATA\Programs\${APP_FILENAME}"

VIProductVersion "${APP_VERSION}.0"
VIAddVersionKey /LANG=1033 "ProductName" "${APP_NAME}"
VIAddVersionKey /LANG=1033 "FileDescription" "${APP_NAME} Setup"
VIAddVersionKey /LANG=1033 "CompanyName" "${APP_PUBLISHER}"
VIAddVersionKey /LANG=1033 "LegalCopyright" "${APP_PUBLISHER}"
VIAddVersionKey /LANG=1033 "FileVersion" "${APP_VERSION}.0"
VIAddVersionKey /LANG=1033 "ProductVersion" "${APP_VERSION}"

!define MUI_ICON "${APP_ICON}"
!define MUI_UNICON "${APP_ICON}"
!define MUI_WELCOMEFINISHPAGE_BITMAP "${NSISDIR}\Contrib\Graphics\Wizard\nsis3-metro.bmp"
!define MUI_UNWELCOMEFINISHPAGE_BITMAP "${NSISDIR}\Contrib\Graphics\Wizard\nsis3-metro.bmp"
!define MUI_ABORTWARNING

Var installMode
Var hasPerUserInstallation
Var hasPerMachineInstallation
Var perUserInstallationFolder
Var perMachineInstallationFolder
Var customInstallDir
Var uninstallFlags
Var username

Var MultiUser.InstallModePage
Var MultiUser.InstallModePage.AllUsers
Var MultiUser.InstallModePage.CurrentUser
Var RadioButtonLabel1

; ---------------------------------------------------------------------------
; Installer pages
; ---------------------------------------------------------------------------

Page custom InstallModePageCreate InstallModePageLeave

!define MUI_PAGE_CUSTOMFUNCTION_LEAVE DirectoryLeave
!insertmacro MUI_PAGE_DIRECTORY

!define MUI_PAGE_CUSTOMFUNCTION_PRE InstFilesPre
!insertmacro MUI_PAGE_INSTFILES

!define MUI_FINISHPAGE_RUN
!define MUI_FINISHPAGE_RUN_FUNCTION "StartApp"
!insertmacro MUI_PAGE_FINISH

; ---------------------------------------------------------------------------
; Uninstaller pages
; ---------------------------------------------------------------------------

!insertmacro MUI_UNPAGE_WELCOME
UninstPage custom un.InstallModePageCreate un.InstallModePageLeave
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_UNPAGE_FINISH

!insertmacro MUI_LANGUAGE "English"

; ---------------------------------------------------------------------------
; Installer initialization and mode helpers
; ---------------------------------------------------------------------------

Function .onInit
  ${If} ${RunningX64}
    SetRegView 64
  ${EndIf}

  ; NSIS already put a /D=... override into $INSTDIR. Remember it so the mode
  ; helpers don't replace it with the default folder for the chosen mode.
  StrCpy $customInstallDir ""
  StrCpy $0 "$LOCALAPPDATA\Programs\${APP_FILENAME}"
  ${If} $INSTDIR != $0
    StrCpy $customInstallDir $INSTDIR
  ${EndIf}

  StrCpy $hasPerUserInstallation "0"
  StrCpy $hasPerMachineInstallation "0"
  StrCpy $perUserInstallationFolder ""
  StrCpy $perMachineInstallationFolder ""

  ReadRegStr $perUserInstallationFolder HKCU "${INSTALL_REGISTRY_KEY}" "InstallLocation"
  ${If} $perUserInstallationFolder == ""
    ReadRegStr $0 HKCU "${INSTALL_REGISTRY_KEY}" "InstallDir"
    ${If} $0 != ""
      StrCpy $perUserInstallationFolder $0
    ${EndIf}
  ${EndIf}
  ${If} $perUserInstallationFolder != ""
    StrCpy $hasPerUserInstallation "1"
  ${EndIf}

  ReadRegStr $perMachineInstallationFolder HKLM "${INSTALL_REGISTRY_KEY}" "InstallLocation"
  ${If} $perMachineInstallationFolder == ""
    ReadRegStr $0 HKLM "${INSTALL_REGISTRY_KEY}" "InstallDir"
    ${If} $0 != ""
      StrCpy $perMachineInstallationFolder $0
    ${EndIf}
  ${EndIf}
  ${If} $perMachineInstallationFolder != ""
    StrCpy $hasPerMachineInstallation "1"
  ${EndIf}

  ${GetParameters} $R0
  ClearErrors
  ${GetOptions} $R0 "/allusers" $R1
  ${IfNot} ${Errors}
    StrCpy $hasPerMachineInstallation "1"
    StrCpy $hasPerUserInstallation "0"
  ${EndIf}
  ClearErrors
  ${GetOptions} $R0 "/currentuser" $R1
  ${IfNot} ${Errors}
    StrCpy $hasPerUserInstallation "1"
    StrCpy $hasPerMachineInstallation "0"
  ${EndIf}

  ${If} $hasPerMachineInstallation == "1"
  ${AndIf} $hasPerUserInstallation == "0"
    StrCpy $installMode "all"
  ${Else}
    StrCpy $installMode "CurrentUser"
  ${EndIf}

  Call ApplyInstallMode
FunctionEnd

Function ApplyInstallMode
  ${If} $installMode == "all"
    SetShellVarContext all
    StrCpy $uninstallFlags "/allusers"
    ${If} $perMachineInstallationFolder != ""
      StrCpy $INSTDIR $perMachineInstallationFolder
    ${Else}
      ${If} ${RunningX64}
        StrCpy $INSTDIR "$PROGRAMFILES64\${APP_FILENAME}"
      ${Else}
        StrCpy $INSTDIR "$PROGRAMFILES\${APP_FILENAME}"
      ${EndIf}
    ${EndIf}
  ${Else}
    SetShellVarContext current
    StrCpy $uninstallFlags "/currentuser"
    ${If} $perUserInstallationFolder != ""
      StrCpy $INSTDIR $perUserInstallationFolder
    ${Else}
      StrCpy $INSTDIR "$LOCALAPPDATA\Programs\${APP_FILENAME}"
    ${EndIf}
  ${EndIf}
  ${If} $customInstallDir != ""
    StrCpy $INSTDIR $customInstallDir
  ${EndIf}
FunctionEnd

Function InstallModePageCreate
  ; Elevated inner instance of the UAC relaunch: skip the choice page and go
  ; straight to the install location with "all users" selected.
  ${If} ${UAC_IsInnerInstance}
  ${AndIf} ${UAC_IsAdmin}
    StrCpy $installMode "all"
    Call ApplyInstallMode
    Abort
  ${EndIf}

  ReadEnvStr $username "USERNAME"
  ${If} $username == ""
    StrCpy $username "me"
  ${EndIf}

  !insertmacro MUI_HEADER_TEXT "Choose Installation Options" "Who should this application be installed for?"

  nsDialogs::Create 1018
  Pop $MultiUser.InstallModePage
  ${If} $MultiUser.InstallModePage == error
    Abort
  ${EndIf}

  ${NSD_CreateLabel} 0u 0u 300u 20u "Please select whether you wish to make this software available to all users or just yourself"
  Pop $0
  ${NSD_CreateRadioButton} 10u 30u 280u 20u "Anyone who uses this computer (&all users)"
  Pop $MultiUser.InstallModePage.AllUsers
  ${NSD_CreateRadioButton} 10u 50u 280u 20u "Only for &me ($username)"
  Pop $MultiUser.InstallModePage.CurrentUser
  nsDialogs::SetUserData $MultiUser.InstallModePage.AllUsers 1
  nsDialogs::SetUserData $MultiUser.InstallModePage.CurrentUser 0
  ${NSD_OnClick} $MultiUser.InstallModePage.CurrentUser InstModeChange
  ${NSD_OnClick} $MultiUser.InstallModePage.AllUsers InstModeChange
  ${NSD_CreateLabel} 0u 110u 280u 50u ""
  Pop $RadioButtonLabel1

  ${If} $installMode == "all"
    SendMessage $MultiUser.InstallModePage.AllUsers ${BM_SETCHECK} ${BST_CHECKED} 0
    SendMessage $MultiUser.InstallModePage.AllUsers ${BM_CLICK} 0 0
  ${Else}
    SendMessage $MultiUser.InstallModePage.CurrentUser ${BM_SETCHECK} ${BST_CHECKED} 0
    SendMessage $MultiUser.InstallModePage.CurrentUser ${BM_CLICK} 0 0
  ${EndIf}

  nsDialogs::Show
FunctionEnd

Function InstallModePageLeave
  SendMessage $MultiUser.InstallModePage.AllUsers ${BM_GETCHECK} 0 0 $0
  ${If} $0 == ${BST_CHECKED}
    ${IfNot} ${UAC_IsAdmin}
      ShowWindow $HWNDPARENT ${SW_HIDE}
      !insertmacro UAC_RunElevated
      ${Switch} $0
        ${Case} 0
          ${If} $1 == 1
            ; Elevated child is now showing the installer; the UAC plugin keeps
            ; this process alive (hidden) so it can launch the app unelevated.
            Quit
          ${EndIf}
          ${If} $1 == 3
          ${OrIf} $2 == 0x666666
            MessageBox mb_IconStop|mb_TopMost|mb_SetForeground "You need to login with an account that is a member of the admin group to continue..."
          ${EndIf}
          ${Break}
        ${Case} 1223
          ; User cancelled the UAC prompt: stay on this page.
          ${Break}
        ${Case} 1062
          MessageBox mb_IconStop|mb_TopMost|mb_SetForeground "Logon service not running, aborting!"
          ${Break}
        ${Default}
          MessageBox mb_IconStop|mb_TopMost|mb_SetForeground "Unable to elevate, error $0"
          ${Break}
      ${EndSwitch}
      ShowWindow $HWNDPARENT ${SW_SHOW}
      BringToFront
      Abort
    ${Else}
      StrCpy $installMode "all"
      Call ApplyInstallMode
    ${EndIf}
  ${Else}
    StrCpy $installMode "CurrentUser"
    Call ApplyInstallMode
  ${EndIf}
FunctionEnd

Function InstModeChange
  Pop $1
  nsDialogs::GetUserData $1
  Pop $1
  GetDlgItem $0 $HWNDPARENT 1
  ${If} $1 == "0"
    ${If} $hasPerUserInstallation == "1"
      StrCpy $7 "There is already a per-user installation.($perUserInstallationFolder)$\r$\nWill reinstall/upgrade."
    ${Else}
      StrCpy $7 "Fresh install for current user only."
    ${EndIf}
    SendMessage $0 ${BCM_SETSHIELD} 0 0
  ${Else}
    ${If} $hasPerMachineInstallation == "1"
      StrCpy $7 "There is already a per-machine installation.($perMachineInstallationFolder)$\r$\nWill reinstall/upgrade."
    ${Else}
      StrCpy $7 "Fresh install for all users. (will prompt for admin credentials)"
    ${EndIf}
    ${IfNot} ${UAC_IsAdmin}
      SendMessage $0 ${BCM_SETSHIELD} 0 1
    ${Else}
      SendMessage $0 ${BCM_SETSHIELD} 0 0
    ${EndIf}
  ${EndIf}
  SendMessage $RadioButtonLabel1 ${WM_SETTEXT} 0 "STR:$7"
FunctionEnd

Function DirectoryLeave
  ; Strip a trailing backslash (except from a drive root like "C:\").
  StrCpy $0 $INSTDIR 1 -1
  StrLen $1 $INSTDIR
  ${If} $0 == "\"
  ${AndIf} $1 > 3
    StrCpy $INSTDIR $INSTDIR -1
  ${EndIf}
FunctionEnd

Function InstFilesPre
  ; Match electron-builder: always install into a MyMusicServer sub-folder
  ; unless the chosen path already ends with it.
  StrLen $0 "${APP_FILENAME}"
  StrLen $1 $INSTDIR
  ${If} $1 >= $0
    IntOp $2 $1 - $0
    StrCpy $3 $INSTDIR "" $2
  ${Else}
    StrCpy $3 ""
  ${EndIf}
  ${If} $3 != "${APP_FILENAME}"
    StrCpy $INSTDIR "$INSTDIR\${APP_FILENAME}"
  ${EndIf}
FunctionEnd

Function StartApp
  ; Finish page "Run MyMusicServer". When the installer was elevated for an
  ; all-users install, launch through the UAC helper so the app is not elevated.
  ${If} ${UAC_IsAdmin}
    !insertmacro UAC_AsUser_ExecShell "open" "$INSTDIR\${APP_EXE}" "" "$INSTDIR" SW_SHOWNORMAL
  ${Else}
    ExecShell "open" "$INSTDIR\${APP_EXE}" "" SW_SHOWNORMAL
  ${EndIf}
FunctionEnd

; ---------------------------------------------------------------------------
; Install
; ---------------------------------------------------------------------------

Section "Install"
  ${If} $installMode == "all"
    SetShellVarContext all
    StrCpy $uninstallFlags "/allusers"
  ${Else}
    SetShellVarContext current
    StrCpy $uninstallFlags "/currentuser"
  ${EndIf}

  SetOutPath "$INSTDIR"

  ; Remove the shortcut layout left by the earlier installer. MyPlayer-style
  ; installs keep one shortcut directly under Programs and none on the desktop.
  Delete "$SMPROGRAMS\${APP_NAME}\${APP_NAME}.lnk"
  Delete "$SMPROGRAMS\${APP_NAME}\Uninstall ${APP_NAME}.lnk"
  RMDir "$SMPROGRAMS\${APP_NAME}"
  Delete "$DESKTOP\${APP_NAME}.lnk"

  File "${PROJECT_DIR}\dist\${APP_EXE}"
  File "/oname=uninstallerIcon.ico" "${APP_ICON}"
  Delete "$INSTDIR\Uninstall.exe"
  WriteUninstaller "$INSTDIR\${UNINSTALLER_FILENAME}"

  WriteRegStr SHELL_CONTEXT "${INSTALL_REGISTRY_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr SHELL_CONTEXT "${INSTALL_REGISTRY_KEY}" "KeepShortcuts" "true"
  WriteRegStr SHELL_CONTEXT "${INSTALL_REGISTRY_KEY}" "ShortcutName" "${APP_NAME}"
  DeleteRegValue SHELL_CONTEXT "${INSTALL_REGISTRY_KEY}" "InstallDir"

  WriteRegStr SHELL_CONTEXT "${UNINSTALL_REGISTRY_KEY}" "DisplayName" "${APP_NAME} ${APP_VERSION}"
  WriteRegStr SHELL_CONTEXT "${UNINSTALL_REGISTRY_KEY}" "DisplayVersion" "${APP_VERSION}"
  WriteRegStr SHELL_CONTEXT "${UNINSTALL_REGISTRY_KEY}" "Publisher" "${APP_PUBLISHER}"
  WriteRegStr SHELL_CONTEXT "${UNINSTALL_REGISTRY_KEY}" "Comments" "${APP_DESCRIPTION}"
  WriteRegStr SHELL_CONTEXT "${UNINSTALL_REGISTRY_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr SHELL_CONTEXT "${UNINSTALL_REGISTRY_KEY}" "DisplayIcon" "$INSTDIR\uninstallerIcon.ico"
  WriteRegStr SHELL_CONTEXT "${UNINSTALL_REGISTRY_KEY}" "UninstallString" '"$INSTDIR\${UNINSTALLER_FILENAME}" $uninstallFlags'
  WriteRegStr SHELL_CONTEXT "${UNINSTALL_REGISTRY_KEY}" "QuietUninstallString" '"$INSTDIR\${UNINSTALLER_FILENAME}" $uninstallFlags /S'
  WriteRegDWORD SHELL_CONTEXT "${UNINSTALL_REGISTRY_KEY}" "NoModify" 1
  WriteRegDWORD SHELL_CONTEXT "${UNINSTALL_REGISTRY_KEY}" "NoRepair" 1

  ${GetSize} "$INSTDIR" "/S=0K" $0 $1 $2
  IntFmt $0 "0x%08X" $0
  WriteRegDWORD SHELL_CONTEXT "${UNINSTALL_REGISTRY_KEY}" "EstimatedSize" "$0"

  CreateShortcut "$SMPROGRAMS\${APP_NAME}.lnk" "$INSTDIR\${APP_EXE}" "" "$INSTDIR\${APP_EXE}" 0

  System::Call 'shell32::SHChangeNotify(i 0x08000000, i 0, i 0, i 0)'
SectionEnd

; ---------------------------------------------------------------------------
; Uninstaller initialization and mode helpers
; ---------------------------------------------------------------------------

Function un.onInit
  ${If} ${RunningX64}
    SetRegView 64
  ${EndIf}

  StrCpy $hasPerUserInstallation "0"
  StrCpy $hasPerMachineInstallation "0"
  StrCpy $perUserInstallationFolder ""
  StrCpy $perMachineInstallationFolder ""

  ReadRegStr $perUserInstallationFolder HKCU "${INSTALL_REGISTRY_KEY}" "InstallLocation"
  ${If} $perUserInstallationFolder == ""
    ReadRegStr $0 HKCU "${INSTALL_REGISTRY_KEY}" "InstallDir"
    ${If} $0 != ""
      StrCpy $perUserInstallationFolder $0
    ${EndIf}
  ${EndIf}
  ${If} $perUserInstallationFolder != ""
    StrCpy $hasPerUserInstallation "1"
  ${EndIf}

  ReadRegStr $perMachineInstallationFolder HKLM "${INSTALL_REGISTRY_KEY}" "InstallLocation"
  ${If} $perMachineInstallationFolder == ""
    ReadRegStr $0 HKLM "${INSTALL_REGISTRY_KEY}" "InstallDir"
    ${If} $0 != ""
      StrCpy $perMachineInstallationFolder $0
    ${EndIf}
  ${EndIf}
  ${If} $perMachineInstallationFolder != ""
    StrCpy $hasPerMachineInstallation "1"
  ${EndIf}

  ${GetParameters} $R0
  ClearErrors
  ${GetOptions} $R0 "/allusers" $R1
  ${IfNot} ${Errors}
    StrCpy $hasPerMachineInstallation "1"
    StrCpy $hasPerUserInstallation "0"
  ${EndIf}
  ClearErrors
  ${GetOptions} $R0 "/currentuser" $R1
  ${IfNot} ${Errors}
    StrCpy $hasPerUserInstallation "1"
    StrCpy $hasPerMachineInstallation "0"
  ${EndIf}

  ; Default shell context (also covers silent uninstalls, where pages don't run).
  ${If} $hasPerMachineInstallation == "1"
  ${AndIf} $hasPerUserInstallation == "0"
    StrCpy $installMode "all"
    SetShellVarContext all
  ${Else}
    StrCpy $installMode "CurrentUser"
    SetShellVarContext current
  ${EndIf}
FunctionEnd

Function un.InstallModePageCreate
  ${If} ${UAC_IsInnerInstance}
  ${AndIf} ${UAC_IsAdmin}
    StrCpy $installMode "all"
    SetShellVarContext all
    Abort
  ${EndIf}

  ; Only one installation exists: skip the page (as electron-builder does).
  ${If} $hasPerUserInstallation == "1"
  ${AndIf} $hasPerMachineInstallation == "0"
    StrCpy $installMode "CurrentUser"
    SetShellVarContext current
    Abort
  ${ElseIf} $hasPerUserInstallation == "0"
  ${AndIf} $hasPerMachineInstallation == "1"
    ${IfNot} ${UAC_IsAdmin}
      ShowWindow $HWNDPARENT ${SW_HIDE}
      !insertmacro UAC_RunElevated
      Quit
    ${EndIf}
    StrCpy $installMode "all"
    SetShellVarContext all
    Abort
  ${EndIf}

  ReadEnvStr $username "USERNAME"
  ${If} $username == ""
    StrCpy $username "me"
  ${EndIf}

  !insertmacro MUI_HEADER_TEXT "Choose Uninstallation Options" "Which installation should be removed?"

  nsDialogs::Create 1018
  Pop $MultiUser.InstallModePage
  ${If} $MultiUser.InstallModePage == error
    Abort
  ${EndIf}

  ${NSD_CreateLabel} 0u 0u 300u 30u "This software is installed both per-machine (all users) and per-user.$\r$\nWhich installation you wish to remove?"
  Pop $0
  ${NSD_CreateRadioButton} 10u 34u 280u 20u "Anyone who uses this computer (&all users)"
  Pop $MultiUser.InstallModePage.AllUsers
  ${NSD_CreateRadioButton} 10u 54u 280u 20u "Only for &me ($username)"
  Pop $MultiUser.InstallModePage.CurrentUser
  nsDialogs::SetUserData $MultiUser.InstallModePage.AllUsers 1
  nsDialogs::SetUserData $MultiUser.InstallModePage.CurrentUser 0
  ${NSD_OnClick} $MultiUser.InstallModePage.CurrentUser un.InstModeChange
  ${NSD_OnClick} $MultiUser.InstallModePage.AllUsers un.InstModeChange
  ${NSD_CreateLabel} 0u 110u 280u 50u ""
  Pop $RadioButtonLabel1

  ${If} $installMode == "all"
    SendMessage $MultiUser.InstallModePage.AllUsers ${BM_SETCHECK} ${BST_CHECKED} 0
    SendMessage $MultiUser.InstallModePage.AllUsers ${BM_CLICK} 0 0
  ${Else}
    SendMessage $MultiUser.InstallModePage.CurrentUser ${BM_SETCHECK} ${BST_CHECKED} 0
    SendMessage $MultiUser.InstallModePage.CurrentUser ${BM_CLICK} 0 0
  ${EndIf}

  nsDialogs::Show
FunctionEnd

Function un.InstallModePageLeave
  SendMessage $MultiUser.InstallModePage.AllUsers ${BM_GETCHECK} 0 0 $0
  ${If} $0 == ${BST_CHECKED}
    ${IfNot} ${UAC_IsAdmin}
      ShowWindow $HWNDPARENT ${SW_HIDE}
      !insertmacro UAC_RunElevated
      ${Switch} $0
        ${Case} 0
          ${If} $1 == 1
            Quit
          ${EndIf}
          ${If} $1 == 3
          ${OrIf} $2 == 0x666666
            MessageBox mb_IconStop|mb_TopMost|mb_SetForeground "You need to login with an account that is a member of the admin group to continue..."
          ${EndIf}
          ${Break}
        ${Case} 1223
          ${Break}
        ${Case} 1062
          MessageBox mb_IconStop|mb_TopMost|mb_SetForeground "Logon service not running, aborting!"
          ${Break}
        ${Default}
          MessageBox mb_IconStop|mb_TopMost|mb_SetForeground "Unable to elevate, error $0"
          ${Break}
      ${EndSwitch}
      ShowWindow $HWNDPARENT ${SW_SHOW}
      BringToFront
      Abort
    ${Else}
      StrCpy $installMode "all"
      SetShellVarContext all
    ${EndIf}
  ${Else}
    StrCpy $installMode "CurrentUser"
    SetShellVarContext current
  ${EndIf}
FunctionEnd

Function un.InstModeChange
  Pop $1
  nsDialogs::GetUserData $1
  Pop $1
  GetDlgItem $0 $HWNDPARENT 1
  ${If} $1 == "0"
    StrCpy $7 "There is a per-user installation.($perUserInstallationFolder)$\r$\nWill uninstall."
    SendMessage $0 ${BCM_SETSHIELD} 0 0
  ${Else}
    StrCpy $7 "There is a per-machine installation.($perMachineInstallationFolder)$\r$\nWill uninstall."
    ${IfNot} ${UAC_IsAdmin}
      SendMessage $0 ${BCM_SETSHIELD} 0 1
    ${Else}
      SendMessage $0 ${BCM_SETSHIELD} 0 0
    ${EndIf}
  ${EndIf}
  SendMessage $RadioButtonLabel1 ${WM_SETTEXT} 0 "STR:$7"
FunctionEnd

; ---------------------------------------------------------------------------
; Uninstall
; ---------------------------------------------------------------------------

Section "Uninstall"
  ${If} $installMode == "all"
    SetShellVarContext all
  ${Else}
    SetShellVarContext current
  ${EndIf}

  SetOutPath "$TEMP"
  RMDir /r "$INSTDIR"

  Delete "$SMPROGRAMS\${APP_NAME}.lnk"
  Delete "$SMPROGRAMS\${APP_NAME}\${APP_NAME}.lnk"
  Delete "$SMPROGRAMS\${APP_NAME}\Uninstall ${APP_NAME}.lnk"
  RMDir "$SMPROGRAMS\${APP_NAME}"
  Delete "$DESKTOP\${APP_NAME}.lnk"

  DeleteRegKey SHELL_CONTEXT "${UNINSTALL_REGISTRY_KEY}"
  DeleteRegKey SHELL_CONTEXT "${INSTALL_REGISTRY_KEY}"

  System::Call 'shell32::SHChangeNotify(i 0x08000000, i 0, i 0, i 0)'
SectionEnd
