#Requires -Version 5.1
<#
.SYNOPSIS
    Installs OpenPlaten binaries, scripts, docs, Start Menu shortcuts, optional login auto-start,
    and user PATH entry on Windows (zero external dependencies).
#>
[CmdletBinding()]
param(
    [string]$SourceDir = "",
    [string]$InstallDir = (Join-Path $env:LOCALAPPDATA "Programs\OpenPlaten"),
    [string]$DataDir = (Join-Path $env:LOCALAPPDATA "openplaten"),
    [switch]$AutoStart,
    [switch]$NoPathUpdate,
    [switch]$NoShortcuts
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$RepoRoot = Resolve-Path (Join-Path $PSScriptRoot "..\..")
if ([string]::IsNullOrWhiteSpace($SourceDir)) {
    $Candidates = @(
        (Join-Path $RepoRoot "target\release"),
        $PSScriptRoot
    )
    foreach ($Candidate in $Candidates) {
        if (Test-Path (Join-Path $Candidate "platen-hub.exe")) {
            $SourceDir = $Candidate
            break
        }
    }
}

if ([string]::IsNullOrWhiteSpace($SourceDir) -or -not (Test-Path (Join-Path $SourceDir "platen-hub.exe"))) {
    throw "Could not locate platen-hub.exe. Build release binaries first or pass -SourceDir <path>."
}

$SourceDir = (Resolve-Path $SourceDir).Path
Write-Host "Installing OpenPlaten from '$SourceDir' to '$InstallDir'..."

New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null

$RequiredBins = @("platen-hub.exe")
$OptionalBins = @("platen.exe", "platen-cli.exe", "platen-agent.exe")

foreach ($Bin in $RequiredBins) {
    $Src = Join-Path $SourceDir $Bin
    Copy-Item -Force -Path $Src -Destination (Join-Path $InstallDir $Bin)
    Write-Host "  Copied $Bin"
}

foreach ($Bin in $OptionalBins) {
    $Src = Join-Path $SourceDir $Bin
    if (Test-Path $Src) {
        Copy-Item -Force -Path $Src -Destination (Join-Path $InstallDir $Bin)
        Write-Host "  Copied $Bin"
    } else {
        Write-Warning "  Optional binary '$Bin' not found in '$SourceDir'; skipped."
    }
}

foreach ($DirName in @("scripts", "docs", "assets")) {
    $SrcDir = Join-Path $RepoRoot $DirName
    if (-not (Test-Path $SrcDir)) {
        $SrcDir = Join-Path $SourceDir $DirName
    }
    if (Test-Path $SrcDir) {
        $DstDir = Join-Path $InstallDir $DirName
        if (Test-Path $DstDir) {
            Remove-Item -Recurse -Force -Path $DstDir
        }
        Copy-Item -Recurse -Force -Path $SrcDir -Destination $DstDir
        Write-Host "  Copied $DirName\"
    }
}

# Initialize user data directory and generate a secure random API token if no config exists yet.
New-Item -ItemType Directory -Force -Path $DataDir | Out-Null
$ConfigPath = Join-Path $DataDir "config.json"
if (-not (Test-Path $ConfigPath)) {
    $TokenBytes = New-Object byte[] 32
    $Rng = [System.Security.Cryptography.RandomNumberGenerator]::Create()
    try {
        $Rng.GetBytes($TokenBytes)
    } finally {
        $Rng.Dispose()
    }
    $TokenHex = -join ($TokenBytes | ForEach-Object { $_.ToString("x2") })
    $ConfigObj = [ordered]@{
        hub_id = "openplaten-hub-local"
        api_token = $TokenHex
        bind_addr = "127.0.0.1:4170"
        serial_scan_enabled = $true
    }
    $ConfigJson = $ConfigObj | ConvertTo-Json -Depth 4
    [System.IO.File]::WriteAllText($ConfigPath, $ConfigJson + [Environment]::NewLine, (New-Object System.Text.UTF8Encoding($false)))
    Write-Host "  Created initial config at '$ConfigPath'"
} else {
    Write-Host "  Preserved existing config at '$ConfigPath'"
}

# Create Start Menu shortcuts.
if (-not $NoShortcuts) {
    $ProgramsDir = [Environment]::GetFolderPath("Programs")
    $ShortcutFolder = Join-Path $ProgramsDir "OpenPlaten"
    New-Item -ItemType Directory -Force -Path $ShortcutFolder | Out-Null

    $Shell = New-Object -ComObject WScript.Shell
    $IconPath = Join-Path $InstallDir "assets\branding\openplaten.ico"
    $HubExe = Join-Path $InstallDir "platen-hub.exe"
    $HubShortcut = $Shell.CreateShortcut((Join-Path $ShortcutFolder "Platen Hub.lnk"))
    $HubShortcut.TargetPath = $HubExe
    $HubShortcut.Arguments = "--standalone-preset --tray"
    $HubShortcut.WorkingDirectory = $InstallDir
    $HubShortcut.Description = "OpenPlaten Hub daemon with system tray"
    if (Test-Path $IconPath) { $HubShortcut.IconLocation = "$IconPath,0" }
    $HubShortcut.Save()
    Write-Host "  Created Start Menu shortcut: Platen Hub"

    $PlatenExe = Join-Path $InstallDir "platen.exe"
    if (Test-Path $PlatenExe) {
        $AppShortcut = $Shell.CreateShortcut((Join-Path $ShortcutFolder "Platen.lnk"))
        $AppShortcut.TargetPath = $PlatenExe
        $AppShortcut.WorkingDirectory = $InstallDir
        $AppShortcut.Description = "OpenPlaten desktop studio"
        if (Test-Path $IconPath) { $AppShortcut.IconLocation = "$IconPath,0" }
        $AppShortcut.Save()
        Write-Host "  Created Start Menu shortcut: Platen"
    }
}

# Add InstallDir to User PATH idempotently so platen-cli works from any terminal.
if (-not $NoPathUpdate) {
    $UserPath = [Environment]::GetEnvironmentVariable("Path", "User")
    $Entries = @()
    if (-not [string]::IsNullOrWhiteSpace($UserPath)) {
        $Entries = $UserPath -split ";" | Where-Object { -not [string]::IsNullOrWhiteSpace($_) }
    }
    $NormalizedInstall = $InstallDir.TrimEnd("\")
    $AlreadyPresent = $false
    foreach ($Entry in $Entries) {
        if ($Entry.TrimEnd("\") -ieq $NormalizedInstall) {
            $AlreadyPresent = $true
            break
        }
    }
    if (-not $AlreadyPresent) {
        $UpdatedEntries = @($Entries) + @($NormalizedInstall)
        [Environment]::SetEnvironmentVariable("Path", ($UpdatedEntries -join ";"), "User")
        Write-Host "  Added '$NormalizedInstall' to User PATH (restart terminals to pick it up)"
    } else {
        Write-Host "  '$NormalizedInstall' is already in User PATH"
    }
}

# Optional login auto-start registration via platen-hub's native Registry API.
if ($AutoStart) {
    $HubExe = Join-Path $InstallDir "platen-hub.exe"
    & $HubExe --install-autostart
    if ($LASTEXITCODE -ne 0) {
        throw "platen-hub.exe --install-autostart failed with exit code $LASTEXITCODE"
    }
}

Write-Host ""
Write-Host "OpenPlaten installation complete."
Write-Host "  Binaries: $InstallDir"
Write-Host "  Config:   $ConfigPath"
