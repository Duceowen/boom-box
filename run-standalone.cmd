@echo off
setlocal
REM Standalone mode: keep settings in %%APPDATA%%\Boom-Box instead of Pinokio's XDG paths.
set "XDG_CONFIG_HOME="
set "XDG_STATE_HOME="
set "XDG_CACHE_HOME="

set "EXE=%~dp0boom-box.exe"
if not exist "%EXE%" set "EXE=%~dp0app\boom-box.exe"
if not exist "%EXE%" (
  echo Boom-Box executable not found next to this script.
  echo Copy boom-box.exe here, or place this script
  echo in the Pinokio app folder.
  exit /b 1
)

if /I "%~1"=="--headless" (
  "%EXE%" %*
) else (
  start "" "%EXE%" %*
)
endlocal
