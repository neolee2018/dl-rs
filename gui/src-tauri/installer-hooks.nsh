; dl-rs NSIS hooks.
;
; Before files are replaced: stop every running dl daemon and dl-nmhost and
; move their exes aside. A running exe cannot be overwritten on Windows; the
; browser starts dl-nmhost.exe on demand, and an old daemon keeps dl.exe
; open, so a plain upgrade could leave the OLD dl-nmhost.exe in place, and
; the popup kept showing "host v0.5.1" next to a new extension.
;
; After install: register the browser bridge (Chrome, Edge, Chromium, Brave)
; to the dl-nmhost.exe in this folder, replacing any registration that
; points at an older copy (an old portable folder, say), and say so if that
; fails. Before uninstall: stop the daemon and unregister.

!include LogicLib.nsh

; Run a command hidden; leaves its exit code in $R9 (and keeps the stack
; balanced: nsExec pushes the code).
!macro DL_EXEC CMD
  nsExec::Exec `${CMD}`
  Pop $R9
!macroend

!macro DL_MOVE_ASIDE NAME
  Delete "$INSTDIR\${NAME}.old"
  Rename "$INSTDIR\${NAME}" "$INSTDIR\${NAME}.old"
  ; gone at once unless it is still running; then the next install removes it
  Delete "$INSTDIR\${NAME}.old"
  ClearErrors
!macroend

!macro NSIS_HOOK_PREINSTALL
  Push $R9
  ; asks the daemon over its local socket, so it stops one started from any
  ; folder; fails harmlessly on a first install (no dl.exe yet)
  !insertmacro DL_EXEC '"$INSTDIR\dl.exe" stop'
  ; a host the browser started a moment ago
  !insertmacro DL_EXEC 'taskkill /F /IM dl-nmhost.exe'
  ; a daemon from this folder that did not answer "stop"
  !insertmacro DL_EXEC `powershell -NoProfile -NonInteractive -ExecutionPolicy Bypass -Command "Get-Process -Name dl -ErrorAction SilentlyContinue | Where-Object { $$_.Path -like '$INSTDIR\*' } | Stop-Process -Force"`
  Sleep 1000
  ; whatever is still locked is renamed (Windows allows that for a running
  ; exe), so the new files can always be written
  !insertmacro DL_MOVE_ASIDE "dl.exe"
  !insertmacro DL_MOVE_ASIDE "dl-nmhost.exe"
  Pop $R9
!macroend

!macro NSIS_HOOK_POSTINSTALL
  Push $R9
  !insertmacro DL_EXEC '"$INSTDIR\dl-nmhost.exe" install'
  ${If} $R9 != 0
    MessageBox MB_ICONEXCLAMATION|MB_OK "dl-rs could not register its browser bridge (dl-nmhost install exited with $R9).$\r$\n$\r$\nOpen a Command Prompt and run:$\r$\n$\"$INSTDIR\dl.exe$\" stop$\r$\n$\"$INSTDIR\dl-nmhost.exe$\" install$\r$\nthen reload the dl-rs extension." /SD IDOK
  ${EndIf}
  Pop $R9
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  Push $R9
  !insertmacro DL_EXEC '"$INSTDIR\dl.exe" stop'
  !insertmacro DL_EXEC '"$INSTDIR\dl-nmhost.exe" uninstall'
  !insertmacro DL_EXEC 'taskkill /F /IM dl-nmhost.exe'
  Sleep 800
  Delete "$INSTDIR\dl.exe.old"
  Delete "$INSTDIR\dl-nmhost.exe.old"
  Delete "$INSTDIR\com.neolee.dl.json"
  Pop $R9
!macroend
