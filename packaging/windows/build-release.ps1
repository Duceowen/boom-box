#requires -Version 5.1
param(
    [Parameter(Mandatory = $true)]
    [string]$Exe,
    [string]$CommandCenterExe = '',
    [string]$OutDir = ''
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
if (-not $OutDir) { $OutDir = Join-Path $root 'dist' }

function Get-Version {
    $line = Get-Content (Join-Path $root 'Cargo.toml') | Where-Object { $_ -match '^version = ' } | Select-Object -First 1
    if ($line -match '"([^"]+)"') { return $Matches[1] }
    return '0.0.0'
}

$version = Get-Version
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
$stage = Join-Path $env:TEMP "boombox-$version-release-stage"
if (Test-Path $stage) { Remove-Item $stage -Recurse -Force }
New-Item -ItemType Directory -Force -Path $stage | Out-Null
New-Item -ItemType Directory -Force -Path (Join-Path $stage 'models') | Out-Null
New-Item -ItemType Directory -Force -Path (Join-Path $stage 'models\voxlock') | Out-Null

$copies = @(
    @{ From = $Exe; To = 'boom-box.exe' },
    @{ From = (Join-Path $root 'assets\boombox.ico'); To = 'boombox.ico' },
    @{ From = (Join-Path $root 'assets\boombox.png'); To = 'boombox.png' },
    @{ From = (Join-Path $root 'assets\models\voxceleb_resnet34_LM.onnx'); To = 'models\voxceleb_resnet34_LM.onnx' },
    @{ From = (Join-Path $root 'assets\models\voxlock\enroll.onnx'); To = 'models\voxlock\enroll.onnx' },
    @{ From = (Join-Path $root 'assets\models\voxlock\chunk_int8.onnx'); To = 'models\voxlock\chunk_int8.onnx' },
    @{ From = (Join-Path $root 'assets\models\voxlock\LICENSE'); To = 'models\voxlock\LICENSE' },
    @{ From = (Join-Path $root 'assets\models\voxlock\NOTICE'); To = 'models\voxlock\NOTICE' },
    @{ From = (Join-Path $root 'LICENSE'); To = 'LICENSE' },
    @{ From = (Join-Path $root 'THIRD_PARTY.md'); To = 'THIRD_PARTY.md' },
    @{ From = (Join-Path $root 'STANDALONE.md'); To = 'STANDALONE.md' },
    @{ From = (Join-Path $PSScriptRoot 'TESTING.md'); To = 'TESTING.md' },
    @{ From = (Join-Path $PSScriptRoot 'install-boombox.ps1'); To = 'install-boombox.ps1' },
    @{ From = (Join-Path $PSScriptRoot 'uninstall-boombox.ps1'); To = 'uninstall-boombox.ps1' },
    @{ From = (Join-Path $PSScriptRoot 'Install Boom-Box.cmd'); To = 'Install Boom-Box.cmd' },
    @{ From = (Join-Path $root 'COMMAND-CENTER.md'); To = 'COMMAND-CENTER.md' },
    @{ From = (Join-Path $PSScriptRoot 'Start Command Center.cmd'); To = 'Start Command Center.cmd' }
)
if ($CommandCenterExe -and (Test-Path -LiteralPath $CommandCenterExe)) {
    $copies += @{ From = $CommandCenterExe; To = 'boom-box-command-center.exe' }
}

$runtime = Join-Path $PSScriptRoot 'runtime'
Get-ChildItem -LiteralPath $runtime -File -ErrorAction SilentlyContinue | ForEach-Object {
    $copies += @{ From = $_.FullName; To = $_.Name }
}

foreach ($copy in $copies) {
    if (-not (Test-Path -LiteralPath $copy.From)) { throw "Missing release file: $($copy.From)" }
    $dest = Join-Path $stage $copy.To
    New-Item -ItemType Directory -Force -Path (Split-Path -Parent $dest) | Out-Null
    Copy-Item -LiteralPath $copy.From -Destination $dest -Force
}

$readme = @'
Boom-Box
=================================

Install: run "Install Boom-Box.cmd" and follow the wizard.
Portable: run boom-box.exe directly.

No Pinokio installation is required. The installer is per-user and does not
need administrator rights. Settings and logs stay in the user profile.

What you need
- Windows 11, 64-bit (Windows 10 2004 or later should work, untested).
- Everything Boom-Box loads is in this folder: the voiceprint model,
  ONNX Runtime and the runtime DLLs. Nothing else to install for it.
- Per-app channels: a silent device for "Move apps to" on the Settings
  page, for example Voicemeeter Input from the free Voicemeeter (restart
  Windows after installing it). Keep "Hide each app's own playback" on,
  and leave each program's own output on "Default".
- Cleaned microphone in Discord, Teams, OBS...: the free VB-CABLE. Set
  "Virtual microphone" to CABLE Input in Boom-Box. With "Set as Windows
  default" on (Settings), CABLE Output becomes the Windows default mic,
  so leave the other program's input and output on "Default".
- My voice: a one-time enrollment of about 12 seconds of reading aloud.
- Optional, Boom-Box devices (Settings): the free usbip-win2. Boom-Box then
  adds its own Game, Chat, Media, Aux, Mic and Stream devices, with no
  virtual cable needed. Off by default.

Uninstall: use the Uninstall Boom-Box shortcut or run uninstall-boombox.ps1.
'@
Set-Content -LiteralPath (Join-Path $stage 'README-INSTALL.txt') -Value $readme -Encoding UTF8

$portable = Join-Path $OutDir "boom-box-$version-windows-x86_64.zip"
$installer = Join-Path $OutDir "Boom-Box-Setup-$version.zip"
if (Test-Path $portable) { Remove-Item $portable -Force }
if (Test-Path $installer) { Remove-Item $installer -Force }
Compress-Archive -Path (Join-Path $stage '*') -DestinationPath $portable -CompressionLevel Optimal
Compress-Archive -Path (Join-Path $stage '*') -DestinationPath $installer -CompressionLevel Optimal

$hashLines = foreach ($file in @($portable, $installer)) {
    $hash = (Get-FileHash -LiteralPath $file -Algorithm SHA256).Hash.ToLowerInvariant()
    "$hash  $(Split-Path -Leaf $file)"
}
Set-Content -LiteralPath (Join-Path $OutDir 'SHA256SUMS.txt') -Value $hashLines -Encoding UTF8

Write-Host "Portable: $portable"
Write-Host "Installer: $installer"
Write-Host "Hashes: $(Join-Path $OutDir 'SHA256SUMS.txt')"
