# Exercise the NVIDIA launcher's read-back checks with a cmd.exe stub; no GPU or elevation is needed.
$ErrorActionPreference = 'Stop'
$launcher = Join-Path $PSScriptRoot '..\2-Fix-NVIDIA-ShaderHeap-RunAsAdmin.bat'
$lines = Get-Content -LiteralPath $launcher
$start = -1
$end = -1
for ($i = 0; $i -lt $lines.Count; $i++) {
    if ($start -lt 0 -and $lines[$i].Trim() -eq 'echo Verifying current status:') {
        $start = $i
        continue
    }
    if ($start -ge 0 -and $lines[$i].Trim() -eq 'exit /b 1') {
        $end = $i
    }
}
if ($start -lt 0 -or $end -lt $start) {
    throw 'Could not locate the complete NVIDIA profile verification block.'
}
$block = ($lines[$start..$end] -join ([char]13 + [char]10))
$productionCall = '"%LAUNCH_ROOT%\bin\larp.exe" nv-profile > "%VERIFY_FILE%" 2>&1'
if (([regex]::Matches($block, [regex]::Escape($productionCall))).Count -ne 1) {
    throw 'Expected exactly one production nv-profile read-back call.'
}
$block = $block.Replace($productionCall, 'call "%LAUNCH_ROOT%\bin\larp.cmd" nv-profile > "%VERIFY_FILE%" 2>&1')

$tempRoot = Join-Path ([IO.Path]::GetTempPath()) ('larp-nv-verify-' + [guid]::NewGuid().ToString('N'))
$bin = Join-Path $tempRoot 'bin'
New-Item -ItemType Directory -Path $bin -Force | Out-Null
$stub = Join-Path $bin 'larp.cmd'
$harness = Join-Path $tempRoot 'run-verify.bat'
$profileFile = Join-Path $tempRoot 'profile-output.txt'
$crlf = [char]13 + [char]10
try {
    $stubLines = @(
        '@echo off',
        'if /i "%~1"=="nv-profile" (',
        '  type "%PROFILE_FILE%"',
        '  exit /b %VERIFY_EXIT%',
        ')',
        'exit /b 99'
    )
    [IO.File]::WriteAllText($stub, ($stubLines -join $crlf) + $crlf, [Text.Encoding]::ASCII)
    $prefixLines = @(
        '@echo off',
        'setlocal DisableDelayedExpansion',
        ('set "LAUNCH_ROOT=' + $tempRoot + '"'),
        'set "LAUNCH_PAUSE=rem"',
        'set "HEAP_MB=%TEST_HEAP_MB%"'
    )
    [IO.File]::WriteAllText($harness, ($prefixLines -join $crlf) + $crlf + $block + $crlf, [Text.Encoding]::ASCII)

    function Invoke-Verify([string]$output, [int]$exitCode, [int]$heapMb = 2048) {
        [IO.File]::WriteAllText($profileFile, $output, [Text.Encoding]::ASCII)
        $env:PROFILE_FILE = $profileFile
        $env:VERIFY_EXIT = [string]$exitCode
        $env:TEST_HEAP_MB = [string]$heapMb
        try {
            $command = '"' + $harness + '"'
            $text = & $env:ComSpec /d /c $command 2>&1 | Out-String
            return @{ Code = $LASTEXITCODE; Output = $text }
        } finally {
            Remove-Item Env:PROFILE_FILE, Env:VERIFY_EXIT, Env:TEST_HEAP_MB -ErrorAction SilentlyContinue
        }
    }

    $valid2048 = 'larp.exe: profile "Larp (shader heap)", matched application "larp.exe", shader heap 2048 MiB'
    $valid1024 = $valid2048.Replace('2048 MiB', '1024 MiB')
    $ok = Invoke-Verify $valid2048 0 2048
    if ($ok.Code -ne 0 -or -not $ok.Output.Contains('read back successfully')) {
        throw "Correct profile and heap must pass; got $($ok.Code): $($ok.Output.Trim())"
    }

    $ok1024 = Invoke-Verify $valid1024 0 1024
    if ($ok1024.Code -ne 0 -or -not $ok1024.Output.Contains('read back successfully')) {
        throw "Correct 1024 MiB profile must pass; got $($ok1024.Code): $($ok1024.Output.Trim())"
    }

    $wrongHeap = Invoke-Verify $valid1024 0 2048
    if ($wrongHeap.Code -ne 1 -or -not $wrongHeap.Output.Contains('read-back did not confirm')) {
        throw "Wrong heap must fail read-back; got $($wrongHeap.Code): $($wrongHeap.Output.Trim())"
    }

    $wrongProfile = Invoke-Verify ($valid2048.Replace('Larp (shader heap)', 'Larp')) 0 2048
    if ($wrongProfile.Code -ne 1 -or -not $wrongProfile.Output.Contains('read-back did not confirm')) {
        throw "Wrong profile must fail read-back; got $($wrongProfile.Code): $($wrongProfile.Output.Trim())"
    }

    $splitOutput = 'profile "Larp (shader heap)"' + $crlf + 'shader heap 2048 MiB'
    $splitLines = Invoke-Verify $splitOutput 0 2048
    if ($splitLines.Code -ne 1 -or -not $splitLines.Output.Contains('read-back did not confirm')) {
        throw "Profile and heap on separate lines must not pass; got $($splitLines.Code): $($splitLines.Output.Trim())"
    }

    $commandFailure = Invoke-Verify $valid2048 7 2048
    if ($commandFailure.Code -ne 7 -or -not $commandFailure.Output.Contains('read-back failed with code 7')) {
        throw "Read-back command failure must preserve its code; got $($commandFailure.Code): $($commandFailure.Output.Trim())"
    }
} finally {
    Remove-Item -LiteralPath $tempRoot -Recurse -Force -ErrorAction SilentlyContinue
}

Write-Host 'NVIDIA profile read-back: 6 cases passed.'
exit 0
