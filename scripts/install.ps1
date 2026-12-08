<#
.SYNOPSIS
    PageVM one-line installer for Windows (x86_64).
.EXAMPLE
    irm https://raw.githubusercontent.com/yichen11818/pagevm/main/scripts/install.ps1 | iex
.EXAMPLE
    $env:PAGEVM_VERSION = "v0.2.0"; irm https://raw.githubusercontent.com/yichen11818/pagevm/main/scripts/install.ps1 | iex
#>
param(
    [string]$Version = $env:PAGEVM_VERSION,
    [string]$InstallDir = $(if ($env:PAGEVM_INSTALL_DIR) { $env:PAGEVM_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA "Programs\pagevm\bin" }),
    [switch]$SkipVerify,
    [switch]$NoModifyPath
)

$ErrorActionPreference = "Stop"
$Repo = "yichen11818/pagevm"
$Asset = "pagevm-windows-x86_64.zip"

if (-not [Environment]::Is64BitOperatingSystem) {
    throw "PageVM prebuilt Windows binaries require 64-bit Windows (x86_64)."
}

try {
    [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12 -bor [Net.ServicePointManager]::SecurityProtocol
} catch {}

if ([string]::IsNullOrWhiteSpace($Version)) {
    $req = [System.Net.HttpWebRequest]::Create("https://github.com/$Repo/releases/latest")
    $req.AllowAutoRedirect = $false
    $req.UserAgent = "pagevm-installer"
    try {
        $resp = $req.GetResponse()
        $loc = $resp.Headers["Location"]
        $resp.Close()
    } catch [System.Net.WebException] {
        $loc = $_.Exception.Response.Headers["Location"]
        if ($_.Exception.Response) { $_.Exception.Response.Close() }
    }
    if ([string]::IsNullOrWhiteSpace($loc) -or $loc -notmatch '/tag/(v[^/]+)$') {
        throw "Failed to resolve latest release tag. Set `$env:PAGEVM_VERSION = 'v0.2.0' and retry."
    }
    $Version = $Matches[1]
}

$BaseUrl = "https://github.com/$Repo/releases/download/$Version"
$TmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("pagevm_install_" + [Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Path $TmpDir -Force | Out-Null

try {
    $ZipPath = Join-Path $TmpDir $Asset
    Write-Host "Installing PageVM $Version ($Asset)..." -ForegroundColor Cyan
    Invoke-WebRequest -Uri "$BaseUrl/$Asset" -OutFile $ZipPath -UseBasicParsing

    if (-not $SkipVerify -and $env:PAGEVM_SKIP_VERIFY -ne "1") {
        $SumsPath = Join-Path $TmpDir "SHA256SUMS.txt"
        Invoke-WebRequest -Uri "$BaseUrl/SHA256SUMS.txt" -OutFile $SumsPath -UseBasicParsing
        $Expected = $null
        foreach ($line in Get-Content -Path $SumsPath) {
            if ($line -match '^\s*([0-9a-fA-F]{64})\s+\*?(.+?)\s*$') {
                if ($Matches[2] -eq $Asset) {
                    $Expected = $Matches[1].ToLowerInvariant()
                    break
                }
            }
        }
        if (-not $Expected) {
            throw "Checksum entry for $Asset not found in SHA256SUMS.txt."
        }
        $Actual = (Get-FileHash -Path $ZipPath -Algorithm SHA256).Hash.ToLowerInvariant()
        if ($Expected -ne $Actual) {
            throw "SHA-256 mismatch for $Asset (expected $Expected, got $Actual)."
        }
        Write-Host "OK SHA-256 verified ($Actual)" -ForegroundColor Green
    }

    Expand-Archive -Path $ZipPath -DestinationPath $TmpDir -Force
    New-Item -ItemType Directory -Path $InstallDir -Force | Out-Null
    $DestExe = Join-Path $InstallDir "pagevm.exe"
    Copy-Item -Path (Join-Path $TmpDir "pagevm.exe") -Destination $DestExe -Force

    if (-not $NoModifyPath) {
        $UserPath = [Environment]::GetEnvironmentVariable("Path", "User")
        $Entries = @()
        if ($UserPath) { $Entries = $UserPath -split ';' | Where-Object { $_ -ne '' } }
        $NormTarget = $InstallDir.TrimEnd('\').ToLowerInvariant()
        $Exists = $false
        foreach ($e in $Entries) {
            if ($e.TrimEnd('\').ToLowerInvariant() -eq $NormTarget) {
                $Exists = $true
                break
            }
        }
        if (-not $Exists) {
            $NewPath = if ($UserPath) { "$UserPath;$InstallDir" } else { $InstallDir }
            [Environment]::SetEnvironmentVariable("Path", $NewPath, "User")
            Write-Host "Added $InstallDir to your User PATH (restart terminal to pick it up)." -ForegroundColor Yellow
        }
    }

    $VerOut = & $DestExe --version
    Write-Host "OK Installed $VerOut -> $DestExe" -ForegroundColor Green
    Write-Host "Run 'pagevm --help' to get started."
} finally {
    Remove-Item -Path $TmpDir -Recurse -Force -ErrorAction SilentlyContinue
}
