; What the installer and the uninstaller do besides Tauri's own steps.

; The owner wanted the data gone too.
Var DataDeleted

; The program's name: outside macros ${MAINBINARYNAME} isn't defined yet where this is read. It
; would stay as it is written, with no more than a warning.
!pragma warning error 6000
!define DBC_EXE "db-client.exe"
Var OldSearch
Var OldName
Var OldEnd

; Deletes the copies of $INSTDIR\FILE that updates put aside (DbcTakeName): `FILE.dbcubby-old-` with
; eight hexadecimal digits and nothing else, as src/update/win.rs does. DBCubby is in the name so
; that no file of the owner's looks like one (`db-client.exe.old-20261221`, a date, has eight digits
; too). A pattern can't say all that: `*` takes `db-client.exe.dbcubby-old-mine`, and `????????` does
; too, as a `?` at the end of a name also stands for nothing. HELD: a macro for one that is in use.
!macro DBC_DELETE_ASIDE FILE HELD
  FindFirst $OldSearch $OldName "$INSTDIR\${FILE}.dbcubby-old-*"
  ${DoWhile} $OldName != ""
    ; The last eight, read as a number and written again: the same only if all are digits.
    StrCpy $OldEnd $OldName "" -8
    IntOp $OldEnd "0x$OldEnd" + 0
    IntFmt $OldEnd "%08x" $OldEnd
    ${If} $OldName == "${FILE}.dbcubby-old-$OldEnd"
      ClearErrors
      Delete "$INSTDIR\$OldName"
      ${If} ${Errors}
        !insertmacro ${HELD} "$INSTDIR\$OldName"
      ${EndIf}
    ${EndIf}
    FindNext $OldSearch $OldName
  ${Loop}
  FindClose $OldSearch
  ClearErrors
!macroend

; The app deletes it when it starts, or the owner with the folder.
!macro DBC_LEAVE_IT PROGRAM
!macroend

; An AI tool still runs it: Tauri's box, which can close it.
!macro DBC_CLOSE_IT PROGRAM
  !insertmacro CheckIfAppIsRunning "${PROGRAM}" "${PRODUCTNAME}"
!macroend

; ---- Installing over an older version, and updates from inside the app (1.18.0) ----
;
; Tauri's own steps write the new program over the old one, after closing whatever runs it, and
; for an older version first offer to run its uninstaller, whose window has a box for deleting
; the data. Here instead:
; - An older version is never uninstalled first: the two pages in between are left out.
; - The new files are written next to the old ones and then take their names. A program that runs
;   (an AI tool's `--mcp`) can be renamed, not overwritten: it goes on under another name and is
;   deleted by the app later. Nothing is closed for it.
; - Only the app itself has to be closed, and its owner does that: Setup asks until it is.
; - When that doesn't work the old version is as it was, and opened again if the app started this.
; scripts/windows-package.sh checks that what this relies on is still in Tauri's template.

; The older version found; empty: none, or it is this one or newer.
Var Older
Var WelcomeText
; "app": started by DBCubby itself (/WAITFOR=<its process>). "over": an older version is here.
Var Mode
Var AppProcess
; Why it wasn't installed, for the app: open, held, write, stopped (src/update/win.rs).
Var Why
Var Attempts
; The loader has its name already.
Var LoaderIn
; Ends the names of the files put aside.
Var Aside

!define DBC_LOADER "WebView2Loader.dll"
!define MUI_CUSTOMFUNCTION_GUIINIT DbcGuiInit
!define MUI_WELCOMEPAGE_TEXT "$WelcomeText"
!define MUI_PAGE_CUSTOMFUNCTION_SHOW DbcWelcomeShow
!define MUI_PAGE_CUSTOMFUNCTION_LEAVE DbcWelcomeLeave

; Tauri's check that nobody uses the program, right before its files are written, is left out of
; Setup by giving it no session to ask with; uninstalling keeps it. It closes AI tools, and stops
; Setup because of system services that merely have the file open (a virus scanner; on Arm the
; cache of the x64 emulation): "no permission to close it".
!macroundef RestartManager_StartSession
!macro RestartManager_StartSession outvarhandle
  !ifdef __UNINSTALL__
    ; As in NSIS (Include/Win/RestartManager.nsh).
    System::Call 'RSTRTMGR::RmStartSession(*i-1s, i0, w)i.s'
    Pop ${outvarhandle}
    ${If} ${outvarhandle} <> 0
    ${OrIf} ${outvarhandle} == error
      Pop ${outvarhandle}
      Push ""
    ${EndIf}
    Pop ${outvarhandle}
  !else
    StrCpy ${outvarhandle} ""
  !endif
!macroend

; The uninstaller's first page without the box for the data when a Setup runs it (`_?=`: from
; its own folder), to go back to an older version for example. Its own confirmation function
; still reads the box, which stays empty.
!macroundef MUI_UNPAGE_CONFIRM
!macro MUI_UNPAGE_CONFIRM
  Function un.DbcConfirmShow
    Call un.ConfirmShow
    ${If} $EXEDIR == $INSTDIR
      SendMessage $DeleteAppDataCheckbox ${BM_SETCHECK} ${BST_UNCHECKED} 0
      ShowWindow $DeleteAppDataCheckbox ${SW_HIDE}
    ${EndIf}
  FunctionEnd
  !undef MUI_PAGE_CUSTOMFUNCTION_SHOW
  !define MUI_PAGE_CUSTOMFUNCTION_SHOW un.DbcConfirmShow
  !insertmacro MUI_UNPAGE_INIT
  !insertmacro MUI_PAGEDECLARATION_CONFIRM
!macroend

; In the template between the pages: its variables exist by now.
!macro NSIS_HOOK_PREFINISHPAGE
  Function DbcGuiInit
    StrCpy $WelcomeText "$(MUI_TEXT_WELCOME_INFO_TEXT)"
    ReadRegStr $Older SHCTX "${UNINSTKEY}" "DisplayVersion"
    ${If} $Older != ""
      nsis_tauri_utils::SemverCompare "${VERSION}" "$Older"
      Pop $0
      ${If} $0 = 1
        StrCpy $WelcomeText "$(updateWelcome)"
      ${Else}
        StrCpy $Older ""
      ${EndIf}
    ${EndIf}
  FunctionEnd

  Function DbcWelcomeShow
    ${If} $Older != ""
      GetDlgItem $0 $HWNDPARENT 1
      SendMessage $0 ${WM_SETTEXT} 0 "STR:$(^InstallBtn)"
    ${EndIf}
  FunctionEnd

  ; As in an update until the files are written: the page that offers the old uninstaller and
  ; the one for the folder are left out then.
  Function DbcWelcomeLeave
    ${If} $Older != ""
      StrCpy $Mode "over"
      StrCpy $PassiveMode 1
      StrCpy $UpdateMode 1
    ${EndIf}
  FunctionEnd

  ; $1: a lock file. $0 becomes 1 when somebody holds it (platform/windows/process.rs).
  Function DbcLocked
    System::Call 'kernel32::CreateFileW(w r1, i 0x80000000, i 7, p 0, i 3, i 0, p 0) p.r2'
    ${If} $2 P<> -1
      System::Call 'kernel32::LockFile(p r2, i 0, i 0, i 1, i 0) i.r3 ?e'
      Pop $4
      ${If} $3 <> 0
        System::Call 'kernel32::UnlockFile(p r2, i 0, i 0, i 1, i 0)'
      ${ElseIf} $4 = 33
        StrCpy $0 1
      ${EndIf}
      System::Call 'kernel32::CloseHandle(p r2)'
    ${EndIf}
  FunctionEnd

  ; Not installed. Everything is as it was; the app that asked for it opens again.
  Function DbcGiveUp
    Delete "$INSTDIR\${MAINBINARYNAME}.exe.new"
    Delete "$INSTDIR\${DBC_LOADER}.new"
    ${If} $Mode == "app"
      Call DbcTellApp
      SetErrorLevel 1
      Quit
    ${EndIf}
    Abort "$(notInstalled)"
  FunctionEnd

  ; $1: a file. $0 becomes 1 once $1.new has its name.
  Function DbcTakeName
    StrCpy $2 "$INSTDIR\$1.new"
    StrCpy $3 "$INSTDIR\$1"
    StrCpy $4 "$INSTDIR\$1.dbcubby-old-$Aside"
    ; In one step when nobody uses it. 9: replace, and return only when it is on the disk.
    System::Call 'kernel32::MoveFileExW(w r2, w r3, i 9) i.r0'
    ${If} $0 <> 0
      StrCpy $0 1
      Return
    ${EndIf}
    ; In use: out of the way, then the new one in; back when that fails.
    System::Call 'kernel32::MoveFileExW(w r3, w r4, i 8) i.r0'
    ${If} $0 = 0
      Return
    ${EndIf}
    System::Call 'kernel32::MoveFileExW(w r2, w r3, i 9) i.r0'
    ${If} $0 = 0
      System::Call 'kernel32::MoveFileExW(w r4, w r3, i 8)'
      StrCpy $0 0
      Return
    ${EndIf}
    StrCpy $0 1
  FunctionEnd

  Function DbcPutInPlace
    StrCpy $Why "stopped"
    ${If} $Mode == "app"
      ; Its handle before anything is said to it: afterwards it may be gone. 0x100000: to wait.
      System::Call 'kernel32::OpenProcess(i 0x100000, i 0, i $AppProcess) p.r5'
      FileOpen $0 "$EXEDIR\started" w
      FileWrite $0 "${VERSION}"
      FileClose $0
      ${If} $5 P<> 0
        DetailPrint "$(waitingForApp)"
        System::Call 'kernel32::WaitForSingleObject(p r5, i 60000) i.r6'
        System::Call 'kernel32::CloseHandle(p r5)'
        ${If} $6 <> 0
          StrCpy $Why "open"
          Call DbcGiveUp
        ${EndIf}
      ${EndIf}
    ${Else}
      ; Is the app itself open, not just an AI tool's `--mcp`? Nothing is closed from here: there
      ; may be unsaved changes. Without a window to ask in, that is the end of it.
      StrCpy $Why "open"
      ask:
      StrCpy $0 0
      StrCpy $1 "$LOCALAPPDATA\${BUNDLEID}\app.lock"
      Call DbcLocked
      StrCpy $1 "$LOCALAPPDATA\${BUNDLEID}\agent\app.lock"
      Call DbcLocked
      ${If} $0 = 1
        MessageBox MB_RETRYCANCEL|MB_ICONEXCLAMATION "$(appOpen)" /SD IDCANCEL IDRETRY ask
        Call DbcGiveUp
      ${EndIf}
    ${EndIf}

    StrCpy $Why "write"
    Delete "$INSTDIR\${MAINBINARYNAME}.exe.new"
    Delete "$INSTDIR\${DBC_LOADER}.new"
    ClearErrors
    !searchreplace DBC_LOADER_SRC "${MAINBINARYSRCPATH}" "${MAINBINARYNAME}.exe" "${DBC_LOADER}"
    File "/oname=${MAINBINARYNAME}.exe.new" "${MAINBINARYSRCPATH}"
    File "/oname=${DBC_LOADER}.new" "${DBC_LOADER_SRC}"
    ${If} ${Errors}
      Call DbcGiveUp
    ${EndIf}

    StrCpy $Why "held"
    System::Call 'kernel32::GetTickCount() i.r0'
    IntFmt $Aside "%08x" $0
    StrCpy $LoaderIn 0
    again:
    StrCpy $Attempts 0
    ; A virus scanner may hold on to a file for some seconds.
    ${DoWhile} $Attempts < 20
      ; The loader first: it fits the old program too, should it stop here.
      ${If} $LoaderIn <> 1
        StrCpy $1 "${DBC_LOADER}"
        Call DbcTakeName
        StrCpy $LoaderIn $0
      ${EndIf}
      ${If} $LoaderIn = 1
        StrCpy $1 "${MAINBINARYNAME}.exe"
        Call DbcTakeName
      ${EndIf}
      ${If} $0 = 1
        ${Break}
      ${EndIf}
      Sleep 500
      IntOp $Attempts $Attempts + 1
    ${Loop}
    ${If} $0 <> 1
      MessageBox MB_RETRYCANCEL|MB_ICONEXCLAMATION "$(filesHeld)" /SD IDCANCEL IDRETRY again
      Call DbcGiveUp
    ${EndIf}
    StrCpy $Why "stopped"
    ; Those nobody runs any more; the app deletes the others when it starts.
    !insertmacro DBC_DELETE_ASIDE "${MAINBINARYNAME}.exe" DBC_LEAVE_IT
    !insertmacro DBC_DELETE_ASIDE "${DBC_LOADER}" DBC_LEAVE_IT
  FunctionEnd
!macroend

; Says why, where the app looks for it, and opens it unless it never ended.
Function DbcTellApp
  FileOpen $0 "$EXEDIR\failed" w
  FileWrite $0 $Why
  FileClose $0
  ${If} $Why != "open"
    nsis_tauri_utils::RunAsUser "$INSTDIR\${DBC_EXE}" ""
  ${EndIf}
FunctionEnd

!macro NSIS_HOOK_PREINSTALL
  ${If} $Mode == "over"
    ; The rest is an ordinary installation, with its last page.
    StrCpy $PassiveMode 0
    StrCpy $UpdateMode 0
  ${EndIf}
  ClearErrors
  ${GetOptions} $CMDLINE "/WAITFOR=" $AppProcess
  ${IfNot} ${Errors}
    StrCpy $Mode "app"
  ${EndIf}
  ClearErrors
  Call DbcPutInPlace
  ; Tauri's `File`s come next: they are there already.
  SetOverwrite off
!macroend

!macro NSIS_HOOK_POSTINSTALL
  SetOverwrite on
  ; The publisher in Installed apps (1.17.0; 1.16.0 said "dbclient", from the identifier). Only
  ; this value: `bundle.publisher` would also move the key Tauri keeps the install folder and
  ; language under (Software\dbclient\DBCubby), and the identifier stays as it is.
  WriteRegStr SHCTX "${UNINSTKEY}" "Publisher" "DBCubby"
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  ${If} $EXEDIR == $INSTDIR
    StrCpy $DeleteAppDataCheckboxState 0
  ${EndIf}
  ; Programs an update put aside that an AI tool still runs: Tauri's check only sees those that
  ; run it under its own name. Before anything is gone, as it may stop here.
  !insertmacro DBC_DELETE_ASIDE "${MAINBINARYNAME}.exe" DBC_CLOSE_IT
  ; The data folder holds the backups too: say so, and keep it unless the answer is Yes.
  ${If} $DeleteAppDataCheckboxState = 1
  ${AndIf} $UpdateMode <> 1
  ${AndIf} $PassiveMode <> 1
  ${AndIfNot} ${Silent}
    MessageBox MB_YESNO|MB_ICONEXCLAMATION|MB_DEFBUTTON2 "$(deleteAppDataSure)" IDYES +2
    StrCpy $DeleteAppDataCheckboxState 0
  ${EndIf}

  ; The app deletes the data itself (src/uninstall.rs), and the key of the password file with it:
  ; `RmDir /r`, which Tauri's step uses, empties the folders that links inside lead to. It is
  ; switched off here for good, so there is no going back to it when ours fails.
  ${If} $DeleteAppDataCheckboxState = 1
  ${AndIf} $UpdateMode <> 1
    !insertmacro CheckIfAppIsRunning "$INSTDIR\${MAINBINARYNAME}.exe" "${PRODUCTNAME}"
    StrCpy $DeleteAppDataCheckboxState 0
    StrCpy $DataDeleted 1
    StrCpy $1 ""
    ${If} ${Silent}
    ${OrIf} $PassiveMode = 1
      StrCpy $1 " --quiet"
    ${EndIf}
    ; A copy: Windows Defender holds on to a program it hasn't seen run before for half a minute,
    ; and Tauri's next step would take that for the app being open and give up.
    InitPluginsDir
    CreateDirectory "$PLUGINSDIR\data"
    ClearErrors
    CopyFiles /SILENT "$INSTDIR\${MAINBINARYNAME}.exe" "$PLUGINSDIR\data"
    CopyFiles /SILENT "$INSTDIR\WebView2Loader.dll" "$PLUGINSDIR\data"
    ExecWait '"$PLUGINSDIR\data\${MAINBINARYNAME}.exe" --uninstall-delete-data$1' $0
    ${If} ${Errors}
      StrCpy $0 -1
    ${EndIf}
    ; 0: all gone, 1 and 2: it said itself what is left and why.
    ${If} $0 <> 0
    ${AndIf} $0 <> 1
    ${AndIf} $0 <> 2
    ${AndIf} $PassiveMode <> 1
      MessageBox MB_OK|MB_ICONEXCLAMATION "$(deleteAppDataFailed)" /SD IDOK
    ${EndIf}
  ${EndIf}
!macroend

!macro NSIS_HOOK_POSTUNINSTALL
  ; What updates put aside.
  !insertmacro DBC_DELETE_ASIDE "${MAINBINARYNAME}.exe" DBC_LEAVE_IT
  !insertmacro DBC_DELETE_ASIDE "${DBC_LOADER}" DBC_LEAVE_IT
  Delete "$INSTDIR\${MAINBINARYNAME}.exe.new"
  Delete "$INSTDIR\${DBC_LOADER}.new"
  RMDir "$INSTDIR"
  ; What else Tauri's step would have done: the folder and language chosen at installation.
  ${If} $DataDeleted = 1
    DeleteRegKey SHCTX "${MANUPRODUCTKEY}"
    DeleteRegKey /ifempty SHCTX "${MANUKEY}"
  ${EndIf}
!macroend

; The page where a failed Setup stops has one line for the reason, and it is cut off. Closing
; that page says the whole of it.
Function .onInstFailed
  ReadRegStr $0 HKLM "SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}" "pv"
  ${If} $0 == ""
    ReadRegStr $0 HKCU "SOFTWARE\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}" "pv"
  ${EndIf}
  ${If} $0 == ""
    MessageBox MB_OK|MB_ICONEXCLAMATION "$(webview2Missing)" /SD IDOK
  ${EndIf}
  ; A full disk ends the installation in the middle of a file.
  Delete "$INSTDIR\${DBC_EXE}.new"
  Delete "$INSTDIR\${DBC_LOADER}.new"
  ; Stopped elsewhere than in DbcPutInPlace.
  ${If} $Mode == "app"
    Call DbcTellApp
  ${EndIf}
FunctionEnd
