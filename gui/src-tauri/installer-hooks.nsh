; dl-rs NSIS hooks: register the browser bridge after install,
; stop the daemon and unregister before uninstall.

!macro NSIS_HOOK_POSTINSTALL
  nsExec::Exec '"$INSTDIR\dl-nmhost.exe" install'
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  nsExec::Exec '"$INSTDIR\dl.exe" stop'
  nsExec::Exec '"$INSTDIR\dl-nmhost.exe" uninstall'
  Sleep 800
!macroend
