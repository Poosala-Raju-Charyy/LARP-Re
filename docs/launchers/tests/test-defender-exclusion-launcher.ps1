# Tests the path validation and Defender read-back in 2b-Optional-Defender-Exclusion-RunAsAdmin.bat without
# touching Windows Defender and without Administrator: the launcher's own PowerShell line
# runs through cmd.exe, as the launcher runs it, with Add-MpPreference and
# Remove-MpPreference and Get-MpPreference replaced by stand-ins that verify add/remove read-back.
$ErrorActionPreference = 'Stop'

$launcher = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..\2b-Optional-Defender-Exclusion-RunAsAdmin.bat'))
$lines = Get-Content -LiteralPath $launcher
$crlf = [string][char]13 + [char]10

function Test-LauncherPrologue {
    $root = Join-Path ([IO.Path]::GetTempPath()) ('larp-defender-prologue-' + [guid]::NewGuid().ToString('N'))
    $game = Join-Path $root 'Game Dir'
    $data = Join-Path $root 'data'
    $cache = Join-Path $root 'cache\pipelines'
    $bin = Join-Path $root 'bin'
    $capture = Join-Path $root 'capture.txt'
    New-Item -ItemType Directory -Path $game, $data, $cache, $bin -Force | Out-Null
    [IO.File]::WriteAllText((Join-Path $root 'game-dir.txt'), $game + $crlf, [Text.UTF8Encoding]::new($false))
    [IO.File]::WriteAllText((Join-Path $game 'game_scarlett_master.exe'), '', [Text.Encoding]::ASCII)
    Copy-Item -LiteralPath (Join-Path (Split-Path $launcher -Parent) '_larp-launch.bat') -Destination (Join-Path $root '_larp-launch.bat')

    $stubLines = @(
        '@echo off',
        'if /i "%~1"=="config" if /i "%~2"=="--get" if /i "%~3"=="pipelines" (',
        '  >"%LARP_TEST_CAPTURE%" echo GAME=%LARP_GAME_DIR%',
        '  >>"%LARP_TEST_CAPTURE%" echo DATA=%LARP_DATA_DIR%',
        '  >>"%LARP_TEST_CAPTURE%" echo LEGACY=%LARP_NOPAUSE%',
        '  >>"%LARP_TEST_CAPTURE%" echo LAUNCH=%LAUNCH_NOPAUSE%',
        '  echo %LARP_TEST_PIPELINES%',
        '  >>"%LARP_TEST_CAPTURE%" echo OLD_CP=%LAUNCH_OLD_CP%',
        '  exit /b 0',
        ')',
        'exit /b 1'
    )
    [IO.File]::WriteAllLines((Join-Path $bin 'larp.cmd'), $stubLines, [Text.Encoding]::ASCII)

    $prologue = [System.Collections.Generic.List[string]]::new()
    $found = $false
    foreach ($current in $lines) {
        if ($current.StartsWith('for /f "delims="') -and $current.Contains('bin\larp.exe')) {
            $current = $current.Replace('bin\larp.exe', 'bin\larp.cmd')
        }
        $prologue.Add($current)
        if ($current -eq ':pipelines_found') {
            $found = $true
            break
        }
    }
    if (-not $found) { throw 'Could not isolate the Defender launcher prologue through :pipelines_found.' }
    $prologue.Add('echo READY')
    $prologue.Add('exit /b 0')
    $prologue.Add(':game_dir_invalid')
    $prologue.Add('exit /b 10')
    $bat = Join-Path $root 'test-prologue.bat'
    [IO.File]::WriteAllLines($bat, $prologue.ToArray(), [Text.Encoding]::ASCII)

    $names = @('LARP_GAME_DIR', 'LARP_DATA_DIR', 'LARP_NOPAUSE', 'LAUNCH_NOPAUSE', 'LAUNCH_OLD_CP', 'LARP_TEST_CAPTURE', 'LARP_TEST_PIPELINES')
    $previous = @{}
    foreach ($name in $names) { $previous[$name] = [Environment]::GetEnvironmentVariable($name, 'Process') }
    try {
        Remove-Item Env:LAUNCH_OLD_CP -ErrorAction SilentlyContinue
        $env:LARP_GAME_DIR = 'C:\Stale Game'
        Remove-Item Env:LARP_DATA_DIR -ErrorAction SilentlyContinue
        $env:LARP_NOPAUSE = 'legacy-value'
        $env:LAUNCH_NOPAUSE = '1'
        $env:LARP_TEST_CAPTURE = $capture
        $env:LARP_TEST_PIPELINES = $cache
        $out = & $env:ComSpec /d /c ('"' + $bat + '"') 2>&1 | Out-String
        $code = $LASTEXITCODE
        if ($code -ne 0) { throw "Defender prologue failed (exit $code): $($out.Trim())" }
        $rows = Get-Content -LiteralPath $capture
        if (-not ($rows | Where-Object { $_ -match '^OLD_CP=\d+$' })) { throw "the original console code page was not parsed" }
        if ($rows -notcontains "GAME=$game") { throw "selected game dir was not exported to config lookup: $($rows -join '; ')" }
        if ($rows -notcontains "DATA=$data") { throw "default LARP_DATA_DIR was not exported to config lookup: $($rows -join '; ')" }
        if ($rows -notcontains 'LEGACY=') { throw "legacy LARP_NOPAUSE leaked to config lookup: $($rows -join '; ')" }
        if ($rows -notcontains 'LAUNCH=') { throw "LAUNCH_NOPAUSE leaked to config lookup: $($rows -join '; ')" }

        $customData = Join-Path $root 'custom data'
        New-Item -ItemType Directory -Path $customData -Force | Out-Null
        $env:LARP_DATA_DIR = $customData
        $env:LARP_GAME_DIR = 'C:\Stale Game'
        $out = & $env:ComSpec /d /c ('"' + $bat + '"') 2>&1 | Out-String
        $code = $LASTEXITCODE
        if ($code -ne 0) { throw "Defender prologue with explicit data override failed (exit $code): $($out.Trim())" }
        $rows = Get-Content -LiteralPath $capture
        if (-not ($rows | Where-Object { $_ -match '^OLD_CP=\d+$' })) { throw "the original console code page was not parsed" }
        if ($rows -notcontains "GAME=$game") { throw "stale LARP_GAME_DIR was not replaced by selected game dir: $($rows -join '; ')" }
        if ($rows -notcontains "DATA=$customData") { throw "explicit LARP_DATA_DIR override was not preserved: $($rows -join '; ')" }

        Remove-Item -LiteralPath $capture -Force -ErrorAction SilentlyContinue
        $badGame = Join-Path $root 'missing game'
        [IO.File]::WriteAllText((Join-Path $root 'game-dir.txt'), $badGame + $crlf, [Text.UTF8Encoding]::new($false))
        $out = & $env:ComSpec /d /c ('"' + $bat + '"') 2>&1 | Out-String
        $code = $LASTEXITCODE
        if ($code -ne 10) { throw "invalid selected game dir did not fail closed (exit $code): $($out.Trim())" }
        if (Test-Path -LiteralPath $capture) { throw 'config --get pipelines ran with an invalid selected game directory.' }
    } finally {
        foreach ($name in $names) {
            if ($null -eq $previous[$name]) {
                Remove-Item "Env:$name" -ErrorAction SilentlyContinue
            } else {
                [Environment]::SetEnvironmentVariable($name, $previous[$name], 'Process')
            }
        }
        Remove-Item -LiteralPath $root -Recurse -Force -ErrorAction SilentlyContinue
    }
}
Test-LauncherPrologue
$line = @($lines | Where-Object { $_.StartsWith('powershell ') -and $_.Contains('-MpPreference') })
if ($line.Count -ne 1) {
    throw "Expected one PowerShell line that calls Defender, found $($line.Count)."
}
$line = $line[0]
# The path must come from the environment only, never be pasted into PowerShell source.
if ($line.Contains('%')) {
    throw 'The PowerShell line expands a cmd variable into its source.'
}

$marker = '-Command "'
if (-not $line.Contains($marker)) {
    throw 'Could not find the PowerShell command.'
}
$stub = '$global:StubPaths = @(); if (-not [string]::IsNullOrEmpty($env:STUB_EXISTING_PATH)) { $global:StubPaths = @($env:STUB_EXISTING_PATH.Split([char]124)) }; ' +
    'function Add-MpPreference { param($ExclusionPath, $ErrorAction) Write-Host (''STUB Add ['' + $ExclusionPath + '']''); if ($env:STUB_NOOP -ne ''1'') { $global:StubPaths += $ExclusionPath } }; ' +
    'function Remove-MpPreference { param($ExclusionPath, $ErrorAction) Write-Host (''STUB Remove ['' + $ExclusionPath + '']''); if ($env:STUB_NOOP -ne ''1'') { $global:StubPaths = @($global:StubPaths | Where-Object { $_ -ine $ExclusionPath }) } }; ' +
    'function Get-MpPreference { [pscustomobject]@{ ExclusionPath = @($global:StubPaths) } }; '
$testLine = $line.Replace($marker, $marker + $stub)

$tempRoot = Join-Path ([IO.Path]::GetTempPath()) ('larp-defender-launcher-test-' + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $tempRoot | Out-Null
$bat = Join-Path $tempRoot 'run-line.bat'
[IO.File]::WriteAllText($bat, "@echo off`r`n$testLine`r`nexit /b %ERRORLEVEL%`r`n", [Text.Encoding]::ASCII)

function Invoke-Line([string]$op, [AllowNull()][object]$path, [string]$existing = '', [bool]$noop = $false) {
    $env:LAUNCH_DEFENDER_OP = $op
    if ($null -eq $path) { Remove-Item Env:LARP_PIPELINE_CACHE_DIR -ErrorAction SilentlyContinue } else { $env:LARP_PIPELINE_CACHE_DIR = [string]$path }
    $env:LAUNCH_ROOT = 'C:\Larp Test'
    $env:LAUNCH_PIPELINES = if ($null -eq $path) { 'C:\Larp Test\cache\pipelines' } else { [string]$path }
    $env:STUB_EXISTING_PATH = $existing
    $env:STUB_NOOP = if ($noop) { '1' } else { '0' }
    try {
        $previousPreference = $ErrorActionPreference
        $ErrorActionPreference = 'Continue'
        $out = & $env:ComSpec /d /c "`"$bat`"" 2>&1 | Out-String
        $code = $LASTEXITCODE
        $ErrorActionPreference = $previousPreference
        return @{ Code = $code; Out = $out }
    } finally {
        Remove-Item Env:LAUNCH_DEFENDER_OP, Env:LARP_PIPELINE_CACHE_DIR, Env:LAUNCH_ROOT, Env:LAUNCH_PIPELINES, Env:STUB_EXISTING_PATH, Env:STUB_NOOP -ErrorAction SilentlyContinue
    }
}

$failures = @()
function Expect-Refused([string]$name, [string]$path) {
    $r = Invoke-Line 'Add' $path
    if ($r.Code -ne 3 -or $r.Out.Contains('STUB')) {
        $script:failures += "${name}: expected refusal (exit 3, Defender not called), got exit $($r.Code): $($r.Out.Trim())"
    }
}
function Expect-Applied([string]$name, [string]$op, [AllowNull()][object]$path, [string]$expected) {
    $existing = if ($op -eq 'Remove') { $expected } else { '' }
    $r = Invoke-Line $op $path $existing
    $want = "STUB $op [$expected]"
    # A line of its own reading INJECTED would mean part of the path ran as PowerShell.
    $injected = @($r.Out -split "`r?`n" | Where-Object { $_.Trim() -eq 'INJECTED' }).Count -gt 0
    if ($r.Code -ne 0 -or -not $r.Out.Contains($want) -or $injected) {
        $script:failures += "${name}: expected exit 0 and '$want', got exit $($r.Code): $($r.Out.Trim())"
    }
}

try {
    Expect-Refused 'drive root' 'C:\'
    Expect-Refused 'drive root without separator' 'C:'
    Expect-Refused 'drive root reached through ..' 'C:\Larp\..'
    Expect-Refused 'drive-relative path' 'C:pipelines'
    Expect-Refused 'UNC share root' '\\server\share'
    Expect-Refused 'UNC share root with separator' '\\server\share\'
    Expect-Refused 'relative path' 'cache\pipelines'
    Expect-Refused 'blank path' ' '
    Expect-Refused 'wildcard path' 'C:\Users\*\Temp'

    Expect-Applied 'path with an apostrophe' 'Add' "C:\Users\O'Brien\Larp & Co\cache\pipelines" "C:\Users\O'Brien\Larp & Co\cache\pipelines"
    Expect-Applied 'path that ends a quoted string' 'Add' "C:\Games\Larp'; Write-Host INJECTED; '\cache\pipelines" "C:\Games\Larp'; Write-Host INJECTED; '\cache\pipelines"
    Expect-Applied 'path made canonical' 'Remove' 'C:\Larp\bin\..\cache\pipelines\' 'C:\Larp\cache\pipelines'
    Expect-Applied 'folder on a UNC share' 'Add' '\\server\share\Larp\cache\pipelines' '\\server\share\Larp\cache\pipelines'
    Expect-Applied 'quoted override' 'Add' '"C:\Games\Larp & Co\cache\pipelines"' 'C:\Games\Larp & Co\cache\pipelines'
    Expect-Applied 'default path' 'Add' $null 'C:\Larp Test\cache\pipelines'
    $r = Invoke-Line 'Add' 'C:\Larp\cache\pipelines' '' $true
    if ($r.Code -ne 1 -or -not $r.Out.Contains('Defender did not retain')) { $failures += "add read-back failure: expected exit 1 when the exclusion is not retained, got exit $($r.Code): $($r.Out.Trim())" }
    $r = Invoke-Line 'Remove' 'C:\Larp\cache\pipelines' 'C:\Larp\cache\pipelines' $true
    if ($r.Code -ne 1 -or -not $r.Out.Contains('Defender still reports the removed exclusion')) { $failures += "remove read-back failure: expected exit 1 while the exclusion remains, got exit $($r.Code): $($r.Out.Trim())" }
    $r = Invoke-Line 'Remove' 'C:\Larp\cache\pipelines' 'C:\Users\*\Temp|C:\Larp\cache\pipelines'
    if ($r.Code -ne 0 -or -not $r.Out.Contains('STUB Remove [C:\Larp\cache\pipelines]')) { $failures += "wildcard existing exclusion: expected wildcard entries to be skipped while the target is read back, got exit $($r.Code): $($r.Out.Trim())" }
} finally {
    Remove-Item -LiteralPath $tempRoot -Recurse -Force -ErrorAction SilentlyContinue
}

if ($failures.Count) {
    $failures | ForEach-Object { Write-Host "FAIL $_" }
    throw "$($failures.Count) Defender exclusion launcher check(s) failed."
}
Write-Host 'Defender exclusion launcher: 18 path checks and prologue checks passed.'
exit 0
