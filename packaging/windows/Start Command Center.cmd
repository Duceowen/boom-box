@echo off
setlocal
set "EXE=%~dp0boombox-command-center.exe"
if not exist "%EXE%" (
  echo boombox-command-center.exe not found next to this script.
  exit /b 1
)
start "" "%EXE%" %*
endlocal
