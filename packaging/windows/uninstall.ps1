#Requires -Version 5.1
<#
.SYNOPSIS
    Uninstalls OpenPlaten binaries, Start Menu shortcuts, login auto-start entry, and User PATH
    entry on Windows. User config/data is preserved unless -PurgeData is passed.
#>
[CmdletBinding()]
param(
    [string]$InstallDir = (Join-Path $env:LOCALAPPDATA "Programs\OpenPlaten"),
    [string]$DataDir = (Join-Path $env:LOCALAPPDATA "openplaten"),
    [switch]$PurgeData
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$NormalizedInstall = $InstallDir.TrimEnd("\")
$PlatenExe = Join-Path $InstallDir "platen.exe"
$HubExe = Join-Path $InstallDir "platen-hub.exe"

# Remove login auto-start registration via platen / platen-hub first, with a direct Registry fallback.
if (Test-Path $PlatenExe) {
    & $PlatenExe hub --uninstall-autostart | Out-Null
} elseif (Test-Path $HubExe) {
    & $HubExe --uninstall-autostart | Out-Null
}
$RunKey = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Run"
if (Test-Path $RunKey) {
    $ExistingVal = Get-ItemProperty -Path $RunKey -Name "OpenPlatenHub" -ErrorAction SilentlyContinue
    if ($null -ne $ExistingVal) {
        Remove-ItemProperty -Path $RunKey -Name "OpenPlatenHub" -ErrorAction SilentlyContinue
        Write-Host "Removed HKCU Run auto-start entry 'OpenPlatenHub'"
    }
}

# Politely stop only OpenPlaten processes launched from InstallDir (never touches dev builds).
foreach ($ProcName in @("platen-hub", "platen", "platen-agent")) {
    Get-Process -Name $ProcName -ErrorAction SilentlyContinue | ForEach-Object {
        try {
            if ($_.Path -and $_.Path.StartsWith($NormalizedInstall, [System.StringComparison]::OrdinalIgnoreCase)) {
                Write-Host "Stopping $($_.ProcessName) (PID $($_.Id))..."
                Stop-Process -Id $_.Id -Force -ErrorAction SilentlyContinue
            }
        } catch {
            Write-Warning "Could not inspect/stop $($_.ProcessName) (PID $($_.Id)): $_"
        }
    }
}

# Remove Start Menu shortcuts.
$ShortcutFolder = Join-Path ([Environment]::GetFolderPath("Programs")) "OpenPlaten"
if (Test-Path $ShortcutFolder) {
    Remove-Item -Recurse -Force -Path $ShortcutFolder
    Write-Host "Removed Start Menu shortcuts at '$ShortcutFolder'"
}

# Remove InstallDir from User PATH.
$UserPath = [Environment]::GetEnvironmentVariable("Path", "User")
if (-not [string]::IsNullOrWhiteSpace($UserPath)) {
    $Remaining = $UserPath -split ";" | Where-Object {
        -not [string]::IsNullOrWhiteSpace($_) -and ($_.TrimEnd("\") -ine $NormalizedInstall)
    }
    [Environment]::SetEnvironmentVariable("Path", ($Remaining -join ";"), "User")
    Write-Host "Removed '$NormalizedInstall' from User PATH"
}

# Remove installed binaries and bundled scripts/docs.
if (Test-Path $InstallDir) {
    Remove-Item -Recurse -Force -Path $InstallDir
    Write-Host "Removed '$InstallDir'"
}

# Preserve user data unless -PurgeData is explicitly specified.
if ($PurgeData) {
    if (Test-Path $DataDir) {
        Remove-Item -Recurse -Force -Path $DataDir
        Write-Host "Purged user data directory '$DataDir'"
    }
} else {
    Write-Host "Preserved user data directory '$DataDir' (pass -PurgeData to delete it)."
}

Write-Host "OpenPlaten uninstall complete."
