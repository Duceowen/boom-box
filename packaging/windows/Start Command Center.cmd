@echo off
setlocal
set "EXE=%~dp0boom-box-command-center.exe"
if not exist "%EXE%" (
  echo boom-box-command-center.exe not found next to this script.
  exit /b 1
)
start "" "%EXE%" %*
endlocal
