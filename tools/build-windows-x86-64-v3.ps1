# Builds larp.exe and larp-diag.exe for x86-64-v3-capable x64 CPUs.
# Use this when the build machine has AVX-512 (Ryzen 7000 and newer, Intel 11th
# gen desktop) but the game must also start on an AVX2-only CPU (Intel 4th to
# 10th gen, AMD Zen 3 and older). A build made with host-native codegen stops on
# those CPUs with 0xC000001D (invalid instruction) before it writes a log.
#
# Usage:
#   powershell -NoProfile -ExecutionPolicy Bypass -File tools\build-windows-x86-64-v3.ps1
#   powershell -NoProfile -ExecutionPolicy Bypass -File tools\build-windows-x86-64-v3.ps1 -BuildProfile fast  # requires [profile.fast] in Cargo.toml
#
# Needs Rust stable, the Visual Studio 2022 C++ Build Tools and dxc.exe from
# the Windows 10/11 SDK, the same as a normal build.
#
# Cargo gives CARGO_ENCODED_RUSTFLAGS, then RUSTFLAGS, precedence over
# build.rustflags from config files. While either environment variable is set,
# config-file rustflags do not apply. Caller-provided environment flags are
# preserved and restored in finally; move a needed config-file flag into
# RUSTFLAGS before invoking this script. A caller target-cpu override is
# replaced by x86-64-v3 so the artifact remains runnable on every v3 CPU.

[CmdletBinding()]
param(
    [ValidateSet('release', 'fast')]
    [string]$BuildProfile = 'release',
    [ValidateSet('none', 'generate', 'use')]
    [string]$PgoMode = 'none',
    [string]$PgoProfilePath,
    [string]$OutputDirectory,
    [switch]$SkipDiagnostics
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
. (Join-Path $PSScriptRoot 'perf\profile-validation.ps1')
Assert-CargoProfileDefined -Root $root -Profile $BuildProfile

if ($PgoMode -ne 'none') {
    if (-not $SkipDiagnostics) {
        throw 'PGO builds must use -SkipDiagnostics; diagnostic runs must not contaminate the training profile.'
    }
    if ([string]::IsNullOrWhiteSpace($PgoProfilePath)) {
        throw 'PgoProfilePath is required when PgoMode is generate or use.'
    }

    $PgoProfilePath = [System.IO.Path]::GetFullPath($PgoProfilePath)
    if ($PgoMode -eq 'generate') {
        if (Test-Path -LiteralPath $PgoProfilePath -PathType Leaf) {
            throw "PGO profile output path is a file: $PgoProfilePath"
        }
        New-Item -ItemType Directory -Force -Path $PgoProfilePath | Out-Null
    } elseif (-not (Test-Path -LiteralPath $PgoProfilePath -PathType Leaf)) {
        throw "Merged PGO profile data does not exist: $PgoProfilePath"
    }
} elseif (-not [string]::IsNullOrWhiteSpace($PgoProfilePath)) {
    throw 'PgoProfilePath requires PgoMode generate or use.'
}

# Resolve Cargo's artifact directory, including target-dir and target-triple overrides.
$targetRoot = Join-Path $root 'target'
if (-not [string]::IsNullOrWhiteSpace($env:CARGO_TARGET_DIR)) {
    $targetRoot = $env:CARGO_TARGET_DIR
    if (-not [System.IO.Path]::IsPathRooted($targetRoot)) {
        $targetRoot = Join-Path $root $targetRoot
    }
}
$profileDir = Join-Path $targetRoot $BuildProfile
if (-not [string]::IsNullOrWhiteSpace($env:CARGO_BUILD_TARGET)) {
    $profileDir = Join-Path (Join-Path $targetRoot $env:CARGO_BUILD_TARGET) $BuildProfile
}
$target = Join-Path $profileDir 'larp.exe'

if ([string]::IsNullOrWhiteSpace($OutputDirectory)) {
    if ($BuildProfile -eq 'release') {
        $out = Join-Path $root 'target\x86-64-v3'
    } else {
        $out = Join-Path $root 'target\x86-64-v3-fast'
    }
} else {
    $out = $OutputDirectory
    if (-not [System.IO.Path]::IsPathRooted($out)) {
        $out = Join-Path $root $out
    }
    $out = [System.IO.Path]::GetFullPath($out)
}

$hadRustflags = Test-Path Env:RUSTFLAGS
$hadEncodedRustflags = Test-Path Env:CARGO_ENCODED_RUSTFLAGS
$previousRustflags = $env:RUSTFLAGS
$previousEncodedRustflags = $env:CARGO_ENCODED_RUSTFLAGS
$separator = [string][char]0x1f

$rustcArgs = @('-C', 'target-cpu=x86-64-v3')
if ($PgoMode -eq 'generate') {
    $rustcArgs += @('-C', "profile-generate=$PgoProfilePath")
} elseif ($PgoMode -eq 'use') {
    $rustcArgs += @('-C', "profile-use=$PgoProfilePath")
}
$encodedFlags = $rustcArgs -join $separator
$plainFlags = '-C target-cpu=x86-64-v3'
if ($PgoMode -eq 'generate') {
    $plainFlags += ' -C "profile-generate=' + $PgoProfilePath + '"'
} elseif ($PgoMode -eq 'use') {
    $plainFlags += ' -C "profile-use=' + $PgoProfilePath + '"'
}

Push-Location $root
try {
    if ($hadEncodedRustflags -and -not [string]::IsNullOrEmpty($previousEncodedRustflags)) {
        $joiner = $separator
        if ($previousEncodedRustflags.EndsWith($separator, [System.StringComparison]::Ordinal)) {
            $joiner = ''
        }
        $env:CARGO_ENCODED_RUSTFLAGS = $previousEncodedRustflags + $joiner + $encodedFlags
    } else {
        if ([string]::IsNullOrEmpty($previousRustflags)) {
            $env:RUSTFLAGS = $plainFlags
        } else {
            $env:RUSTFLAGS = $previousRustflags + ' ' + $plainFlags
        }
        Remove-Item Env:CARGO_ENCODED_RUSTFLAGS -ErrorAction SilentlyContinue
    }

    New-Item -ItemType Directory -Force -Path $out | Out-Null

    $buildArguments = @('build', '--locked', '--profile', $BuildProfile, '-p', 'larp')
    Write-Host "Building larp.exe for x86-64-v3 ($BuildProfile)..."
    & cargo @buildArguments
    $exitCode = $LASTEXITCODE
    if ($exitCode -ne 0) {
        throw "cargo build for larp.exe failed with exit code $exitCode."
    }
    if (-not (Test-Path -LiteralPath $target -PathType Leaf)) {
        throw "Cargo did not produce the expected executable: $target"
    }
    Copy-Item -LiteralPath $target -Destination (Join-Path $out 'larp.exe') -Force

    $outputNames = @('larp.exe')
    if (-not $SkipDiagnostics) {
        $diagnosticArguments = @('build', '--locked', '--profile', $BuildProfile, '-p', 'larp', '--features', 'diagnostics')
        Write-Host "Building larp-diag.exe for x86-64-v3 ($BuildProfile, diagnostics)..."
        & cargo @diagnosticArguments
        $exitCode = $LASTEXITCODE
        if ($exitCode -ne 0) {
            throw "cargo build for larp-diag.exe failed with exit code $exitCode."
        }
        if (-not (Test-Path -LiteralPath $target -PathType Leaf)) {
            throw "Cargo did not produce the expected diagnostic executable: $target"
        }
        Copy-Item -LiteralPath $target -Destination (Join-Path $out 'larp-diag.exe') -Force
        $outputNames += 'larp-diag.exe'
    }

    Write-Host ''
    if ($SkipDiagnostics) {
        Write-Host "Done. Copy larp.exe into the Larp\bin folder: $out"
    } else {
        Write-Host "Done. Copy both files into the Larp\bin folder: $out"
    }
    foreach ($name in $outputNames) {
        $path = Join-Path $out $name
        $hash = (Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash
        $length = (Get-Item -LiteralPath $path).Length
        Write-Host ('{0}  {1:N0} bytes  {2}' -f $name, $length, $hash)
    }
} finally {
    if ($hadEncodedRustflags) {
        $env:CARGO_ENCODED_RUSTFLAGS = $previousEncodedRustflags
    } else {
        Remove-Item Env:CARGO_ENCODED_RUSTFLAGS -ErrorAction SilentlyContinue
    }
    if ($hadRustflags) {
        $env:RUSTFLAGS = $previousRustflags
    } else {
        Remove-Item Env:RUSTFLAGS -ErrorAction SilentlyContinue
    }
    Pop-Location
}
