# Exercise the shared launcher's crash-log handler without starting the game.
# The production larp.exe call is replaced only in the extracted test copy by a .cmd stub,
# so both successful and failing zip-logs exits can be checked through cmd.exe.
$ErrorActionPreference = 'Stop'
$helper = Join-Path $PSScriptRoot '..\_larp-launch.bat'
$lines = Get-Content -LiteralPath $helper
$start = -1
$end = -1
for ($i = 0; $i -lt $lines.Count; $i++) {
    if ($start -lt 0 -and $lines[$i].Trim() -eq 'set "LAUNCH_RC=%RC%"') {
        $start = $i
        continue
    }
    if ($start -ge 0 -and $lines[$i].Trim() -eq 'exit /b %LAUNCH_RC%') {
        $end = $i
        break
    }
}
if ($start -lt 0 -or $end -lt $start) {
    throw 'Could not locate the complete crash-log handler in _larp-launch.bat.'
}
$block = ($lines[$start..$end] -join ([char]13 + [char]10))
$productionCall = '"%LAUNCH_ROOT%\bin\larp.exe" zip-logs'
if (-not $block.Contains($productionCall)) {
    throw 'The crash-log handler no longer calls larp.exe zip-logs exactly once.'
}
$block = $block.Replace($productionCall, 'call "%LAUNCH_ROOT%\bin\larp.cmd" zip-logs')

$tempRoot = Join-Path ([IO.Path]::GetTempPath()) ('larp-launch-failure-' + [guid]::NewGuid().ToString('N'))
$bin = Join-Path $tempRoot 'bin'
New-Item -ItemType Directory -Path $bin -Force | Out-Null
$stub = Join-Path $bin 'larp.cmd'
$harness = Join-Path $tempRoot 'run-handler.bat'
$crlf = [char]13 + [char]10
try {
    $stubLines = @(
        '@echo off',
        'if /i "%~1"=="zip-logs" (',
        '  echo zip-logs-called',
        '  exit /b %ZIP_LOGS_RC%',
        ')',
        'exit /b 99'
    )
    [IO.File]::WriteAllText($stub, ($stubLines -join $crlf) + $crlf, [Text.Encoding]::ASCII)
    $prefixLines = @(
        '@echo off',
        'setlocal DisableDelayedExpansion',
        ('set "LAUNCH_ROOT=' + $tempRoot + '"'),
        'set "LAUNCH_PAUSE=rem"',
        'set "RC=%TEST_RUN_RC%"'
    )
    [IO.File]::WriteAllText($harness, ($prefixLines -join $crlf) + $crlf + $block + $crlf, [Text.Encoding]::ASCII)

    function Invoke-Handler([int]$runCode, [int]$zipCode) {
        $env:TEST_RUN_RC = [string]$runCode
        $env:ZIP_LOGS_RC = [string]$zipCode
        try {
            $command = '"' + $harness + '"'
            $output = & $env:ComSpec /d /c $command 2>&1 | Out-String
            return @{ Code = $LASTEXITCODE; Output = $output }
        } finally {
            Remove-Item Env:TEST_RUN_RC, Env:ZIP_LOGS_RC -ErrorAction SilentlyContinue
        }
    }

    $success = Invoke-Handler 0 0
    if ($success.Code -ne 0 -or $success.Output.Contains('zip-logs-called')) {
        throw "Successful game run must skip zip-logs and return 0; got $($success.Code): $($success.Output.Trim())"
    }

    $archiveOk = Invoke-Handler 17 0
    if ($archiveOk.Code -ne 17 -or -not $archiveOk.Output.Contains('zip-logs-called') -or $archiveOk.Output.Contains('WARNING: zip-logs failed')) {
        throw "Failed game run must archive logs and preserve exit 17 when archiving succeeds; got $($archiveOk.Code): $($archiveOk.Output.Trim())"
    }

    $archiveFailed = Invoke-Handler 23 9
    if ($archiveFailed.Code -ne 23 -or -not $archiveFailed.Output.Contains('zip-logs-called') -or -not $archiveFailed.Output.Contains('WARNING: zip-logs failed')) {
        throw "Failed game run must preserve exit 23 and warn when zip-logs fails; got $($archiveFailed.Code): $($archiveFailed.Output.Trim())"
    }
} finally {
    Remove-Item -LiteralPath $tempRoot -Recurse -Force -ErrorAction SilentlyContinue
}

Write-Host 'Launcher crash-log handler: 3 cases passed.'
exit 0
