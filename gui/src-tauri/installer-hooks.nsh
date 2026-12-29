; dl-rs NSIS hooks: stop a running daemon before files are replaced (an
; old dl.exe daemon otherwise keeps running, and keeps its exe locked, after
; an upgrade), register the browser bridge after install, stop the daemon
; and unregister before uninstall.

!macro NSIS_HOOK_PREINSTALL
  ; fails harmlessly on a first install (no dl.exe yet)
  nsExec::Exec '"$INSTDIR\dl.exe" stop'
  Sleep 800
!macroend

!macro NSIS_HOOK_POSTINSTALL
  nsExec::Exec '"$INSTDIR\dl-nmhost.exe" install'
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  nsExec::Exec '"$INSTDIR\dl.exe" stop'
  nsExec::Exec '"$INSTDIR\dl-nmhost.exe" uninstall'
  Sleep 800
!macroend
