<#
.SYNOPSIS
    Local UIAccess signing and cleanup helper bundled inside the AuraBar Inno Setup installer.

.DESCRIPTION
    Supports three modes without requiring Rust, Cargo, or the source repository:
      - PreInstall:       Stops a running aurabar.exe safely and restores the native Windows taskbar.
      - Sign:             Finds/creates CN=AuraBar Local UIAccess cert, trusts it in LocalMachine stores,
                          and signs TargetExe with SHA256 Authenticode (with AV-lock retries).
      - UninstallCleanup: Restores native taskbar, stops running aurabar.exe, removes HKCU autostart
                          entry and local UIAccess certificates. Preserves %APPDATA%\AuraBar unless
                          -PurgeConfig is specified.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [ValidateSet('PreInstall', 'Sign', 'UninstallCleanup')]
    [string]$Mode,

    [string]$TargetExe,

    [switch]$PurgeConfig
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$CertSubject = 'CN=AuraBar Local UIAccess'
$RunRegPath = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
$RunRegName = 'AuraBar'
$DefaultExePath = 'C:\Program Files\AuraBar\aurabar.exe'
$ConfigDir = if ($env:APPDATA) { Join-Path $env:APPDATA 'AuraBar' } else { $null }

function Test-IsAdministrator {
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    $principal = New-Object Security.Principal.WindowsPrincipal($identity)
    return $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
}

function Resolve-RestoreExe {
    param(
        [string]$ExplicitPath
    )

    if ($ExplicitPath -and (Test-Path -LiteralPath $ExplicitPath)) {
        return $ExplicitPath
    }

    $running = @(Get-Process -Name 'aurabar' -ErrorAction SilentlyContinue)
    foreach ($proc in $running) {
        try {
            if ($proc.Path -and (Test-Path -LiteralPath $proc.Path)) {
                return $proc.Path
            }
        } catch {
            # Process path may not be accessible if exiting.
        }
    }

    if ($PSScriptRoot) {
        $sibling = Join-Path $PSScriptRoot 'aurabar.exe'
        if (Test-Path -LiteralPath $sibling) {
            return $sibling
        }
    }

    if (Test-Path -LiteralPath $DefaultExePath) {
        return $DefaultExePath
    }

    return $null
}

function Invoke-RestoreNativeTaskbar {
    param(
        [string]$RestoreExe
    )

    if (-not $RestoreExe -or -not (Test-Path -LiteralPath $RestoreExe)) {
        return
    }

    try {
        Write-Host "Restoring native Windows taskbar via --restore ($RestoreExe)..."
        Start-Process -FilePath $RestoreExe -ArgumentList '--restore' -WindowStyle Hidden -Wait
    } catch {
        Write-Warning "Failed to invoke --restore on '$RestoreExe': $($_.Exception.Message)"
    }
}

function Stop-RunningAuraBar {
    param(
        [string]$RestoreExe,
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
    if (-not ('AuraBarHelperNativeMethods' -as [type])) {
        Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;

public static class AuraBarHelperNativeMethods {
    [DllImport("user32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    public static extern IntPtr FindWindowW(string lpClassName, string lpWindowName);

    [DllImport("user32.dll", SetLastError = true)]
    public static extern bool PostMessageW(IntPtr hWnd, uint Msg, IntPtr wParam, IntPtr lParam);
}
'@
    }

    $WM_CLOSE = [uint32]0x0010
    $coordHwnd = [AuraBarHelperNativeMethods]::FindWindowW('AuraBarCoordinatorWindow', $null)
    if ($coordHwnd -ne [IntPtr]::Zero) {
        [void][AuraBarHelperNativeMethods]::PostMessageW($coordHwnd, $WM_CLOSE, [IntPtr]::Zero, [IntPtr]::Zero)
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
        foreach ($proc in $remaining) {
            try {
                Stop-Process -Id $proc.Id -Force -ErrorAction Stop
                $null = $proc.WaitForExit(3000)
            } catch {
                # Ignore race if the process exited between Get-Process and Stop-Process.
            }
        }
    }

    Invoke-RestoreNativeTaskbar -RestoreExe $RestoreExe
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
    foreach ($certItem in $matches) {
        Remove-Item -Path $certItem.PSPath -Force
        Write-Host "Removed certificate from $StoreLocation ($($certItem.Thumbprint))."
    }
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

function Invoke-SignTargetExe {
    param(
        [string]$ExePath
    )

    if (-not (Test-IsAdministrator)) {
        throw "Mode 'Sign' requires Administrator privileges."
    }

    if (-not $ExePath) {
        throw "Parameter -TargetExe is required in Sign mode."
    }

    if (-not (Test-Path -LiteralPath $ExePath)) {
        throw "Target executable not found: $ExePath"
    }

    $now = Get-Date
    $cert = Get-ChildItem -Path 'Cert:\LocalMachine\My' -ErrorAction SilentlyContinue |
        Where-Object {
            $_.Subject -eq $CertSubject -and
            $_.HasPrivateKey -eq $true -and
            $_.NotAfter -gt $now -and
            @($_.EnhancedKeyUsageList | Where-Object { $_.ObjectId -eq '1.3.6.1.5.5.7.3.3' }).Count -gt 0
        } |
        Sort-Object -Property NotAfter -Descending |
        Select-Object -First 1

    if ($null -eq $cert) {
        $brokenCerts = @(Get-ChildItem -Path 'Cert:\LocalMachine\My' -ErrorAction SilentlyContinue |
            Where-Object { $_.Subject -eq $CertSubject -and $_.HasPrivateKey -ne $true })
        foreach ($broken in $brokenCerts) {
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

    Write-Host "Signing $ExePath..."
    $maxAttempts = 5
    $retryDelayMs = 400
    $signResult = $null
    $lastError = $null

    for ($attempt = 1; $attempt -le $maxAttempts; $attempt++) {
        $lastError = $null
        try {
            $signResult = Set-AuthenticodeSignature -FilePath $ExePath -Certificate $cert -HashAlgorithm SHA256
        } catch {
            $signResult = $null
            $lastError = $_.Exception.Message
        }

        if ($null -ne $signResult -and $signResult.Status -eq 'Valid') {
            break
        }

        if ($attempt -lt $maxAttempts) {
            $statusText = if ($null -ne $signResult) {
                "$($signResult.Status) ($($signResult.StatusMessage))"
            } else {
                $lastError
            }
            Write-Host "Signing attempt $attempt/$maxAttempts did not return Valid ($statusText); retrying in ${retryDelayMs}ms..."
            Start-Sleep -Milliseconds $retryDelayMs
        }
    }

    if ($null -eq $signResult) {
        throw "Set-AuthenticodeSignature failed for '$ExePath' after $maxAttempts attempts: $lastError"
    }
    if ($signResult.Status -ne 'Valid') {
        throw "Set-AuthenticodeSignature failed for '$ExePath' after $maxAttempts attempts. Status: $($signResult.Status) ($($signResult.StatusMessage))"
    }

    $verified = Get-AuthenticodeSignature -FilePath $ExePath
    if ($verified.Status -ne 'Valid') {
        throw "Signature verification failed for '$ExePath'. Status: $($verified.Status) ($($verified.StatusMessage))"
    }

    Write-Host "Signature verified: Valid (Thumbprint: $($cert.Thumbprint))"
}

function Invoke-UninstallCleanup {
    param(
        [string]$ExplicitExe,
        [switch]$RemoveUserConfig
    )

    if (-not (Test-IsAdministrator)) {
        throw "Mode 'UninstallCleanup' requires Administrator privileges."
    }

    $restoreExe = Resolve-RestoreExe -ExplicitPath $ExplicitExe
    Stop-RunningAuraBar -RestoreExe $restoreExe -RestoreIfNotRunning
    Remove-AuraBarAutoStart

    Remove-MatchingCerts -StoreLocation 'Cert:\CurrentUser\My' -Subject $CertSubject
    Remove-MatchingCerts -StoreLocation 'Cert:\LocalMachine\My' -Subject $CertSubject
    Remove-MatchingCerts -StoreLocation 'Cert:\LocalMachine\TrustedPublisher' -Subject $CertSubject
    Remove-MatchingCerts -StoreLocation 'Cert:\LocalMachine\Root' -Subject $CertSubject

    if ($RemoveUserConfig) {
        if ($ConfigDir -and (Test-Path -LiteralPath $ConfigDir)) {
            Remove-Item -LiteralPath $ConfigDir -Recurse -Force
            Write-Host "Removed user configuration directory: $ConfigDir"
        }
    } elseif ($ConfigDir -and (Test-Path -LiteralPath $ConfigDir)) {
        Write-Host "Preserved user configuration directory: $ConfigDir"
    }
}

try {
    switch ($Mode) {
        'PreInstall' {
            $restoreExe = Resolve-RestoreExe -ExplicitPath $TargetExe
            Stop-RunningAuraBar -RestoreExe $restoreExe
        }
        'Sign' {
            Invoke-SignTargetExe -ExePath $TargetExe
        }
        'UninstallCleanup' {
            Invoke-UninstallCleanup -ExplicitExe $TargetExe -RemoveUserConfig:$PurgeConfig
        }
    }
    exit 0
} catch {
    [Console]::Error.WriteLine("ERROR: $($_.Exception.Message)")
    exit 1
}
