#requires -Version 5.1
Add-Type -AssemblyName System.Windows.Forms

$ErrorActionPreference = 'Stop'
$source = Split-Path -Parent $MyInvocation.MyCommand.Path
$defaultDir = Join-Path $env:LOCALAPPDATA 'Programs\Boom-Box'
# An upgrade keeps the start-with-Windows choices already made (in this
# installer or in Boom-Box's own Settings).
$runKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
$existingRun = Get-ItemProperty -Path $runKey -ErrorAction SilentlyContinue
$hadStartup = [bool]($existingRun -and $existingRun.'Boom-Box')

$form = New-Object System.Windows.Forms.Form
$form.Text = 'Install Boom-Box'
$form.Size = New-Object System.Drawing.Size(560, 360)
$form.StartPosition = 'CenterScreen'
$form.FormBorderStyle = 'FixedDialog'
$form.MaximizeBox = $false

$label = New-Object System.Windows.Forms.Label
$label.Text = 'Install folder'
$label.Location = New-Object System.Drawing.Point(20, 22)
$label.AutoSize = $true
$form.Controls.Add($label)

$dirBox = New-Object System.Windows.Forms.TextBox
$dirBox.Text = $defaultDir
$dirBox.Location = New-Object System.Drawing.Point(20, 44)
$dirBox.Size = New-Object System.Drawing.Size(430, 25)
$form.Controls.Add($dirBox)

$browse = New-Object System.Windows.Forms.Button
$browse.Text = 'Browse'
$browse.Location = New-Object System.Drawing.Point(460, 42)
$browse.Size = New-Object System.Drawing.Size(70, 27)
$form.Controls.Add($browse)

$desktop = New-Object System.Windows.Forms.CheckBox
$desktop.Text = 'Create desktop shortcut'
$desktop.Checked = $false
$desktop.Location = New-Object System.Drawing.Point(20, 90)
$desktop.AutoSize = $true
$form.Controls.Add($desktop)

$startup = New-Object System.Windows.Forms.CheckBox
$startup.Text = 'Start Boom-Box with Windows (in the tray)'
$startup.Checked = $hadStartup
$startup.Location = New-Object System.Drawing.Point(20, 120)
$startup.AutoSize = $true
$form.Controls.Add($startup)

$launch = New-Object System.Windows.Forms.CheckBox
$launch.Text = 'Launch after install'
$launch.Checked = $true
$launch.Location = New-Object System.Drawing.Point(20, 150)
$launch.AutoSize = $true
$form.Controls.Add($launch)

$status = New-Object System.Windows.Forms.Label
$status.Text = ''
$status.Location = New-Object System.Drawing.Point(20, 250)
$status.Size = New-Object System.Drawing.Size(510, 40)
$form.Controls.Add($status)

$install = New-Object System.Windows.Forms.Button
$install.Text = 'Install'
$install.Location = New-Object System.Drawing.Point(20, 200)
$install.Size = New-Object System.Drawing.Size(120, 32)
$form.Controls.Add($install)

$cancel = New-Object System.Windows.Forms.Button
$cancel.Text = 'Cancel'
$cancel.Location = New-Object System.Drawing.Point(155, 200)
$cancel.Size = New-Object System.Drawing.Size(120, 32)
$form.Controls.Add($cancel)

$folderDialog = New-Object System.Windows.Forms.FolderBrowserDialog
$browse.Add_Click({
    $folderDialog.SelectedPath = $dirBox.Text
    if ($folderDialog.ShowDialog() -eq [System.Windows.Forms.DialogResult]::OK) {
        $dirBox.Text = $folderDialog.SelectedPath
    }
})
$cancel.Add_Click({ $form.Close() })

function Get-Boom-BoxExe {
    param([string]$Root)
    $preferred = Join-Path $Root 'boom-box.exe'
    if (Test-Path -LiteralPath $preferred) { return $preferred }
    Get-ChildItem -LiteralPath $Root -Filter 'boom-box*.exe' -File |
        Sort-Object Name | Select-Object -First 1 -ExpandProperty FullName
}

function New-Shortcut {
    param([string]$Path, [string]$Target, [string]$Arguments, [string]$Icon)
    $shell = New-Object -ComObject WScript.Shell
    $shortcut = $shell.CreateShortcut($Path)
    $shortcut.TargetPath = $Target
    $shortcut.Arguments = $Arguments
    if ($Icon -and (Test-Path -LiteralPath $Icon)) { $shortcut.IconLocation = $Icon }
    $shortcut.Save()
}

$install.Add_Click({
    try {
        $targetDir = $dirBox.Text.Trim()
        if (-not $targetDir) { throw 'Choose an install folder.' }
        $exe = Get-Boom-BoxExe -Root $source
        if (-not $exe) { throw 'Boom-Box executable was not found in this installer folder.' }

        $running = Get-Process -Name 'boom-box' -ErrorAction SilentlyContinue |
            Where-Object { $_.Path -and $_.Path.StartsWith($targetDir, [StringComparison]::OrdinalIgnoreCase) }
        if ($running) {
            throw 'Boom-Box is running. Quit it first: right-click its tray icon and choose Quit Boom-Box, then click Install again.'
        }
        $status.Text = 'Installing…'
        $form.Refresh()
        New-Item -ItemType Directory -Force -Path $targetDir | Out-Null

        $skip = '^install-boombox\.ps1$|^Install Boom-Box\.cmd$|^Boom-Box-Setup.*\.zip$'
        Get-ChildItem -LiteralPath $source -Force | Where-Object { $_.Name -notmatch $skip } |
            Copy-Item -Destination $targetDir -Recurse -Force
        # The list of what was installed, so the uninstaller removes exactly
        # these files and never anything else in the folder.
        $sourceRoot = (Resolve-Path -LiteralPath $source).Path.TrimEnd('\') + '\'
        $installed = Get-ChildItem -LiteralPath $source -Recurse -File -Force |
            Where-Object { $_.DirectoryName -ne $source.TrimEnd('\') -or $_.Name -notmatch $skip } |
            ForEach-Object { $_.FullName.Substring($sourceRoot.Length) }
        Set-Content -LiteralPath (Join-Path $targetDir 'installed-files.txt') -Value $installed -Encoding UTF8

        $installedExe = Join-Path $targetDir 'boom-box.exe'
        if (-not (Test-Path -LiteralPath $installedExe)) {
            Copy-Item -LiteralPath $exe -Destination $installedExe -Force
        }

        $startMenu = Join-Path $env:APPDATA 'Microsoft\Windows\Start Menu\Programs\Boom-Box'
        New-Item -ItemType Directory -Force -Path $startMenu | Out-Null
        $icon = Join-Path $targetDir 'boombox.ico'
        New-Shortcut -Path (Join-Path $startMenu 'Boom-Box.lnk') -Target $installedExe -Arguments '' -Icon $icon
        New-Shortcut -Path (Join-Path $startMenu 'Uninstall Boom-Box.lnk') -Target 'powershell.exe' -Arguments "-NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -File `"$targetDir\uninstall-boombox.ps1`"" -Icon ''
        # Command Center is no longer part of Boom-Box: clear what an older
        # version installed.
        $desktopDir = [Environment]::GetFolderPath('Desktop')
        foreach ($old in @(
            (Join-Path $targetDir 'boom-box-command-center.exe'),
            (Join-Path $targetDir 'COMMAND-CENTER.md'),
            (Join-Path $targetDir 'Start Command Center.cmd'),
            (Join-Path $startMenu 'Boom-Box Command Center.lnk'),
            (Join-Path $desktopDir 'Boom-Box Command Center.lnk'))) {
            Remove-Item -LiteralPath $old -Force -ErrorAction SilentlyContinue
        }
        Remove-ItemProperty -Path $runKey -Name 'Boom-BoxCommandCenter' -ErrorAction SilentlyContinue

        if ($desktop.Checked) {
            New-Shortcut -Path (Join-Path $desktopDir 'Boom-Box.lnk') -Target $installedExe -Arguments '' -Icon $icon
        }

        if ($startup.Checked) {
            # --background, as Boom-Box's own setting writes it: start in the
            # tray, not with the window popping up at every sign-in.
            New-ItemProperty -Path $runKey -Name 'Boom-Box' -Value "`"$installedExe`" --background" -PropertyType String -Force | Out-Null
        } else {
            Remove-ItemProperty -Path $runKey -Name 'Boom-Box' -ErrorAction SilentlyContinue
        }

        # Start it from its own folder, so the extracted download is not kept
        # in use (and undeletable) while Boom-Box runs.
        if ($launch.Checked) { Start-Process -FilePath $installedExe -WorkingDirectory $targetDir }
        $status.Text = "Installed to $targetDir"
        $install.Enabled = $false
    } catch {
        $status.Text = $_.Exception.Message
    }
})

[void]$form.ShowDialog()
