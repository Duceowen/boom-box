#requires -Version 5.1
# Removes Boom-Box: its files, shortcuts and startup entry. Settings and logs
# are kept. Only Boom-Box's own files are deleted, never anything else that
# happens to share the install folder.
param(
    # Skip the questions and the closing message (for tests and scripts).
    [switch]$Quiet
)

$ErrorActionPreference = 'SilentlyContinue'
Add-Type -AssemblyName System.Windows.Forms

$installDir = Split-Path -Parent $MyInvocation.MyCommand.Path

function Show-Message([string]$Text, [string]$Buttons = 'OK', [string]$Icon = 'Information') {
    if ($Quiet) { return 'Yes' }
    return [string][System.Windows.Forms.MessageBox]::Show($Text, 'Uninstall Boom-Box', $Buttons, $Icon)
}

if ((Show-Message "Remove Boom-Box from $installDir?`n`nYour settings and logs are kept." 'YesNo' 'Question') -ne 'Yes') {
    exit 0
}

# Close Boom-Box (this copy) and wait, so its files can be deleted.
$running = Get-Process -Name 'boom-box', 'boom-box-command-center' |
    Where-Object { $_.Path -and $_.Path.StartsWith($installDir, [StringComparison]::OrdinalIgnoreCase) }
$running | Stop-Process -Force
$running | Wait-Process -Timeout 15

$runKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
Remove-ItemProperty -Path $runKey -Name 'Boom-Box'
# Left by versions before 0.6.2, which shipped Command Center.
Remove-ItemProperty -Path $runKey -Name 'Boom-BoxCommandCenter'

$startMenu = Join-Path $env:APPDATA 'Microsoft\Windows\Start Menu\Programs\Boom-Box'
Remove-Item -LiteralPath $startMenu -Recurse -Force
foreach ($name in 'Boom-Box.lnk', 'Boom-Box Command Center.lnk') {
    Remove-Item -LiteralPath (Join-Path ([Environment]::GetFolderPath('Desktop')) $name) -Force
}

# What to delete: the list the installer wrote, or for older installs the
# files a Boom-Box package has always contained.
$manifest = Join-Path $installDir 'installed-files.txt'
if (Test-Path -LiteralPath $manifest) {
    $files = Get-Content -LiteralPath $manifest |
        Where-Object { $_ -and $_ -notmatch '(^|\\)\.\.(\\|$)' -and -not [IO.Path]::IsPathRooted($_) }
} else {
    $files = @(
        'boom-box.exe', 'boombox.ico', 'boombox.png', 'LICENSE', 'THIRD_PARTY.md', 'STANDALONE.md',
        'TESTING.md', 'README-INSTALL.txt', 'GCC_RUNTIME_EXCEPTION.txt', 'ONNX_RUNTIME_LICENSE.txt',
        'onnxruntime.dll', 'onnxruntime_providers_shared.dll', 'msvcp140.dll', 'msvcp140_1.dll',
        'vcruntime140.dll', 'vcruntime140_1.dll', 'libgcc_s_seh-1.dll', 'libstdc++-6.dll',
        'libwinpthread-1.dll', 'models\voxceleb_resnet34_LM.onnx', 'models\voxlock\enroll.onnx',
        'models\voxlock\chunk_int8.onnx', 'models\voxlock\LICENSE', 'models\voxlock\NOTICE'
    )
}
$self = $MyInvocation.MyCommand.Path
$files = @($files) + 'boom-box-command-center.exe', 'COMMAND-CENTER.md', 'Start Command Center.cmd'
foreach ($file in $files) {
    $path = Join-Path $installDir $file
    if ($path -ne $self) { Remove-Item -LiteralPath $path -Force }
}
foreach ($dir in 'models\voxlock', 'models') {
    $path = Join-Path $installDir $dir
    if ((Test-Path -LiteralPath $path) -and -not (Get-ChildItem -LiteralPath $path -Force)) {
        Remove-Item -LiteralPath $path -Force
    }
}
Remove-Item -LiteralPath $manifest -Force

$left = Get-ChildItem -LiteralPath $installDir -Force | Where-Object { $_.FullName -ne $self }

# This script and the folder go last, once this window has closed: a running
# script's own file and folder cannot be removed from inside it. rmdir only
# removes the folder when it is empty.
$cleanup = "ping -n 3 127.0.0.1 >nul & del /f /q `"$self`" & rmdir `"$installDir`""
Start-Process -FilePath 'cmd.exe' -ArgumentList '/c', $cleanup -WindowStyle Hidden -WorkingDirectory $env:TEMP

$note = "Your settings are in %APPDATA%\Boom-Box and your logs in %LOCALAPPDATA%\Boom-Box; delete those folders to remove them too."
if ($left) {
    Show-Message "Boom-Box was removed. Other files in $installDir were left alone.`n`n$note" | Out-Null
} else {
    Show-Message "Boom-Box was removed.`n`n$note" | Out-Null
}
