# Tests the path validation and Defender read-back in 2b-Optional-Defender-Exclusion-RunAsAdmin.bat without
# touching Windows Defender and without Administrator: the launcher's own PowerShell line
# runs through cmd.exe, as the launcher runs it, with Add-MpPreference and
# Remove-MpPreference and Get-MpPreference replaced by stand-ins that verify add/remove read-back.
$ErrorActionPreference = 'Stop'

$launcher = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..\2b-Optional-Defender-Exclusion-RunAsAdmin.bat'))
$lines = Get-Content -LiteralPath $launcher

$linesByOperation = @{
    Add = @($lines | Where-Object { $_.StartsWith('powershell ') -and $_.Contains('Add-MpPreference -ExclusionPath') })
    Remove = @($lines | Where-Object { $_.StartsWith('powershell ') -and $_.Contains('Remove-MpPreference -ExclusionPath') })
}
if ($linesByOperation.Add.Count -ne 1 -or $linesByOperation.Remove.Count -ne 1) {
    throw "Expected one PowerShell Add and one Remove line, found $($linesByOperation.Add.Count) and $($linesByOperation.Remove.Count)."
}

$marker = '-Command "'
$stub = '$global:StubPaths = @(); if (-not [string]::IsNullOrEmpty($env:STUB_EXISTING_PATH)) { $global:StubPaths = @($env:STUB_EXISTING_PATH.Split([char]124)) }; ' +
    'function Add-MpPreference { param($ExclusionPath, $ErrorAction) Write-Host (''STUB Add ['' + $ExclusionPath + '']''); if ($env:STUB_NOOP -ne ''1'') { $global:StubPaths += $ExclusionPath } }; ' +
    'function Remove-MpPreference { param($ExclusionPath, $ErrorAction) Write-Host (''STUB Remove ['' + $ExclusionPath + '']''); if ($env:STUB_NOOP -ne ''1'') { $global:StubPaths = @($global:StubPaths | Where-Object { $_ -ine $ExclusionPath }) } }; ' +
    'function Get-MpPreference { [pscustomobject]@{ ExclusionPath = @($global:StubPaths) } }; '
$testLines = @{}
foreach ($op in @('Add', 'Remove')) {
    $line = $linesByOperation[$op][0]
    # The path must come from the environment only, never be pasted into PowerShell source.
    if ($line.Contains('%')) { throw 'The PowerShell line expands a cmd variable into its source.' }
    if (-not $line.Contains($marker)) { throw "Could not find the PowerShell $op command." }
    $testLines[$op] = $line.Replace($marker, $marker + $stub)
}
$tempRoot = Join-Path ([IO.Path]::GetTempPath()) ('larp-defender-launcher-test-' + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $tempRoot | Out-Null
$batByOperation = @{ Add = (Join-Path $tempRoot 'run-add.bat'); Remove = (Join-Path $tempRoot 'run-remove.bat') }
foreach ($op in @('Add', 'Remove')) {
    [IO.File]::WriteAllText($batByOperation[$op], "@echo off`r`n$($testLines[$op])`r`nexit /b %ERRORLEVEL%`r`n", [Text.Encoding]::ASCII)
}

function Invoke-Line([string]$op, [AllowNull()][object]$path, [string]$existing = '', [bool]$noop = $false) {
    if ($null -eq $path) { Remove-Item Env:LARP_PIPELINE_CACHE_DIR -ErrorAction SilentlyContinue } else { $env:LARP_PIPELINE_CACHE_DIR = [string]$path }
    $env:LAUNCH_ROOT = 'C:\Larp Test'
    $env:LAUNCH_PIPELINES = if ($null -eq $path) { 'C:\Larp Test\cache\pipelines' } else { [string]$path }
    $env:PIPELINES = $env:LAUNCH_PIPELINES
    $env:STUB_EXISTING_PATH = $existing
    $env:STUB_NOOP = if ($noop) { '1' } else { '0' }
    try {
        $previousPreference = $ErrorActionPreference
        $ErrorActionPreference = 'Continue'
        $out = & $env:ComSpec /d /c "`"$($batByOperation[$op])`"" 2>&1 | Out-String
        $code = $LASTEXITCODE
        $ErrorActionPreference = $previousPreference
        return @{ Code = $code; Out = $out }
    } finally {
        Remove-Item Env:LARP_PIPELINE_CACHE_DIR, Env:LAUNCH_ROOT, Env:LAUNCH_PIPELINES, Env:PIPELINES, Env:STUB_EXISTING_PATH, Env:STUB_NOOP -ErrorAction SilentlyContinue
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
Write-Host 'Defender exclusion launcher: 18 checks passed.'
exit 0
