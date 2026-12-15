[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [ValidateSet('instrument', 'merge', 'final')]
    [string]$Mode,
    [ValidateSet('release', 'fast')]
    [string]$BuildProfile = 'release',
    [string]$RunId,
    [ValidateSet('Prologue', 'City')]
    [string[]]$TrainingScenario = @()
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
. (Join-Path $PSScriptRoot 'profile-validation.ps1')
Assert-CargoProfileDefined -Root $root -Profile $BuildProfile
$buildScript = Join-Path $root 'tools\build-windows-x86-64-v3.ps1'
if (-not (Test-Path -LiteralPath $buildScript -PathType Leaf)) {
    throw "x86-64-v3 build script not found: $buildScript"
}

if ([string]::IsNullOrWhiteSpace($RunId)) {
    if ($Mode -ne 'instrument') {
        throw '-RunId is required for merge and final modes.'
    }
    $RunId = [DateTime]::UtcNow.ToString('yyyyMMddTHHmmssfffZ')
}
if ($RunId -notmatch '^[A-Za-z0-9_-]{1,40}$') {
    throw 'RunId may contain only letters, digits, underscores, and hyphens (1-40 characters).'
}

$pgoRoot = Join-Path $root 'target\pgo'
$runRoot = Join-Path $pgoRoot $RunId
$profilesDir = Join-Path $runRoot 'profiles'
$instrumentedTarget = Join-Path $runRoot 'target-instrumented'
$finalTarget = Join-Path $runRoot 'target-final'
$instrumentedOutput = Join-Path $runRoot 'dist-instrumented'
$finalOutput = Join-Path $runRoot 'dist-final'
$mergedProfile = Join-Path $runRoot 'merged.profdata'
$manifestPath = Join-Path $runRoot 'manifest.json'

function Invoke-Native {
    param(
        [Parameter(Mandatory = $true)][string]$Executable,
        [Parameter(Mandatory = $true)][string[]]$Arguments,
        [Parameter(Mandatory = $true)][string]$FailureMessage
    )
    & $Executable @Arguments
    $exitCode = $LASTEXITCODE
    if ($exitCode -ne 0) {
        throw "$FailureMessage (exit code $exitCode)."
    }
}

function Get-RustInfo {
    $rustc = (& rustc --version --verbose | Out-String).Trim()
    if ($LASTEXITCODE -ne 0) {
        throw 'rustc --version --verbose failed.'
    }
    $cargo = (& cargo --version | Out-String).Trim()
    if ($LASTEXITCODE -ne 0) {
        throw 'cargo --version failed.'
    }
    $activeToolchain = (& rustup show active-toolchain | Out-String).Trim()
    if ($LASTEXITCODE -ne 0) {
        throw 'rustup show active-toolchain failed.'
    }
    $hostLine = $rustc -split '\r?\n' | Where-Object { $_ -like 'host:*' } | Select-Object -First 1
    if (-not $hostLine) {
        throw 'rustc --version --verbose did not report a host target.'
    }
    $hostTarget = ($hostLine -split ':', 2)[1].Trim()
    if ($hostTarget -ne 'x86_64-pc-windows-msvc') {
        throw "The x86-64-v3 PGO workflow requires the x86_64-pc-windows-msvc host; found $hostTarget."
    }
    $cargoBuildTarget = $env:CARGO_BUILD_TARGET
    if ([string]::IsNullOrWhiteSpace($cargoBuildTarget)) {
        $cargoBuildTarget = $hostTarget
    } elseif ($cargoBuildTarget -ne $hostTarget) {
        throw "CARGO_BUILD_TARGET must match the host target ($hostTarget); found $cargoBuildTarget."
    }

    $commit = (& git -C $root rev-parse HEAD).Trim()
    if ($LASTEXITCODE -ne 0) {
        throw 'git rev-parse HEAD failed.'
    }
    $branch = (& git -C $root branch --show-current).Trim()
    if ($LASTEXITCODE -ne 0 -or [string]::IsNullOrWhiteSpace($branch)) {
        throw 'PGO workflow requires a named Git branch.'
    }
    $status = (& git -C $root status --porcelain --untracked-files=all | Out-String).Trim()
    if ($LASTEXITCODE -ne 0) {
        throw 'git status failed.'
    }

    $processorName = 'unavailable'
    try {
        $processor = Get-CimInstance -ClassName Win32_Processor -ErrorAction Stop | Select-Object -First 1
        if ($processor -and $processor.Name) {
            $processorName = $processor.Name.Trim()
        }
    } catch {
        # Processor identification is provenance only; it must not block a build.
    }
    $osBuild = 'unavailable'
    try {
        $operatingSystem = Get-CimInstance -ClassName Win32_OperatingSystem -ErrorAction Stop
        if ($operatingSystem) {
            $osBuild = "$($operatingSystem.Caption) (build $($operatingSystem.BuildNumber))"
        }
    } catch {
        # OS identification is provenance only; it must not block a build.
    }

    return [ordered]@{
        rustc = $rustc
        cargo = $cargo
        active_toolchain = $activeToolchain
        host_target = $hostTarget
        cargo_build_target = $cargoBuildTarget
        git_commit = $commit
        git_branch = $branch
        git_dirty = -not [string]::IsNullOrWhiteSpace($status)
        os_version = [System.Environment]::OSVersion.Version.ToString()
        os_build = $osBuild
        processor_name = $processorName
        processor_count = [System.Environment]::ProcessorCount
    }
}

function Get-LlvmProfdata {
    $components = & rustup component list --installed
    if ($LASTEXITCODE -ne 0) {
        throw 'rustup component list --installed failed.'
    }
    $installed = @($components | Where-Object { $_ -match '^llvm-tools(-preview)?(-|$)' })
    if ($installed.Count -eq 0) {
        throw 'The active Rust toolchain lacks LLVM profiling tools. Install with: rustup component add llvm-tools'
    }

    $sysroot = (& rustc --print sysroot).Trim()
    if ($LASTEXITCODE -ne 0) {
        throw 'rustc --print sysroot failed.'
    }
    $hostLine = ((& rustc --version --verbose | Out-String) -split '\r?\n' | Where-Object { $_ -like 'host:*' } | Select-Object -First 1)
    if ($LASTEXITCODE -ne 0 -or -not $hostLine) {
        throw 'Could not determine the active Rust host target for llvm-profdata.'
    }
    $hostTarget = ($hostLine -split ':', 2)[1].Trim()
    $rustlib = Join-Path $sysroot 'lib\rustlib'
    $candidate = Join-Path $rustlib "$hostTarget\bin\llvm-profdata.exe"
    if (-not (Test-Path -LiteralPath $candidate -PathType Leaf)) {
        $candidate = Join-Path $rustlib 'bin\llvm-profdata.exe'
    }
    if (-not (Test-Path -LiteralPath $candidate -PathType Leaf)) {
        $found = Get-ChildItem -LiteralPath $rustlib -Filter 'llvm-profdata.exe' -File -Recurse -ErrorAction SilentlyContinue |
            Select-Object -First 1
        if (-not $found) {
            throw 'llvm-profdata.exe was not found in the active Rust sysroot. Install with: rustup component add llvm-tools'
        }
        $candidate = $found.FullName
    }

    $version = (& $candidate --version | Out-String).Trim()
    if ($LASTEXITCODE -ne 0) {
        throw "llvm-profdata failed to run: $candidate"
    }
    return [ordered]@{
        path = $candidate
        version = $version
        component = ($installed | Select-Object -First 1)
    }
}

function Assert-CleanWorktree {
    param([Parameter(Mandatory = $true)]$Info)
    if ($Info.git_dirty) {
        throw 'PGO instrumentation, merge and final build require a clean Git worktree.'
    }
}

function Assert-RunEnvironment {
    param([Parameter(Mandatory = $true)]$Manifest)
    $current = Get-RustInfo
    Assert-CleanWorktree -Info $current
    if ($Manifest.git_dirty -or
        $current.git_commit -ne $Manifest.git_commit -or
        $current.git_branch -ne $Manifest.git_branch -or
        $current.rustc -ne $Manifest.rustc -or
        $current.cargo -ne $Manifest.cargo -or
        $current.active_toolchain -ne $Manifest.active_toolchain -or
        $current.host_target -ne $Manifest.host_target -or
        $current.cargo_build_target -ne $Manifest.cargo_build_target) {
        throw 'Git commit/branch or Rust toolchain changed after instrumentation. Start a new PGO run.'
    }
}

function Assert-TrainingCoverage {
    param([string[]]$Scenarios)
    foreach ($required in @('Prologue', 'City')) {
        $matches = @($Scenarios | Where-Object {
            [string]::Equals($_, $required, [System.StringComparison]::OrdinalIgnoreCase)
        })
        if ($matches.Count -eq 0) {
            throw "Training capture must include both Prologue and City; missing: $required"
        }
    }
}

function Write-Manifest {
    param([Parameter(Mandatory = $true)]$Value)
    $json = $Value | ConvertTo-Json -Depth 12
    [System.IO.File]::WriteAllText($manifestPath, $json, [System.Text.UTF8Encoding]::new($false))
}

function Read-Manifest {
    if (-not (Test-Path -LiteralPath $manifestPath -PathType Leaf)) {
        throw "PGO manifest not found for run '$RunId'. Run instrument mode first."
    }
    try {
        $manifest = Get-Content -LiteralPath $manifestPath -Raw | ConvertFrom-Json -ErrorAction Stop
    } catch {
        throw "PGO manifest is invalid: $manifestPath. $($_.Exception.Message)"
    }
    if ($manifest.schema_version -ne 1 -or $manifest.run_id -ne $RunId -or $manifest.cargo_profile -ne $BuildProfile) {
        throw "PGO manifest identity/version/profile does not match run '$RunId' ($BuildProfile)."
    }
    $manifestProfileDirectory = [System.IO.Path]::GetFullPath([string]$manifest.profile_directory)
    $expectedProfileDirectory = [System.IO.Path]::GetFullPath($profilesDir)
    if (-not [System.StringComparer]::OrdinalIgnoreCase.Equals($manifestProfileDirectory, $expectedProfileDirectory)) {
        throw 'PGO manifest profile directory does not match this run.'
    }
    return $manifest
}

function Invoke-PerfBuild {
    param(
        [Parameter(Mandatory = $true)][string]$TargetDirectory,
        [Parameter(Mandatory = $true)][ValidateSet('release', 'fast')][string]$BuildProfile,
        [Parameter(Mandatory = $true)][ValidateSet('generate', 'use')][string]$PgoMode,
        [Parameter(Mandatory = $true)][string]$ProfilePath,
        [Parameter(Mandatory = $true)][string]$OutputDirectory
    )

    $hadTargetDirectory = Test-Path Env:CARGO_TARGET_DIR
    $previousTargetDirectory = $env:CARGO_TARGET_DIR
    try {
        $env:CARGO_TARGET_DIR = $TargetDirectory
        & $buildScript -BuildProfile $BuildProfile -PgoMode $PgoMode -PgoProfilePath $ProfilePath -OutputDirectory $OutputDirectory -SkipDiagnostics
        if ($LASTEXITCODE -ne 0) {
            throw "The $PgoMode perf build failed with exit code $LASTEXITCODE."
        }
    } finally {
        if ($hadTargetDirectory) {
            $env:CARGO_TARGET_DIR = $previousTargetDirectory
        } else {
            Remove-Item Env:CARGO_TARGET_DIR -ErrorAction SilentlyContinue
        }
    }
}

switch ($Mode) {
    'instrument' {
        if (Test-Path -LiteralPath $runRoot) {
            throw "PGO run already exists: $runRoot. Choose a new RunId."
        }
        New-Item -ItemType Directory -Force -Path $profilesDir | Out-Null
        $info = Get-RustInfo
        Assert-CleanWorktree -Info $info
        Invoke-PerfBuild -TargetDirectory $instrumentedTarget -BuildProfile $BuildProfile -PgoMode generate -ProfilePath $profilesDir -OutputDirectory $instrumentedOutput

        $instrumentedExe = Join-Path $instrumentedOutput 'larp.exe'
        if (-not (Test-Path -LiteralPath $instrumentedExe -PathType Leaf) -or (Get-Item -LiteralPath $instrumentedExe).Length -eq 0) {
            throw "Instrumented executable was not produced: $instrumentedExe"
        }

        $manifest = [ordered]@{
            schema_version = 1
            run_id = $RunId
            status = 'awaiting-training-capture'
            created_utc = [DateTime]::UtcNow.ToString('o')
            rustc = $info.rustc
            cargo = $info.cargo
            active_toolchain = $info.active_toolchain
            host_target = $info.host_target
            cargo_build_target = $info.cargo_build_target
            git_commit = $info.git_commit
            git_branch = $info.git_branch
            git_dirty = $info.git_dirty
            os_version = $info.os_version
            os_build = $info.os_build
            processor_name = $info.processor_name
            processor_count = $info.processor_count
            cpu_target = 'x86-64-v3'
            cargo_profile = $BuildProfile
            lto = $(if ($BuildProfile -eq 'fast') { 'fat' } else { 'thin' })
            codegen_units = $(if ($BuildProfile -eq 'fast') { 1 } else { 'cargo-default' })
            pgo_mode = 'generate'
            pgo_gen_feature = $false
            profile_flush_mode = 'LLVM runtime exit only; hard TerminateProcess paths may skip flush'
            build_command = "cargo build --locked --profile $BuildProfile -p larp"
            build_flags = @('-C target-cpu=x86-64-v3', "-C profile-generate=$profilesDir")
            instrumented_output = $instrumentedExe
            instrumented_sha256 = (Get-FileHash -LiteralPath $instrumentedExe -Algorithm SHA256).Hash
            profile_directory = $profilesDir
            declared_training_scenarios = @()
            raw_profiles = @()
            llvm_profdata = $null
            merged_profile = $null
            merged_profile_sha256 = $null
            merged_utc = $null
            final_build_flags = @()
            final_outputs = @()
            final_built_utc = $null
        }
        Write-Manifest -Value $manifest

        Write-Host "Instrumented build: $instrumentedExe"
        Write-Host "Cargo profile: $BuildProfile"
        Write-Host 'Run this executable with the same build and settings through both Prologue and open-world City.'
        Write-Host 'Capture caveat: hard TerminateProcess paths may bypass LLVM exit flushing; the pgo-gen stop-file feature is not included in this workflow.'
        Write-Host 'The merge step requires non-empty .profraw files, but cannot prove that every hard-exit path flushed a complete profile.'
        Write-Host "Next: .\tools\perf\pgo.ps1 -Mode merge -RunId $RunId -TrainingScenario Prologue,City"
    }
    'merge' {
        if ([string]::IsNullOrWhiteSpace($RunId)) {
            throw '-RunId is required for merge mode.'
        }
        $manifest = Read-Manifest
        Assert-RunEnvironment -Manifest $manifest
        if ($manifest.status -ne 'awaiting-training-capture') {
            throw "Run '$RunId' is not awaiting profile capture (status: $($manifest.status))."
        }
        Assert-TrainingCoverage -Scenarios $TrainingScenario

        $rawProfiles = @(Get-ChildItem -LiteralPath $profilesDir -Filter '*.profraw' -File -Recurse -ErrorAction SilentlyContinue |
            Where-Object { $_.Length -gt 0 })
        if ($rawProfiles.Count -eq 0) {
            throw "No non-empty .profraw files found in $profilesDir. Run the instrumented executable and close it normally."
        }

        $llvm = Get-LlvmProfdata
        $mergeArguments = @('merge', '--failure-mode=any', '-o', $mergedProfile) + @($rawProfiles | ForEach-Object { $_.FullName })
        Invoke-Native -Executable $llvm.path -Arguments $mergeArguments -FailureMessage 'llvm-profdata merge failed'
        if (-not (Test-Path -LiteralPath $mergedProfile -PathType Leaf) -or (Get-Item -LiteralPath $mergedProfile).Length -eq 0) {
            throw "llvm-profdata did not produce a non-empty profile: $mergedProfile"
        }

        $manifest.declared_training_scenarios = @($TrainingScenario | Sort-Object -Unique)
        $manifest.raw_profiles = @($rawProfiles | ForEach-Object {
            [ordered]@{
                name = $_.Name
                size_bytes = $_.Length
                sha256 = (Get-FileHash -LiteralPath $_.FullName -Algorithm SHA256).Hash
            }
        })
        $manifest.llvm_profdata = $llvm
        $manifest.merged_profile = $mergedProfile
        $manifest.merged_profile_sha256 = (Get-FileHash -LiteralPath $mergedProfile -Algorithm SHA256).Hash
        $manifest.merged_utc = [DateTime]::UtcNow.ToString('o')
        $manifest.final_build_flags = @('-C target-cpu=x86-64-v3', "-C profile-use=$mergedProfile")
        $manifest.status = 'merged'
        Write-Manifest -Value $manifest

        Write-Host "Merged PGO data: $mergedProfile"
        Write-Host "Next: .\tools\perf\pgo.ps1 -Mode final -RunId $RunId"
    }
    'final' {
        if ([string]::IsNullOrWhiteSpace($RunId)) {
            throw '-RunId is required for final mode.'
        }
        $manifest = Read-Manifest
        Assert-RunEnvironment -Manifest $manifest
        if ($manifest.status -ne 'merged') {
            throw "Run '$RunId' must be merged before final build (status: $($manifest.status))."
        }
        Assert-TrainingCoverage -Scenarios @($manifest.declared_training_scenarios)
        if (-not (Test-Path -LiteralPath $mergedProfile -PathType Leaf)) {
            throw "Merged profile data not found: $mergedProfile"
        }
        $actualProfileHash = (Get-FileHash -LiteralPath $mergedProfile -Algorithm SHA256).Hash
        if ($actualProfileHash -ne $manifest.merged_profile_sha256) {
            throw 'Merged PGO profile hash changed after the merge step. Start a new PGO run.'
        }

        Invoke-PerfBuild -TargetDirectory $finalTarget -BuildProfile $BuildProfile -PgoMode use -ProfilePath $mergedProfile -OutputDirectory $finalOutput

        $finalExe = Join-Path $finalOutput 'larp.exe'
        if (-not (Test-Path -LiteralPath $finalExe -PathType Leaf) -or (Get-Item -LiteralPath $finalExe).Length -eq 0) {
            throw "Final PGO executable was not produced: $finalExe"
        }
        $manifest.final_outputs = @([ordered]@{
            name = 'larp.exe'
            size_bytes = (Get-Item -LiteralPath $finalExe).Length
            sha256 = (Get-FileHash -LiteralPath $finalExe -Algorithm SHA256).Hash
        })
        $manifest.final_built_utc = [DateTime]::UtcNow.ToString('o')
        $manifest.status = 'final-built'
        Write-Manifest -Value $manifest

        Write-Host "Final PGO build: $finalExe"
        Write-Host "Manifest: $manifestPath"
    }
}
