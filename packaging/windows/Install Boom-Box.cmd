@echo off
setlocal
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0install-boombox.ps1"
endlocal
