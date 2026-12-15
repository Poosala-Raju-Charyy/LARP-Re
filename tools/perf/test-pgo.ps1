$ErrorActionPreference = 'Stop'

$root = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
$pgoScript = Join-Path $root 'tools\perf\pgo.ps1'
if (-not (Test-Path -LiteralPath $pgoScript -PathType Leaf)) {
    throw "PGO script not found: $pgoScript"
}

$realCargo = Get-Command cargo.exe -ErrorAction Stop | Select-Object -First 1
if ([string]::IsNullOrWhiteSpace($realCargo.Source)) {
    throw 'Could not resolve the real cargo.exe for version reporting.'
}

$environmentNames = @('CARGO_TARGET_DIR', 'CARGO_BUILD_TARGET', 'RUSTFLAGS', 'CARGO_ENCODED_RUSTFLAGS')
$environmentBackup = @{}
foreach ($name in $environmentNames) {
    $environmentBackup[$name] = [ordered]@{
        present = Test-Path ('Env:' + $name)
        value = [System.Environment]::GetEnvironmentVariable($name, 'Process')
    }
}

$rootManifest = [System.IO.File]::ReadAllText((Join-Path $root 'Cargo.toml'))
$rootHasFastProfile = $rootManifest -match '(?m)^[ \t]*\[profile\.fast\][ \t]*(?:#.*)?$'
if (-not $rootHasFastProfile) {
    $missingFastRunId = 'fast-unavailable-' + [Guid]::NewGuid().ToString('N')
    $missingFastRunRoot = Join-Path $root ('target\pgo\' + $missingFastRunId)
    try {
        & $pgoScript -Mode instrument -BuildProfile fast -RunId $missingFastRunId
        throw 'Expected unavailable fast profile to fail before creating a PGO run.'
    } catch {
        if ($_.Exception.Message -notlike "*Cargo profile 'fast' is not defined*") {
            throw
        }
    }
    if (Test-Path -LiteralPath $missingFastRunRoot) {
        throw 'PGO created a run directory before rejecting the unavailable fast profile.'
    }
}

$runId = 'smoke-' + [Guid]::NewGuid().ToString('N')
$runRoot = Join-Path $root ('target\pgo\' + $runId)
$temp = Join-Path $env:TEMP ('larp-pgo-smoke-' + [Guid]::NewGuid().ToString('N'))
$source = Join-Path $temp 'profile-smoke.rs'
$exe = Join-Path $temp 'profile-smoke.exe'
$profiles = Join-Path $runRoot 'profiles'
$manifestPath = Join-Path $runRoot 'manifest.json'
$success = $false

$rustcInfo = (& rustc --version --verbose | Out-String)
if ($LASTEXITCODE -ne 0) {
    throw 'rustc --version --verbose failed.'
}
$hostLine = $rustcInfo -split '\r?\n' | Where-Object { $_ -like 'host:*' } | Select-Object -First 1
if (-not $hostLine) {
    throw 'Could not determine the Rust host target.'
}
$hostTarget = ($hostLine -split ':', 2)[1].Trim()
if ($hostTarget -ne 'x86_64-pc-windows-msvc') {
    throw "This smoke test requires x86_64-pc-windows-msvc; found $hostTarget."
}

function cargo {
    param([Parameter(ValueFromRemainingArguments = $true)][string[]]$CargoArgs)

    $global:smokeSeenRustflags = $env:RUSTFLAGS
    $global:smokeSeenEncodedRustflags = $env:CARGO_ENCODED_RUSTFLAGS
    if ($CargoArgs.Count -eq 1 -and $CargoArgs[0] -eq '--version') {
        & $global:smokeRealCargoPath --version
        $global:LASTEXITCODE = $LASTEXITCODE
        return
    }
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
    [System.IO.File]::WriteAllText((Join-Path $profileDirectory 'larp.exe'), 'mock LARP executable')
    $global:smokeBuildCount++
    $global:LASTEXITCODE = 0
}

try {
    New-Item -ItemType Directory -Force -Path $temp | Out-Null
    $global:smokeRealCargoPath = $realCargo.Source
    $global:smokeBuildCount = 0
    $env:CARGO_BUILD_TARGET = $hostTarget
    $environmentExpected = @{}
    foreach ($name in $environmentNames) {
        $environmentExpected[$name] = [ordered]@{
            present = Test-Path ('Env:' + $name)
            value = [System.Environment]::GetEnvironmentVariable($name, 'Process')
        }
    }

    $sourceText = @'
fn main() {
    let mut total = 0_u64;
    for value in 0..250_000_u64 {
        total = total.wrapping_add(value.wrapping_mul(3));
    }
    std::hint::black_box(total);
}
'@
    [System.IO.File]::WriteAllText($source, $sourceText, [System.Text.UTF8Encoding]::new($false))

    & $pgoScript -Mode instrument -RunId $runId
    if ($LASTEXITCODE -ne 0) {
        throw 'PGO instrument stage failed.'
    }

    & rustc -C "profile-generate=$profiles" -C opt-level=2 -o $exe $source
    if ($LASTEXITCODE -ne 0) {
        throw 'Synthetic Rust profile generator did not compile.'
    }
    & $exe
    if ($LASTEXITCODE -ne 0) {
        throw 'Synthetic Rust profile generator did not run.'
    }

    $rawProfiles = @(Get-ChildItem -LiteralPath $profiles -Filter '*.profraw' -File -Recurse |
        Where-Object { $_.Length -gt 0 })
    if ($rawProfiles.Count -eq 0) {
        throw 'Synthetic Rust program did not emit a non-empty .profraw file.'
    }

    & $pgoScript -Mode merge -RunId $runId -TrainingScenario @('Prologue', 'City')
    if ($LASTEXITCODE -ne 0) {
        throw 'PGO merge stage failed.'
    }
    & $pgoScript -Mode final -RunId $runId
    if ($LASTEXITCODE -ne 0) {
        throw 'PGO final stage failed.'
    }

    $manifest = Get-Content -LiteralPath $manifestPath -Raw | ConvertFrom-Json
    if ($manifest.status -ne 'final-built' -or $manifest.pgo_gen_feature -ne $false) {
        throw 'Final manifest state or PGO flush provenance is incorrect.'
    }
    if ($manifest.declared_training_scenarios.Count -ne 2 -or
        [string]::IsNullOrWhiteSpace($manifest.merged_profile_sha256)) {
        throw 'Manifest did not record declared scenarios and merged profile hash.'
    }
    if ($manifest.raw_profiles.Count -eq 0 -or $manifest.final_outputs.Count -ne 1 -or
        [string]::IsNullOrWhiteSpace($manifest.final_outputs[0].sha256)) {
        throw 'Manifest did not record raw profile inputs and final executable hash.'
    }
    if ($global:smokeSeenRustflags -notlike '*profile-use=*') {
        throw 'Final build did not receive profile-use flags.'
    }
    foreach ($name in $environmentNames) {
        $expected = $environmentExpected[$name]
        $present = Test-Path ('Env:' + $name)
        $value = [System.Environment]::GetEnvironmentVariable($name, 'Process')
        if ($present -ne $expected.present -or $value -ne $expected.value) {
            throw "PGO workflow did not restore environment variable $name."
        }
    }

    Write-Output "PASS: instrument -> real .profraw -> llvm-profdata merge -> final-build orchestration. Raw profiles: $($rawProfiles.Count)."
    Write-Output 'This uses a synthetic Rust fixture and mocked Cargo build outputs; it does not build LARP, exercise the game, or provide A/B performance evidence.'
    $success = $true
} finally {
    foreach ($name in $environmentNames) {
        $saved = $environmentBackup[$name]
        if ($saved.present) {
            [System.Environment]::SetEnvironmentVariable($name, $saved.value, 'Process')
        } else {
            [System.Environment]::SetEnvironmentVariable($name, $null, 'Process')
        }
    }
    if ($success) {
        if (Test-Path -LiteralPath $runRoot) {
            Remove-Item -LiteralPath $runRoot -Recurse -Force
        }
        if (Test-Path -LiteralPath $temp) {
            Remove-Item -LiteralPath $temp -Recurse -Force
        }
    } else {
        Write-Output "Smoke artifacts retained for diagnosis: $runRoot ; $temp"
    }
    Remove-Variable smokeRealCargoPath, smokeSeenRustflags, smokeSeenEncodedRustflags, smokeBuildCount -Scope Global -ErrorAction SilentlyContinue
}
