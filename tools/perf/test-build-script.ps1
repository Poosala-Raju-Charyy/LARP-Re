$ErrorActionPreference = 'Stop'

$root = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
$buildScript = Join-Path $root 'tools\build-windows-x86-64-v3.ps1'
if (-not (Test-Path -LiteralPath $buildScript -PathType Leaf)) {
    throw "Build script not found: $buildScript"
}
. (Join-Path $PSScriptRoot 'profile-validation.ps1')

$environmentNames = @('CARGO_TARGET_DIR', 'CARGO_BUILD_TARGET', 'RUSTFLAGS', 'CARGO_ENCODED_RUSTFLAGS')
$environmentBackup = @{}
foreach ($name in $environmentNames) {
    $environmentBackup[$name] = [ordered]@{
        present = Test-Path ('Env:' + $name)
        value = [System.Environment]::GetEnvironmentVariable($name, 'Process')
    }
}

$temp = Join-Path $env:TEMP ('larp-build-script-test-' + [Guid]::NewGuid().ToString('N'))

function cargo {
    param([Parameter(ValueFromRemainingArguments = $true)][string[]]$CargoArgs)

    $global:seenRustflags = $env:RUSTFLAGS
    $global:seenEncodedRustflags = $env:CARGO_ENCODED_RUSTFLAGS
    if ($CargoArgs.Count -lt 2 -or $CargoArgs[0] -ne 'build') {
        throw "Unexpected mock cargo arguments: $CargoArgs"
    }

    $profileIndex = [Array]::IndexOf($CargoArgs, '--profile')
    if ($profileIndex -lt 0) {
        throw "Mock cargo did not receive --profile: $CargoArgs"
    }
    $profile = $CargoArgs[$profileIndex + 1]
    $targetRoot = $env:CARGO_TARGET_DIR
    if (-not [string]::IsNullOrWhiteSpace($env:CARGO_BUILD_TARGET)) {
        $targetRoot = Join-Path $targetRoot $env:CARGO_BUILD_TARGET
    }
    $profileDirectory = Join-Path $targetRoot $profile
    New-Item -ItemType Directory -Force -Path $profileDirectory | Out-Null
    [System.IO.File]::WriteAllText((Join-Path $profileDirectory 'larp.exe'), 'mock executable')
    $global:mockBuildCount++
    $global:LASTEXITCODE = 0
}

try {
    New-Item -ItemType Directory -Force -Path $temp | Out-Null
    $profileTestRoot = Join-Path $temp 'profile-workspace'
    New-Item -ItemType Directory -Force -Path $profileTestRoot | Out-Null
    $profileManifest = '[workspace]' + [char]10 + '[profile.fast]' + [char]10 + 'lto = "fat"' + [char]10 + 'codegen-units = 1' + [char]10
    [System.IO.File]::WriteAllText(
        (Join-Path $profileTestRoot 'Cargo.toml'),
        $profileManifest,
        [System.Text.UTF8Encoding]::new($false)
    )
    Assert-CargoProfileDefined -Root $profileTestRoot -Profile fast
    Assert-CargoProfileDefined -Root $root -Profile release
    $rootManifest = [System.IO.File]::ReadAllText((Join-Path $root 'Cargo.toml'))
    $rootHasFastProfile = $rootManifest -match '(?m)^[ \t]*\[profile\.fast\][ \t]*(?:#.*)?$'
    if ($rootHasFastProfile) {
        Assert-CargoProfileDefined -Root $root -Profile fast
    } else {
        try {
            Assert-CargoProfileDefined -Root $root -Profile fast
            throw 'Expected the absent workspace fast profile to be rejected.'
        } catch {
            if ($_.Exception.Message -notlike "*Cargo profile 'fast' is not defined*") {
                throw
            }
        }
    }
    $env:CARGO_TARGET_DIR = Join-Path $temp 'cargo-target'
    $env:CARGO_BUILD_TARGET = ''
    $env:RUSTFLAGS = '-C opt-level=2'
    Remove-Item Env:CARGO_ENCODED_RUSTFLAGS -ErrorAction SilentlyContinue
    $global:mockBuildCount = 0

    $profileDirectory = Join-Path $temp 'profiles with spaces'
    $perfOutput = Join-Path $temp 'perf output'
    & $buildScript -BuildProfile release -PgoMode generate -PgoProfilePath $profileDirectory -OutputDirectory $perfOutput -SkipDiagnostics

    $perfExecutable = Join-Path $perfOutput 'larp.exe'
    if (-not (Test-Path -LiteralPath $perfExecutable -PathType Leaf)) {
        throw 'Perf build did not copy larp.exe.'
    }
    if (Test-Path -LiteralPath (Join-Path $perfOutput 'larp-diag.exe')) {
        throw 'SkipDiagnostics unexpectedly produced larp-diag.exe.'
    }
    if ($global:seenRustflags -notlike '*target-cpu=x86-64-v3*' -or
        $global:seenRustflags -notlike '*profile-generate=*' -or
        $global:seenRustflags -notlike '*"profile-generate=*') {
        throw 'RUSTFLAGS did not receive correctly quoted x86-64-v3 and PGO flags.'
    }
    if ($env:RUSTFLAGS -ne '-C opt-level=2' -or (Test-Path Env:CARGO_ENCODED_RUSTFLAGS)) {
        throw 'Plain RUSTFLAGS environment was not restored.'
    }

    $mergedProfile = Join-Path $temp 'merged.profdata'
    [System.IO.File]::WriteAllText($mergedProfile, 'mock profile')
    $useOutput = Join-Path $temp 'use output'
    & $buildScript -BuildProfile release -PgoMode use -PgoProfilePath $mergedProfile -OutputDirectory $useOutput -SkipDiagnostics
    if ($global:seenRustflags -notlike '*profile-use=*' -or $global:seenRustflags -notlike '*"profile-use=*') {
        throw 'RUSTFLAGS did not receive a correctly quoted profile-use flag.'
    }
    if (-not (Test-Path -LiteralPath (Join-Path $useOutput 'larp.exe') -PathType Leaf)) {
        throw 'PGO use build did not copy larp.exe.'
    }
    if ($env:RUSTFLAGS -ne '-C opt-level=2' -or (Test-Path Env:CARGO_ENCODED_RUSTFLAGS)) {
        throw 'RUSTFLAGS environment was not restored after profile-use.'
    }

    $fastBuildCount = $global:mockBuildCount
    if (-not $rootHasFastProfile) {
        try {
            & $buildScript -BuildProfile fast -PgoMode generate -PgoProfilePath (Join-Path $temp 'fast-profile') -OutputDirectory (Join-Path $temp 'fast output') -SkipDiagnostics
            throw 'Expected unavailable fast profile to fail before Cargo.'
        } catch {
            if ($_.Exception.Message -notlike "*Cargo profile 'fast' is not defined*") {
                throw
            }
        }
        if ($global:mockBuildCount -ne $fastBuildCount) {
            throw 'Unavailable fast profile reached Cargo before validation.'
        }
    }

    $originalEncoded = '-C' + [string][char]0x1f + 'opt-level=3'
    $env:CARGO_ENCODED_RUSTFLAGS = $originalEncoded
    $env:RUSTFLAGS = '-C opt-level=1'
    $releaseOutput = Join-Path $temp 'release output'
    & $buildScript -BuildProfile release -OutputDirectory $releaseOutput

    if ($global:seenEncodedRustflags -notlike '*target-cpu=x86-64-v3*') {
        throw 'CARGO_ENCODED_RUSTFLAGS did not receive the x86-64-v3 flag.'
    }
    foreach ($name in @('larp.exe', 'larp-diag.exe')) {
        if (-not (Test-Path -LiteralPath (Join-Path $releaseOutput $name) -PathType Leaf)) {
            throw "Default release build did not produce $name."
        }
    }
    if ($env:CARGO_ENCODED_RUSTFLAGS -ne $originalEncoded -or $env:RUSTFLAGS -ne '-C opt-level=1') {
        throw 'Encoded/plain Rust flags were not restored.'
    }

    try {
        & $buildScript -BuildProfile release -PgoMode generate -PgoProfilePath (Join-Path $temp 'invalid') -OutputDirectory (Join-Path $temp 'invalid output')
        throw 'Expected PGO validation without -SkipDiagnostics to fail.'
    } catch {
        if ($_.Exception.Message -notlike '*PGO builds must use -SkipDiagnostics*') {
            throw
        }
    }

    if ($global:mockBuildCount -ne 4) {
        throw "Expected four mock Cargo builds (instrument, PGO use, release, diagnostics); saw $global:mockBuildCount."
    }
    Write-Output 'PASS: PGO generate/use flags, paths with spaces, output copying, profile validation, diagnostics opt-out, release compatibility, and environment restoration.'
} finally {
    foreach ($name in $environmentNames) {
        $saved = $environmentBackup[$name]
        if ($saved.present) {
            [System.Environment]::SetEnvironmentVariable($name, $saved.value, 'Process')
        } else {
            [System.Environment]::SetEnvironmentVariable($name, $null, 'Process')
        }
    }
    if (Test-Path -LiteralPath $temp) {
        Remove-Item -LiteralPath $temp -Recurse -Force
    }
    Remove-Variable seenRustflags, seenEncodedRustflags, mockBuildCount -Scope Global -ErrorAction SilentlyContinue
}
