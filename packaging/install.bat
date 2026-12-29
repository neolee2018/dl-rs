@echo off
rem Register the native messaging host for Chrome / Edge / Brave / Firefox.
cd /d "%~dp0"
rem stop a daemon left running by an older version; it restarts on demand
dl.exe stop >nul 2>&1
dl-nmhost.exe install
if errorlevel 1 (
  echo Install failed.
  pause
  exit /b 1
)
echo.
echo Next: open chrome://extensions (or edge://extensions), turn on Developer mode,
echo click "Load unpacked" and choose the "extension" folder next to this file.
pause
