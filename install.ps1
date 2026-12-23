<#
.SYNOPSIS
Installs antigravity-firstping for the current Windows user (no Administrator privileges required).

.DESCRIPTION
Downloads the prebuilt Windows release zip matching the host architecture (x86_64 or aarch64),
verifies its SHA-256 checksum against SHA256SUMS.txt, and installs antigravity-firstping.exe into
%LOCALAPPDATA%\Programs\antigravity-firstping by default. Falls back to `cargo build --release --locked`
when -FromSource is passed or no matching release archive is published yet.

.EXAMPLE
.\install.ps1
.EXAMPLE
.\install.ps1 -Version v0.3.0
.EXAMPLE
.\install.ps1 -FromSource
.EXAMPLE
.\install.ps1 -DryRun
#>
[CmdletBinding()]
param(
    [string]$Dir = "",
    [string]$Version = "latest",
    [switch]$FromSource,
    [switch]$DryRun,
    [switch]$Help
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$Repo = "raydenhui/antigravity-firstping"
$BinName = "antigravity-firstping"
$ExeName = "$BinName.exe"

if ($Help) {
    Write-Host "Usage: install.ps1 [-Dir PATH] [-Version TAG] [-FromSource] [-DryRun]"
    Write-Host "Installs $ExeName to %LOCALAPPDATA%\Programs\$BinName (no Administrator required)."
    exit 0
}

try {
    [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12 -bor [Net.ServicePointManager]::SecurityProtocol
} catch {
    # PowerShell 7+ manages TLS automatically.
}

if ([string]::IsNullOrWhiteSpace($Dir)) {
    $localAppData = if ($env:LOCALAPPDATA) { $env:LOCALAPPDATA } else { Join-Path $HOME "AppData\Local" }
    $Dir = Join-Path $localAppData "Programs\$BinName"
}

$archRaw = if ($env:PROCESSOR_ARCHITECTURE) {
    $env:PROCESSOR_ARCHITECTURE
} else {
    [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString()
}

switch -Regex ($archRaw) {
    '^(AMD64|X64|x86_64)$' { $Arch = 'x86_64' }
    '^(ARM64|Arm64|aarch64)$' { $Arch = 'aarch64' }
    default { throw "Unsupported CPU architecture '$archRaw'." }
}

$TargetExe = Join-Path $Dir $ExeName
Write-Host "Target: $TargetExe (windows/$Arch, version=$Version)"
if ($DryRun) {
    Write-Host "[dry-run] Would install $ExeName without modifying disk."
    exit 0
}

New-Item -ItemType Directory -Path $Dir -Force | Out-Null

function Install-FromSource {
    $cargoBin = Join-Path $HOME ".cargo\bin"
    if ((Test-Path $cargoBin) -and -not (($env:PATH -split ';') -contains $cargoBin)) {
        $env:PATH = "$cargoBin;$env:PATH"
    }
    if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
        throw "cargo not found in PATH to build from source. Install Rust from https://rustup.rs or download a prebuilt release."
    }

    $srcDir = ""
    $cleanupDir = ""
    try {
        if ((Test-Path ".\Cargo.toml") -and (Select-String -Path ".\Cargo.toml" -SimpleMatch 'name = "antigravity-firstping"' -Quiet)) {
            $srcDir = (Get-Location).Path
        } else {
            if (-not (Get-Command git -ErrorAction SilentlyContinue)) {
                throw "git is required to clone $Repo when building from source."
            }
            $cleanupDir = Join-Path ([System.IO.Path]::GetTempPath()) ("firstping-src-" + [System.Guid]::NewGuid().ToString("N"))
            New-Item -ItemType Directory -Path $cleanupDir -Force | Out-Null
            $srcDir = Join-Path $cleanupDir "repo"
            & git clone --depth 1 "https://github.com/$Repo.git" $srcDir
            if ($LASTEXITCODE -ne 0) {
                throw "git clone failed with exit code $LASTEXITCODE"
            }
        }

        Write-Host "Building release binary from source..."
        Push-Location $srcDir
        try {
            & cargo build --release --locked
            if ($LASTEXITCODE -ne 0) {
                throw "cargo build --release --locked failed with exit code $LASTEXITCODE"
            }
        } finally {
            Pop-Location
        }

        $builtExe = Join-Path $srcDir "target\release\$ExeName"
        Copy-Item -Path $builtExe -Destination $TargetExe -Force
    } finally {
        if ($cleanupDir -and (Test-Path $cleanupDir)) {
            Remove-Item -Path $cleanupDir -Recurse -Force -ErrorAction SilentlyContinue
        }
    }
}

function Install-FromRelease {
    $tmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("firstping-dl-" + [System.Guid]::NewGuid().ToString("N"))
    New-Item -ItemType Directory -Path $tmpDir -Force | Out-Null
    try {
        $sumsPath = Join-Path $tmpDir "SHA256SUMS.txt"
        if ($Version -eq "latest") {
            $dlBase = "https://github.com/$Repo/releases/latest/download"
        } else {
            $dlBase = "https://github.com/$Repo/releases/download/$Version"
        }

        $sumUrl = "$dlBase/SHA256SUMS.txt"
        try {
            Invoke-WebRequest -UseBasicParsing -Uri $sumUrl -OutFile $sumsPath
        } catch {
            return $false
        }

        $lines = Get-Content -Path $sumsPath
        $archiveName = $null
        $expectedHash = $null
        $suffix = "-windows-$Arch.zip"
        $exactName = "$BinName-$Version-windows-$Arch.zip"

        foreach ($line in $lines) {
            $trimmed = $line.Trim()
            if (-not $trimmed) { continue }
            $parts = $trimmed -split '\s+', 2
            if ($parts.Count -lt 2) { continue }
            $hash = $parts[0].Trim().ToLowerInvariant()
            $file = $parts[1].Trim().TrimStart('*')
            if (($Version -eq "latest" -and $file.EndsWith($suffix)) -or ($Version -ne "latest" -and $file -eq $exactName)) {
                $expectedHash = $hash
                $archiveName = $file
                break
            }
        }

        if (-not $archiveName -or -not $expectedHash) {
            return $false
        }

        $zipPath = Join-Path $tmpDir $archiveName
        $zipUrl = "$dlBase/$archiveName"
        Write-Host "Downloading $archiveName..."
        try {
            Invoke-WebRequest -UseBasicParsing -Uri $zipUrl -OutFile $zipPath
        } catch {
            return $false
        }

        $actualHash = (Get-FileHash -Algorithm SHA256 -Path $zipPath).Hash.ToLowerInvariant()
        if ($actualHash -ne $expectedHash) {
            throw "SHA-256 checksum mismatch for $archiveName (expected $expectedHash, got $actualHash)."
        }

        $extractDir = Join-Path $tmpDir "extract"
        Expand-Archive -Path $zipPath -DestinationPath $extractDir -Force
        $extractedExe = Join-Path $extractDir $ExeName
        if (-not (Test-Path $extractedExe)) {
            throw "Archive $archiveName did not contain $ExeName."
        }
        Copy-Item -Path $extractedExe -Destination $TargetExe -Force
        return $true
    } finally {
        if (Test-Path $tmpDir) {
            Remove-Item -Path $tmpDir -Recurse -Force -ErrorAction SilentlyContinue
        }
    }
}

if ($FromSource) {
    Install-FromSource
} elseif (-not (Install-FromRelease)) {
    Write-Host "No matching prebuilt Windows release found; falling back to source build..."
    Install-FromSource
}

$installedVersion = & $TargetExe --version
Write-Host "Installed: $installedVersion"

$userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
$pathEntries = @()
if ($userPath) { $pathEntries += ($userPath -split ';') }
if ($env:PATH) { $pathEntries += ($env:PATH -split ';') }
$normalizedDir = $Dir.TrimEnd('\')
$onPath = $false
foreach ($entry in $pathEntries) {
    if ($entry -and ($entry.Trim().TrimEnd('\') -ieq $normalizedDir)) {
        $onPath = $true
        break
    }
}

if (-not $onPath) {
    Write-Host "Note: '$Dir' is not on your User PATH. Add it in PowerShell with:"
    Write-Host "  `$p = [Environment]::GetEnvironmentVariable('Path','User'); [Environment]::SetEnvironmentVariable('Path', (`$p + ';$Dir').Trim(';'), 'User')"
    Write-Host "Then open a new terminal (or run '$TargetExe' directly)."
}

Write-Host "Next steps: $BinName doctor -> $BinName login -> $BinName service install"
