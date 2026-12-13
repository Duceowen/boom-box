#requires -Version 5.1
$ErrorActionPreference = 'SilentlyContinue'

$installDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$exe = Join-Path $installDir 'boom-box.exe'
Get-Process -Name 'boom-box*' -ErrorAction SilentlyContinue | Stop-Process -Force

$runKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
Remove-ItemProperty -Path $runKey -Name 'Boom-Box' -ErrorAction SilentlyContinue
# Left by versions before 0.6.2, which shipped Command Center.
Remove-ItemProperty -Path $runKey -Name 'Boom-BoxCommandCenter' -ErrorAction SilentlyContinue

$startMenu = Join-Path $env:APPDATA 'Microsoft\Windows\Start Menu\Programs\Boom-Box'
Remove-Item -LiteralPath $startMenu -Recurse -Force -ErrorAction SilentlyContinue
foreach ($name in 'Boom-Box.lnk', 'Boom-Box Command Center.lnk') {
    Remove-Item -LiteralPath (Join-Path ([Environment]::GetFolderPath('Desktop')) $name) -Force -ErrorAction SilentlyContinue
}

Write-Host "Boom-Box removed from $installDir"
Write-Host 'Settings and logs were kept.'
Write-Host 'To remove settings too, delete %APPDATA%\Boom-Box and %LOCALAPPDATA%\Boom-Box.'
