<#
.SYNOPSIS
    Builds, signs, installs, updates, or uninstalls AuraBar with uiAccess="true"
    in C:\Program Files\AuraBar so Windows 11 places it in ZBID_UIACCESS above Task View (Win+Tab).

.DESCRIPTION
    Uses only built-in Windows PowerShell cmdlets (no Windows SDK / signtool.exe required).
    Must be run from an elevated (Administrator) PowerShell session.
    Registers Start Menu shortcuts and an Add/Remove Programs (Uninstall) entry with a
    standalone copy of this script (uninstall.ps1) inside the installation folder.

.PARAMETER AutoStart
    Adds AuraBar to HKCU\Software\Microsoft\Windows\CurrentVersion\Run after installation.

.PARAMETER Launch
    Launches the installed AuraBar via explorer.exe after installation so it starts
    in the normal user session (without inheriting Administrator elevation).

.PARAMETER SkipBuild
    Skips running `cargo build` and installs the already-built release executable.

.PARAMETER Uninstall
    Stops AuraBar, restores the native Windows taskbar, removes autostart entry,
    Start Menu shortcuts, Uninstall registry entry, installation folder, and local certificates.

.PARAMETER PurgeConfig
    Used with -Uninstall to also remove user configuration and logs under %APPDATA%\AuraBar.
    Without this switch, %APPDATA%\AuraBar is preserved.

.PARAMETER InstallDir
    Target directory under Program Files. Defaults to "C:\Program Files\AuraBar".
#>
[CmdletBinding()]
param(
    [switch]$AutoStart,
    [switch]$Launch,
    [switch]$SkipBuild,
    [switch]$Uninstall,
    [switch]$PurgeConfig,
    [string]$InstallDir = 'C:\Program Files\AuraBar'
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$CertSubject = 'CN=AuraBar Local UIAccess'
$TargetExe = Join-Path $InstallDir 'aurabar.exe'
$UninstallScript = Join-Path $InstallDir 'uninstall.ps1'
$RunRegPath = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
$RunRegName = 'AuraBar'
$UninstallRegPath = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\AuraBar'
$StartMenuDir = Join-Path $env:ProgramData 'Microsoft\Windows\Start Menu\Programs\AuraBar'
$ConfigDir = if ($env:APPDATA) { Join-Path $env:APPDATA 'AuraBar' } else { $null }

$RepoRoot = $null
$BuiltExe = $null
if ($PSScriptRoot) {
    $candidateRoot = Split-Path -Path $PSScriptRoot -Parent
    if ($candidateRoot -and (Test-Path -LiteralPath (Join-Path $candidateRoot 'Cargo.toml'))) {
        $RepoRoot = $candidateRoot
        $BuiltExe = Join-Path $RepoRoot 'target\x86_64-pc-windows-msvc\release\aurabar.exe'
    }
}

function Test-IsAdministrator {
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    $principal = New-Object Security.Principal.WindowsPrincipal($identity)
    return $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
}

function Get-CargoPackageVersion {
    param(
        [string]$RootDir
    )

    if (-not $RootDir) {
        return '0.2.0'
    }
    $cargoToml = Join-Path $RootDir 'Cargo.toml'
    if (-not (Test-Path -LiteralPath $cargoToml)) {
        return '0.2.0'
    }

    $inPackage = $false
    foreach ($line in Get-Content -LiteralPath $cargoToml -ErrorAction SilentlyContinue) {
        $trimmed = $line.Trim()
        if ($trimmed -match '^\[(.+)\]$') {
            $inPackage = ($Matches[1] -eq 'package')
            continue
        }
        if ($inPackage -and $trimmed -match '^version\s*=\s*"([^"]+)"') {
            return $Matches[1]
        }
    }
    return '0.2.0'
}

function Invoke-RestoreNativeTaskbar {
    param(
        [string]$RestoreExe
    )

    if ($RestoreExe -and (Test-Path -LiteralPath $RestoreExe)) {
        Write-Host "Restoring native Windows taskbar via --restore..."
        Start-Process -FilePath $RestoreExe -ArgumentList '--restore' -Wait
    }
}

function Stop-RunningAuraBar {
    param(
        [string]$RestoreExe,
        [switch]$RestoreAfterStop,
        [switch]$RestoreIfNotRunning
    )

    $procs = @(Get-Process -Name 'aurabar' -ErrorAction SilentlyContinue)
    if ($procs.Count -eq 0) {
        if ($RestoreIfNotRunning) {
            Invoke-RestoreNativeTaskbar -RestoreExe $RestoreExe
        }
        return
    }

    Write-Host "Stopping running aurabar.exe process(es)..."
    if (-not ('AuraBarNativeMethods' -as [type])) {
        Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;

public static class AuraBarNativeMethods {
    [DllImport("user32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    public static extern IntPtr FindWindowW(string lpClassName, string lpWindowName);

    [DllImport("user32.dll", SetLastError = true)]
    public static extern bool PostMessageW(IntPtr hWnd, uint Msg, IntPtr wParam, IntPtr lParam);
}
'@
    }

    $WM_CLOSE = [uint32]0x0010
    $coordHwnd = [AuraBarNativeMethods]::FindWindowW('AuraBarCoordinatorWindow', $null)
    if ($coordHwnd -ne [IntPtr]::Zero) {
        [void][AuraBarNativeMethods]::PostMessageW($coordHwnd, $WM_CLOSE, [IntPtr]::Zero, [IntPtr]::Zero)
    }

    $graceful = $false
    $deadline = (Get-Date).AddSeconds(3)
    while ((Get-Date) -lt $deadline) {
        $remaining = @(Get-Process -Name 'aurabar' -ErrorAction SilentlyContinue)
        if ($remaining.Count -eq 0) {
            Write-Host "AuraBar exited gracefully."
            $graceful = $true
            break
        }
        Start-Sleep -Milliseconds 100
    }

    if (-not $graceful) {
        Write-Host "Graceful shutdown timed out; terminating aurabar.exe..."
        $remaining = @(Get-Process -Name 'aurabar' -ErrorAction SilentlyContinue)
        foreach ($p in $remaining) {
            try {
                Stop-Process -Id $p.Id -Force -ErrorAction Stop
                $null = $p.WaitForExit(3000)
            } catch {
                # Ignore race if the process exited between Get-Process and Stop-Process.
            }
        }
    }

    if ($RestoreAfterStop -or (-not $graceful)) {
        Invoke-RestoreNativeTaskbar -RestoreExe $RestoreExe
    }
}

function Copy-FileWithRetry {
    param(
        [string]$Source,
        [string]$Destination,
        [int]$MaxAttempts = 5,
        [int]$DelayMs = 250
    )

    for ($attempt = 1; $attempt -le $MaxAttempts; $attempt++) {
        try {
            Copy-Item -LiteralPath $Source -Destination $Destination -Force
            return
        } catch {
            if ($attempt -eq $MaxAttempts) {
                throw
            }
            Write-Host "Destination file busy, retrying ($attempt/$MaxAttempts)..."
            Start-Sleep -Milliseconds $DelayMs
        }
    }
}

function Import-CertToStoreIfMissing {
    param(
        [string]$CerPath,
        [string]$Thumbprint,
        [string]$StoreLocation
    )

    $existing = @(Get-ChildItem -Path $StoreLocation -ErrorAction SilentlyContinue |
        Where-Object { $_.Thumbprint -eq $Thumbprint })
    if ($existing.Count -gt 0) {
        Write-Host "Certificate already trusted in $StoreLocation ($Thumbprint)."
        return
    }

    Import-Certificate -FilePath $CerPath -CertStoreLocation $StoreLocation | Out-Null
    Write-Host "Imported certificate into $StoreLocation ($Thumbprint)."
}

function Remove-MatchingCerts {
    param(
        [string]$StoreLocation,
        [string]$Subject
    )

    $matches = @(Get-ChildItem -Path $StoreLocation -ErrorAction SilentlyContinue |
        Where-Object { $_.Subject -eq $Subject })
    foreach ($c in $matches) {
        Remove-Item -Path $c.PSPath -Force
        Write-Host "Removed certificate from $StoreLocation ($($c.Thumbprint))."
    }
}

function Set-AuraBarAutoStart {
    param(
        [string]$ExePath
    )

    if (-not (Test-Path -LiteralPath $RunRegPath)) {
        New-Item -Path $RunRegPath -Force | Out-Null
    }
    $value = "`"$ExePath`""
    Set-ItemProperty -Path $RunRegPath -Name $RunRegName -Value $value -Type String
    Write-Host "Enabled autostart in $RunRegPath\$RunRegName -> $value"
}

function Remove-AuraBarAutoStart {
    if (-not (Test-Path -LiteralPath $RunRegPath)) {
        return
    }
    $props = Get-ItemProperty -Path $RunRegPath -ErrorAction SilentlyContinue
    if ($null -ne $props -and ($props.PSObject.Properties.Name -contains $RunRegName)) {
        Remove-ItemProperty -Path $RunRegPath -Name $RunRegName -Force
        Write-Host "Removed autostart entry: $RunRegPath\$RunRegName"
    }
}

function New-ShortcutFile {
    param(
        [string]$ShortcutPath,
        [string]$TargetPath,
        [string]$Arguments = '',
        [string]$WorkingDirectory,
        [string]$Description = ''
    )

    $shell = New-Object -ComObject WScript.Shell
    try {
        $shortcut = $shell.CreateShortcut($ShortcutPath)
        $shortcut.TargetPath = $TargetPath
        if ($Arguments) {
            $shortcut.Arguments = $Arguments
        }
        if ($WorkingDirectory) {
            $shortcut.WorkingDirectory = $WorkingDirectory
        }
        if ($Description) {
            $shortcut.Description = $Description
        }
        $shortcut.IconLocation = "$TargetPath,0"
        $shortcut.Save()
    } finally {
        [void][System.Runtime.InteropServices.Marshal]::ReleaseComObject($shell)
    }
}

function Install-StartMenuShortcuts {
    param(
        [string]$ExePath,
        [string]$WorkDir
    )

    if (-not (Test-Path -LiteralPath $StartMenuDir)) {
        New-Item -ItemType Directory -Path $StartMenuDir -Force | Out-Null
    }

    $mainLnk = Join-Path $StartMenuDir 'AuraBar.lnk'
    $restoreLnk = Join-Path $StartMenuDir 'AuraBar — Восстановить панель Windows.lnk'

    New-ShortcutFile `
        -ShortcutPath $mainLnk `
        -TargetPath $ExePath `
        -WorkingDirectory $WorkDir `
        -Description 'AuraBar — плавающая панель задач Windows 11'

    New-ShortcutFile `
        -ShortcutPath $restoreLnk `
        -TargetPath $ExePath `
        -Arguments '--restore' `
        -WorkingDirectory $WorkDir `
        -Description 'Восстановить штатную панель задач Windows'

    Write-Host "Created Start Menu shortcuts in: $StartMenuDir"
}

function Register-UninstallEntry {
    param(
        [string]$ExePath,
        [string]$InstallLocation,
        [string]$UninstallScriptPath,
        [string]$Version
    )

    if (-not (Test-Path -LiteralPath $UninstallRegPath)) {
        New-Item -Path $UninstallRegPath -Force | Out-Null
    }

    $uninstallCmd = "powershell.exe -NoProfile -ExecutionPolicy Bypass -File `"$UninstallScriptPath`" -Uninstall"
    Set-ItemProperty -Path $UninstallRegPath -Name 'DisplayName' -Value 'AuraBar' -Type String
    Set-ItemProperty -Path $UninstallRegPath -Name 'DisplayVersion' -Value $Version -Type String
    Set-ItemProperty -Path $UninstallRegPath -Name 'Publisher' -Value 'AuraBar' -Type String
    Set-ItemProperty -Path $UninstallRegPath -Name 'InstallLocation' -Value $InstallLocation -Type String
    Set-ItemProperty -Path $UninstallRegPath -Name 'DisplayIcon' -Value "$ExePath,0" -Type String
    Set-ItemProperty -Path $UninstallRegPath -Name 'UninstallString' -Value $uninstallCmd -Type String
    Set-ItemProperty -Path $UninstallRegPath -Name 'NoModify' -Value 1 -Type DWord
    Set-ItemProperty -Path $UninstallRegPath -Name 'NoRepair' -Value 1 -Type DWord

    Write-Host "Registered Windows Uninstall entry: $UninstallRegPath"
}

if (-not (Test-IsAdministrator)) {
    Write-Host ""
    Write-Host "ERROR: This script must be run as Administrator." -ForegroundColor Red
    Write-Host "Open PowerShell via 'Run as administrator', then run:"
    if ($Uninstall) {
        $extra = if ($PurgeConfig) { ' -PurgeConfig' } else { '' }
        Write-Host "  powershell -ExecutionPolicy Bypass -File `"$PSCommandPath`" -Uninstall$extra"
    } else {
        Write-Host "  powershell -ExecutionPolicy Bypass -File `"$PSCommandPath`""
    }
    Write-Host ""
    exit 1
}

if ($Uninstall) {
    Write-Host "Uninstalling AuraBar..."
    $restoreCandidate = if (Test-Path -LiteralPath $TargetExe) {
        $TargetExe
    } elseif ($BuiltExe -and (Test-Path -LiteralPath $BuiltExe)) {
        $BuiltExe
    } else {
        $null
    }

    Stop-RunningAuraBar -RestoreExe $restoreCandidate -RestoreAfterStop -RestoreIfNotRunning
    Remove-AuraBarAutoStart

    if (Test-Path -LiteralPath $StartMenuDir) {
        Remove-Item -LiteralPath $StartMenuDir -Recurse -Force
        Write-Host "Removed Start Menu shortcuts: $StartMenuDir"
    }

    if (Test-Path -LiteralPath $UninstallRegPath) {
        Remove-Item -LiteralPath $UninstallRegPath -Recurse -Force
        Write-Host "Removed Uninstall registry entry: $UninstallRegPath"
    }

    if (Test-Path -LiteralPath $InstallDir) {
        $currentLocation = (Get-Location).Path
        $normalizedInstall = $InstallDir.TrimEnd('\')
        if ($currentLocation -ieq $normalizedInstall -or $currentLocation.StartsWith("$normalizedInstall\", [System.StringComparison]::OrdinalIgnoreCase)) {
            Set-Location -LiteralPath $env:TEMP
        }
        Remove-Item -LiteralPath $InstallDir -Recurse -Force
        Write-Host "Removed directory: $InstallDir"
    } else {
        Write-Host "Directory not found (already removed): $InstallDir"
    }

    Remove-MatchingCerts -StoreLocation 'Cert:\LocalMachine\My' -Subject $CertSubject
    Remove-MatchingCerts -StoreLocation 'Cert:\LocalMachine\TrustedPublisher' -Subject $CertSubject
    Remove-MatchingCerts -StoreLocation 'Cert:\LocalMachine\Root' -Subject $CertSubject

    if ($PurgeConfig) {
        if ($ConfigDir -and (Test-Path -LiteralPath $ConfigDir)) {
            Remove-Item -LiteralPath $ConfigDir -Recurse -Force
            Write-Host "Removed user configuration and logs: $ConfigDir"
        } else {
            Write-Host "User configuration directory not found: $ConfigDir"
        }
    } elseif ($ConfigDir -and (Test-Path -LiteralPath $ConfigDir)) {
        Write-Host "Preserved user configuration in $ConfigDir (pass -PurgeConfig with -Uninstall to delete it)."
    }

    Write-Host ""
    Write-Host "Uninstall complete." -ForegroundColor Green
    exit 0
}

if ($PurgeConfig) {
    Write-Warning "-PurgeConfig is only used together with -Uninstall; ignoring during installation."
}

if (-not $RepoRoot -or -not $BuiltExe) {
    throw "Cannot locate AuraBar repository root (Cargo.toml) relative to '$PSScriptRoot'. Run scripts\install-uiaccess.ps1 from the repository."
}

$AppVersion = Get-CargoPackageVersion -RootDir $RepoRoot

# 1. Build the release binary with --features uiaccess unless -SkipBuild is set.
if ($SkipBuild) {
    Write-Host "Skipping cargo build (-SkipBuild)."
} else {
    $cargoCmd = Get-Command 'cargo' -ErrorAction SilentlyContinue
    $cargoExe = if ($cargoCmd) {
        $cargoCmd.Source
    } else {
        Join-Path $env:USERPROFILE '.cargo\bin\cargo.exe'
    }

    if (-not (Test-Path -LiteralPath $cargoExe)) {
        throw "cargo.exe not found. Ensure Rust/Cargo is installed and on PATH."
    }

    Write-Host "Building release binary with uiaccess manifest..."
    Push-Location $RepoRoot
    try {
        & $cargoExe build --release --target x86_64-pc-windows-msvc --features uiaccess
        if ($LASTEXITCODE -ne 0) {
            throw "cargo build failed with exit code $LASTEXITCODE."
        }
    } finally {
        Pop-Location
    }
}

if (-not (Test-Path -LiteralPath $BuiltExe)) {
    throw "Expected built executable not found: $BuiltExe"
}

# 2. Find or create the local self-signed Code Signing certificate.
$now = Get-Date
$cert = Get-ChildItem -Path 'Cert:\LocalMachine\My' |
    Where-Object {
        $_.Subject -eq $CertSubject -and
        $_.HasPrivateKey -eq $true -and
        $_.NotAfter -gt $now -and
        @($_.EnhancedKeyUsageList | Where-Object { $_.ObjectId -eq '1.3.6.1.5.5.7.3.3' }).Count -gt 0
    } |
    Sort-Object -Property NotAfter -Descending |
    Select-Object -First 1

if ($null -eq $cert) {
    $staleWithoutKey = @(Get-ChildItem -Path 'Cert:\LocalMachine\My' -ErrorAction SilentlyContinue |
        Where-Object { $_.Subject -eq $CertSubject -and $_.HasPrivateKey -ne $true })
    foreach ($broken in $staleWithoutKey) {
        Write-Host "Removing certificate without private key from Cert:\LocalMachine\My ($($broken.Thumbprint))..."
        Remove-Item -Path $broken.PSPath -Force
    }

    Write-Host "Creating self-signed Code Signing certificate ($CertSubject)..."
    $cert = New-SelfSignedCertificate `
        -Type CodeSigningCert `
        -Subject $CertSubject `
        -CertStoreLocation 'Cert:\LocalMachine\My' `
        -HashAlgorithm SHA256 `
        -KeyAlgorithm RSA `
        -KeyLength 2048 `
        -NotAfter $now.AddYears(5)
    Write-Host "Created certificate: $($cert.Thumbprint)"
} else {
    Write-Host "Reusing existing certificate: $($cert.Thumbprint)"
}

# 3. Trust the public certificate in LocalMachine\Root and LocalMachine\TrustedPublisher.
$tempCer = Join-Path ([System.IO.Path]::GetTempPath()) ("aurabar-uiaccess-" + [guid]::NewGuid().ToString('N') + '.cer')
try {
    Export-Certificate -Cert $cert -FilePath $tempCer -Type CERT | Out-Null
    Import-CertToStoreIfMissing -CerPath $tempCer -Thumbprint $cert.Thumbprint -StoreLocation 'Cert:\LocalMachine\Root'
    Import-CertToStoreIfMissing -CerPath $tempCer -Thumbprint $cert.Thumbprint -StoreLocation 'Cert:\LocalMachine\TrustedPublisher'
} finally {
    if (Test-Path -LiteralPath $tempCer) {
        Remove-Item -LiteralPath $tempCer -Force -ErrorAction SilentlyContinue
    }
}

# 4. Safely stop any running instance, restore native taskbar if needed, and copy files.
$restoreCandidate = if (Test-Path -LiteralPath $TargetExe) { $TargetExe } else { $BuiltExe }
Stop-RunningAuraBar -RestoreExe $restoreCandidate -RestoreAfterStop

if (-not (Test-Path -LiteralPath $InstallDir)) {
    New-Item -ItemType Directory -Path $InstallDir -Force | Out-Null
}

Copy-FileWithRetry -Source $BuiltExe -Destination $TargetExe
Write-Host "Copied executable to: $TargetExe"

if ($PSCommandPath -and (-not ($PSCommandPath -ieq $UninstallScript))) {
    Copy-Item -LiteralPath $PSCommandPath -Destination $UninstallScript -Force
    Write-Host "Copied uninstaller script to: $UninstallScript"
}

# 5. Sign and verify the installed binary (retry on transient AV file locks such as 360 Total Security / Defender).
Write-Host "Signing $TargetExe..."
$maxSignAttempts = 5
$signRetryDelayMs = 400
$signResult = $null
$lastSignError = $null
for ($attempt = 1; $attempt -le $maxSignAttempts; $attempt++) {
    $lastSignError = $null
    try {
        $signResult = Set-AuthenticodeSignature -FilePath $TargetExe -Certificate $cert -HashAlgorithm SHA256
    } catch {
        $signResult = $null
        $lastSignError = $_.Exception.Message
    }

    if ($null -ne $signResult -and $signResult.Status -eq 'Valid') {
        break
    }

    if ($attempt -lt $maxSignAttempts) {
        $statusText = if ($null -ne $signResult) {
            "$($signResult.Status) ($($signResult.StatusMessage))"
        } else {
            $lastSignError
        }
        Write-Host "Signing attempt $attempt/$maxSignAttempts did not return Valid ($statusText); retrying in ${signRetryDelayMs}ms..."
        Start-Sleep -Milliseconds $signRetryDelayMs
    }
}

if ($null -eq $signResult) {
    throw "Set-AuthenticodeSignature failed for $TargetExe after $maxSignAttempts attempts: $lastSignError"
}
if ($signResult.Status -ne 'Valid') {
    throw "Set-AuthenticodeSignature failed for $TargetExe after $maxSignAttempts attempts. Status: $($signResult.Status) ($($signResult.StatusMessage))"
}

$signature = Get-AuthenticodeSignature -FilePath $TargetExe
if ($signature.Status -ne 'Valid') {
    throw "Signature verification failed for $TargetExe. Status: $($signature.Status) ($($signature.StatusMessage))"
}
Write-Host "Signature verified: Valid (Thumbprint: $($cert.Thumbprint))" -ForegroundColor Green

# 6. Create Start Menu shortcuts and register Windows Uninstall entry.
Install-StartMenuShortcuts -ExePath $TargetExe -WorkDir $InstallDir
Register-UninstallEntry `
    -ExePath $TargetExe `
    -InstallLocation $InstallDir `
    -UninstallScriptPath $UninstallScript `
    -Version $AppVersion

# 7. Optional autostart registration.
if ($AutoStart) {
    Set-AuraBarAutoStart -ExePath $TargetExe
}

# 8. Optional launch via explorer.exe to run in the non-elevated user session with UIAccess.
if ($Launch) {
    Write-Host "Launching AuraBar via explorer.exe (non-elevated user session)..."
    try {
        Start-Process -FilePath 'explorer.exe' -ArgumentList "`"$TargetExe`""
    } catch {
        Write-Warning "Failed to delegate launch via explorer.exe: $($_.Exception.Message)"
        Write-Host "Launch AuraBar manually from a NORMAL (non-elevated) PowerShell:"
        Write-Host "  Start-Process `"$TargetExe`""
    }
}

Write-Host ""
Write-Host "Installation complete! (AuraBar $AppVersion)" -ForegroundColor Green
if (-not $Launch) {
    Write-Host "Launch AuraBar from a NORMAL (non-elevated) PowerShell, Start Menu, Win+R, or Explorer:"
    Write-Host "  Start-Process `"$TargetExe`""
    Write-Host "  (Use Start-Process / ShellExecute, not '&', because CreateProcess rejects uiAccess=`"true`" with error 740.)"
}
Write-Host ""
Write-Host "Useful CLI commands (from a normal PowerShell):"
Write-Host "  Start-Process `"$TargetExe`" -ArgumentList '--check-env' -Wait"
Write-Host "  Start-Process `"$TargetExe`" -ArgumentList '--autostart','status' -Wait"
Write-Host "  Start-Process `"$TargetExe`" -ArgumentList '--restore' -Wait"
Write-Host ""
Write-Host "To uninstall later (as Administrator, or via Windows Installed Apps):"
Write-Host "  powershell -ExecutionPolicy Bypass -File `"$UninstallScript`" -Uninstall"
Write-Host "  (Add -PurgeConfig to also delete %APPDATA%\AuraBar)"
Write-Host ""
