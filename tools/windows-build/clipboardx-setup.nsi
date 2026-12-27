Unicode True
!include "LogicLib.nsh"
!include "FileFunc.nsh"
!include "MUI2.nsh"

Name "ClipboardX"
OutFile "${SETUP_OUTPUT}"
InstallDir "$LOCALAPPDATA\Programs\ClipboardX"
!ifndef ISOLATED_SETUP
  InstallDirRegKey HKCU "Software\ClipboardX" "InstallDir"
!endif
RequestExecutionLevel user
SetCompressor /SOLID lzma

!define MUI_ICON "${SETUP_ICON}"
!define MUI_UNICON "${SETUP_ICON}"
!define MUI_ABORTWARNING
!define MUI_FINISHPAGE_RUN "$INSTDIR\ClipboardX.exe"
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "SimpChinese"
!insertmacro MUI_LANGUAGE "English"

!ifndef SETUP_MUTEX
  !define SETUP_MUTEX "Global\ClipboardXSetupTransaction"
!endif

Var SetupMutex
Var Legacy

!macro StartSetup
  ; Keep this handle for the entire process, including registration and shortcuts.
  System::Call 'kernel32::SetLastError(i 0)'
  System::Call 'kernel32::CreateMutexW(p 0, i 0, w "${SETUP_MUTEX}") p .r0 ?e'
  Pop $1
  ${If} $0 == 0
  ${OrIf} $1 == 183
    SetErrorLevel 1
    IfSilent +2
    MessageBox MB_OK|MB_ICONSTOP "Another ClipboardX setup is running or the setup lock is unavailable."
    Quit
  ${EndIf}
  StrCpy $SetupMutex $0
  SetShellVarContext current
!macroend

!macro StopOnError
  ${If} $0 != "0"
    SetErrorLevel 1
    IfSilent +2
    MessageBox MB_OK|MB_ICONSTOP "ClipboardX setup did not complete. Close ClipboardX and any active update, then retry."
    Quit
  ${EndIf}
!macroend

Var DesktopLink
Var MenuLink

!macro SetupShortcutPaths
  !ifdef ISOLATED_SETUP
    ReadEnvStr $3 "CBX_SETUP_SHORTCUT_ROOT"
    StrCpy $DesktopLink ""
    StrCpy $MenuLink ""
    ${If} $3 != ""
      StrCpy $DesktopLink "$3\Desktop\ClipboardX.lnk"
      StrCpy $MenuLink "$3\Programs\ClipboardX\ClipboardX.lnk"
    ${EndIf}
  !else
    StrCpy $DesktopLink "$DESKTOP\ClipboardX.lnk"
    StrCpy $MenuLink "$SMPROGRAMS\ClipboardX\ClipboardX.lnk"
  !endif
!macroend

!macro CreateOwnedLink LINK
  ${If} ${FileExists} "${LINK}"
    DetailPrint "Keeping existing shortcut: ${LINK}"
  ${Else}
    CreateShortCut "${LINK}" "$INSTDIR\ClipboardX.exe"
  ${EndIf}
!macroend

!macro RemoveOwnedLink LINK
  ${If} ${FileExists} "${LINK}"
    ; Inspect the file-system path without following the shortcut or resolving a moved target.
    StrCpy $5 ""
    System::Call 'ole32::CoInitializeEx(p 0, i 2) i .r6'
    ${If} $6 >= 0
      System::Call 'ole32::CoCreateInstance(g "{00021401-0000-0000-C000-000000000046}", p 0, i 1, g "{000214F9-0000-0000-C000-000000000046}", *p .r7) i .r0'
      ${If} $0 == 0
        System::Call '$7->0(g "{0000010B-0000-0000-C000-000000000046}", *p .r8) i .r0'
        ${If} $0 == 0
          System::Call '$8->5(w "${LINK}", i 0) i .r0'
          ${If} $0 == 0
            System::Call '$7->3(w .r5, i ${NSIS_MAX_STRLEN}, p 0, i 4) i .r0'
            ${If} $0 != 0
              StrCpy $5 ""
            ${EndIf}
          ${EndIf}
          System::Call '$8->2()'
        ${EndIf}
        System::Call '$7->2()'
      ${EndIf}
      System::Call 'ole32::CoUninitialize()'
    ${EndIf}
    ${If} $5 != ""
      GetFullPathName $5 "$5"
      GetFullPathName $9 "$INSTDIR\ClipboardX.exe"
      ${If} $5 == $9
        ClearErrors
        Delete "${LINK}"
        !insertmacro CheckMetadata
      ${EndIf}
    ${EndIf}
  ${EndIf}
  ClearErrors
!macroend

!macro CheckMetadata
  ${If} ${Errors}
    SetErrorLevel 1
    IfSilent +2
    MessageBox MB_OK|MB_ICONSTOP "ClipboardX setup could not finish updating its shortcuts or registration. Retry to finish."
    Quit
  ${EndIf}
!macroend

Function .onInit
  !insertmacro StartSetup
FunctionEnd

Function un.onInit
  !insertmacro StartSetup
FunctionEnd

Section "ClipboardX"
  StrCpy $Legacy "managed"
  !ifndef ISOLATED_SETUP
    ClearErrors
    ReadRegStr $1 HKCU "Software\ClipboardX" "InstallDir"
    ${IfNot} ${Errors}
    ${AndIf} $1 != ""
      GetFullPathName $1 "$1"
      GetFullPathName $2 "$INSTDIR"
      ${If} $1 == $2
        StrCpy $Legacy "legacy"
      ${EndIf}
    ${EndIf}
  !endif

  InitPluginsDir
  SetOutPath "$PLUGINSDIR"
  ClearErrors
  File /oname=clipboardx-setup-worker.exe "${SETUP_WORKER}"
  File /oname=ClipboardX.exe "${SETUP_PAYLOAD}"
  WriteUninstaller "$PLUGINSDIR\Uninstall.exe"
  ${If} ${Errors}
    StrCpy $0 1
    !insertmacro StopOnError
  ${EndIf}
  nsExec::ExecToLog '"$PLUGINSDIR\clipboardx-setup-worker.exe" install "$INSTDIR" "$PLUGINSDIR\ClipboardX.exe" "${SETUP_PAYLOAD_SHA}" "$PLUGINSDIR\Uninstall.exe" "$Legacy"'
  Pop $0
  !insertmacro StopOnError

  !insertmacro SetupShortcutPaths
  ClearErrors
  ${If} $MenuLink != ""
    ${GetParent} "$MenuLink" $3
    CreateDirectory "$3"
    SetOutPath "$INSTDIR"
    !insertmacro CreateOwnedLink "$MenuLink"
    !insertmacro CreateOwnedLink "$DesktopLink"
    !insertmacro CheckMetadata
  ${EndIf}

  !ifndef ISOLATED_SETUP
    ClearErrors
    WriteRegStr HKCU "Software\ClipboardX" "InstallDir" "$INSTDIR"
    WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\ClipboardX" "DisplayName" "ClipboardX"
    WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\ClipboardX" "DisplayVersion" "${SETUP_VERSION}"
    WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\ClipboardX" "Publisher" "ClipboardX Contributors"
    WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\ClipboardX" "DisplayIcon" "$INSTDIR\ClipboardX.exe,0"
    WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\ClipboardX" "InstallLocation" "$INSTDIR"
    WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\ClipboardX" "UninstallString" '"$INSTDIR\Uninstall.exe"'
    WriteRegDWORD HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\ClipboardX" "NoModify" 1
    WriteRegDWORD HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\ClipboardX" "NoRepair" 1
    !insertmacro CheckMetadata
  !endif
SectionEnd

Section "Uninstall"
  InitPluginsDir
  SetOutPath "$PLUGINSDIR"
  File /oname=clipboardx-setup-worker.exe "${SETUP_WORKER}"
  nsExec::ExecToLog '"$PLUGINSDIR\clipboardx-setup-worker.exe" uninstall "$INSTDIR"'
  Pop $0
  !insertmacro StopOnError

  !insertmacro SetupShortcutPaths
  ClearErrors
  ${If} $MenuLink != ""
    !insertmacro RemoveOwnedLink "$MenuLink"
    !insertmacro RemoveOwnedLink "$DesktopLink"
    !insertmacro CheckMetadata
  ${EndIf}
  !ifndef ISOLATED_SETUP
    ClearErrors
    ReadRegStr $1 HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\ClipboardX" "UninstallString"
    ${IfNot} ${Errors}
    ${AndIf} $1 == '"$INSTDIR\Uninstall.exe"'
      DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\ClipboardX"
      !insertmacro CheckMetadata
    ${EndIf}
    ClearErrors
    ReadRegStr $1 HKCU "Software\ClipboardX" "InstallDir"
    ${IfNot} ${Errors}
    ${AndIf} $1 == "$INSTDIR"
      DeleteRegValue HKCU "Software\ClipboardX" "InstallDir"
      !insertmacro CheckMetadata
    ${EndIf}
    ClearErrors
    ReadRegStr $1 HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "ClipboardX"
    ${IfNot} ${Errors}
      ${If} $1 == '"$INSTDIR\ClipboardX.exe" --minimized'
      ${OrIf} $1 == '"$INSTDIR\ClipboardX.exe"'
      ${OrIf} $1 == "$INSTDIR\ClipboardX.exe --minimized"
      ${OrIf} $1 == "$INSTDIR\ClipboardX.exe"
        DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "ClipboardX"
        !insertmacro CheckMetadata
      ${EndIf}
    ${EndIf}
  !endif
  ClearErrors
  Delete "$INSTDIR\Uninstall.exe"
  !insertmacro CheckMetadata
SectionEnd
