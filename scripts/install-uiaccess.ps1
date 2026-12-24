<#
.SYNOPSIS
    Builds AuraBar with uiAccess="true", signs it with a local self-signed certificate,
    and installs it into C:\Program Files\AuraBar so Windows 11 places it in ZBID_UIACCESS
    above Task View (Win+Tab).

.DESCRIPTION
    Uses only built-in Windows PowerShell cmdlets (no Windows SDK / signtool.exe required).
    Must be run from an elevated (Administrator) PowerShell session.
    Run the installed aurabar.exe afterwards from a normal (non-elevated) user session.

.PARAMETER Uninstall
    Stops AuraBar, removes the installation folder, and deletes the local
    "CN=AuraBar Local UIAccess" certificate from LocalMachine\My, Root, and TrustedPublisher.

.PARAMETER InstallDir
    Target directory under Program Files. Defaults to "C:\Program Files\AuraBar".
#>
[CmdletBinding()]
param(
    [switch]$Uninstall,
    [string]$InstallDir = 'C:\Program Files\AuraBar'
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$CertSubject = 'CN=AuraBar Local UIAccess'
$TargetExe = Join-Path $InstallDir 'aurabar.exe'
$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$BuiltExe = Join-Path $RepoRoot 'target\x86_64-pc-windows-msvc\release\aurabar.exe'

function Test-IsAdministrator {
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    $principal = New-Object Security.Principal.WindowsPrincipal($identity)
    return $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
}

function Stop-RunningAuraBar {
    param(
        [string]$RestoreExe
    )

    $procs = @(Get-Process -Name 'aurabar' -ErrorAction SilentlyContinue)
    if ($procs.Count -eq 0) {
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

    $deadline = (Get-Date).AddSeconds(3)
    while ((Get-Date) -lt $deadline) {
        $remaining = @(Get-Process -Name 'aurabar' -ErrorAction SilentlyContinue)
        if ($remaining.Count -eq 0) {
            Write-Host "AuraBar exited gracefully."
            return
        }
        Start-Sleep -Milliseconds 100
    }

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

    if ($RestoreExe -and (Test-Path -LiteralPath $RestoreExe)) {
        Write-Host "Restoring native Windows taskbar..."
        Start-Process -FilePath $RestoreExe -ArgumentList '--restore' -Wait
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

if (-not (Test-IsAdministrator)) {
    Write-Host ""
    Write-Host "ERROR: This script must be run as Administrator." -ForegroundColor Red
    Write-Host "Open PowerShell via 'Run as administrator', then run:"
    if ($Uninstall) {
        Write-Host "  powershell -ExecutionPolicy Bypass -File `"$PSCommandPath`" -Uninstall"
    } else {
        Write-Host "  powershell -ExecutionPolicy Bypass -File `"$PSCommandPath`""
    }
    Write-Host ""
    exit 1
}

if ($Uninstall) {
    Write-Host "Uninstalling AuraBar UIAccess build..."
    $restoreCandidate = if (Test-Path -LiteralPath $TargetExe) { $TargetExe } else { $BuiltExe }
    Stop-RunningAuraBar -RestoreExe $restoreCandidate

    if (Test-Path -LiteralPath $InstallDir) {
        Remove-Item -LiteralPath $InstallDir -Recurse -Force
        Write-Host "Removed directory: $InstallDir"
    } else {
        Write-Host "Directory not found (already removed): $InstallDir"
    }

    Remove-MatchingCerts -StoreLocation 'Cert:\LocalMachine\My' -Subject $CertSubject
    Remove-MatchingCerts -StoreLocation 'Cert:\LocalMachine\TrustedPublisher' -Subject $CertSubject
    Remove-MatchingCerts -StoreLocation 'Cert:\LocalMachine\Root' -Subject $CertSubject

    Write-Host ""
    Write-Host "Uninstall complete." -ForegroundColor Green
    exit 0
}

# 1. Locate cargo and build the release binary with --features uiaccess.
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

if (-not (Test-Path -LiteralPath $BuiltExe)) {
    throw "Expected built executable not found: $BuiltExe"
}

# 2. Find or create the local self-signed Code Signing certificate.
$now = Get-Date
$cert = Get-ChildItem -Path 'Cert:\LocalMachine\My' |
    Where-Object {
        $_.Subject -eq $CertSubject -and
        $_.HasPrivateKey -and
        $_.NotAfter -gt $now -and
        @($_.EnhancedKeyUsageList | Where-Object { $_.ObjectId -eq '1.3.6.1.5.5.7.3.3' }).Count -gt 0
    } |
    Sort-Object -Property NotAfter -Descending |
    Select-Object -First 1

if ($null -eq $cert) {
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

# 4. Stop any running instance and copy the new binary into Program Files.
$restoreCandidate = if (Test-Path -LiteralPath $TargetExe) { $TargetExe } else { $BuiltExe }
Stop-RunningAuraBar -RestoreExe $restoreCandidate

if (-not (Test-Path -LiteralPath $InstallDir)) {
    New-Item -ItemType Directory -Path $InstallDir -Force | Out-Null
}
Copy-Item -LiteralPath $BuiltExe -Destination $TargetExe -Force
Write-Host "Copied executable to: $TargetExe"

# 5. Sign and verify the installed binary.
Write-Host "Signing $TargetExe..."
$null = Set-AuthenticodeSignature -FilePath $TargetExe -Certificate $cert -HashAlgorithm SHA256

$signature = Get-AuthenticodeSignature -FilePath $TargetExe
if ($signature.Status -ne 'Valid') {
    throw "Signature verification failed for $TargetExe. Status: $($signature.Status) ($($signature.StatusMessage))"
}
Write-Host "Signature verified: Valid (Thumbprint: $($cert.Thumbprint))" -ForegroundColor Green

Write-Host ""
Write-Host "Installation complete! Launch AuraBar from a NORMAL (non-elevated) PowerShell, Win+R, or Explorer:" -ForegroundColor Green
Write-Host "  Start-Process `"$TargetExe`""
Write-Host "  (Use Start-Process / ShellExecute, not '&', because CreateProcess rejects uiAccess=`"true`" with error 740.)"
Write-Host ""
Write-Host "To check environment / UIAccess status:"
Write-Host "  Start-Process `"$TargetExe`" -ArgumentList '--check-env'"
Write-Host "  (Note: the release GUI subsystem binary does not attach to a parent console; for console output, run '--check-env' on a regular debug build via 'cargo run -- --check-env'.)"
Write-Host ""
Write-Host "To remove the installed binary and local certificate later (as Administrator):"
Write-Host "  & `"$PSCommandPath`" -Uninstall"
Write-Host ""
