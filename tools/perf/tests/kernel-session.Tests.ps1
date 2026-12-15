<#
.SYNOPSIS
  Regression test for kernel-session.ps1: replays the races around the system-wide
  "NT Kernel Logger" session with fakes. No real ETW session is queried, started or stopped,
  and no elevation is needed.

  powershell -NoProfile -ExecutionPolicy Bypass -File tools\perf\tests\kernel-session.Tests.ps1
#>
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot '..\kernel-session.ps1')

$ours = 'C:\profiles\run1\larp-cpu.kernel.etl'
$theirs = 'C:\Windows\Temp\other-tool.etl'
$failures = 0

# One fake world per case. $Sessions lists what successive GetSession calls see: $null (no
# session) or the file the session logs to; the last entry repeats. $ExitAt: the GetSession
# call at which the fake recorder has exited (0: already exited when it is first checked).
function New-World([object[]]$Sessions, [int]$ExitAt = -1, [int]$ExitCode = 0) {
    $w = [pscustomobject]@{ Calls = 0; Stops = 0; Started = 0; Killed = 0; Sessions = $Sessions; ExitAt = $ExitAt; Rec = $null }
    $rec = [pscustomobject]@{ Id = 4242; ExitCode = $ExitCode; Exited = $false; World = $w }
    $rec | Add-Member ScriptProperty HasExited { $this.Exited -or ($this.World.ExitAt -ge 0 -and $this.World.Calls -gt $this.World.ExitAt) }
    $rec | Add-Member ScriptMethod Kill { $this.Exited = $true; $this.World.Killed++ }
    $w.Rec = $rec
    $w
}
function Invoke-Case([string]$Name, $World, [scriptblock]$Check) {
    $w = $World
    $r = Invoke-ScopedKernelRecording -Etl $ours -DurationS 60 -StartTimeoutS 2 -Sleep { param($s) } `
        -GetSession {
            $i = [math]::Min($w.Calls, $w.Sessions.Count - 1); $w.Calls++
            $f = $w.Sessions[$i]
            if ($f) { [pscustomobject]@{ LocalFilePath = $f } }
        } `
        -StopSession { $w.Stops++ } `
        -StartRecorder { $w.Started++; $w.Rec }
    try {
        & $Check $r $w
        "ok    $Name"
    } catch {
        "FAIL  $Name : $($_.Exception.Message)"
        "      outcome=$($r.Outcome) owned=$($r.Owned) stopped=$($r.Stopped) stops=$($w.Stops) killed=$($w.Killed)"
        $r.Messages | ForEach-Object { "      | $_" }
        $script:failures++
    }
}
function Assert($cond, [string]$what) { if (-not $cond) { throw $what } }

Invoke-Case 'a session already running: nothing is started or stopped' (New-World @($theirs)) {
    param($r, $w)
    Assert ($r.Outcome -eq 'NotStarted') 'outcome NotStarted'
    Assert ($w.Started -eq 0) 'recorder not started'
    Assert ($w.Stops -eq 0) 'no stop'
}

# The reviewers' case: free at first, the recorder fails at once, another tool takes the session.
Invoke-Case 'failed start, then another tool opens the session: it is left running' (New-World @($null, $theirs) -ExitAt 0 -ExitCode 1) {
    param($r, $w)
    Assert ($w.Stops -eq 0) 'no stop of a session that is not ours'
    Assert ($r.Outcome -eq 'Incomplete') 'outcome Incomplete'
    Assert (-not $r.Owned) 'not owned'
}

Invoke-Case 'the recorder exits before any session exists: nothing to stop' (New-World @($null) -ExitAt 0 -ExitCode 1) {
    param($r, $w)
    Assert ($w.Stops -eq 0) 'no stop'
    Assert ($r.Outcome -eq 'NotStarted') 'outcome NotStarted'
    Assert ($r.Messages -match 'exited \(code 1\) before') 'reports the early exit'
}

Invoke-Case 'another tool wins the race while the recorder starts: recorder stopped, session left' (New-World @($null, $null, $theirs)) {
    param($r, $w)
    Assert ($w.Stops -eq 0) 'no stop'
    Assert ($w.Killed -eq 1) 'our recorder is stopped'
    Assert ($r.Outcome -eq 'Incomplete') 'outcome Incomplete'
}

Invoke-Case 'normal run: our session is stopped once' (New-World @($null, $ours)) {
    param($r, $w)
    Assert ($r.Owned) 'owned'
    Assert ($w.Stops -eq 1) 'stopped once'
    Assert ($w.Killed -eq 1) 'recorder stopped after the duration'
    Assert ($r.Outcome -eq 'Recorded') 'outcome Recorded'
}

Invoke-Case 'our session replaced by another before cleanup: left running' (New-World @($null, $ours, $theirs)) {
    param($r, $w)
    Assert ($w.Stops -eq 0) 'no stop'
    Assert ($r.Outcome -eq 'Incomplete') 'outcome Incomplete'
}

Invoke-Case 'our session already gone at cleanup: nothing to stop' (New-World @($null, $ours, $null)) {
    param($r, $w)
    Assert ($w.Stops -eq 0) 'no stop'
    Assert ($r.Outcome -eq 'Recorded') 'outcome Recorded'
}

Invoke-Case 'the recorder dies right after opening our session: ours is stopped at once' (New-World @($null, $ours) -ExitAt 1 -ExitCode 3) {
    param($r, $w)
    Assert ($r.Owned) 'owned (our file)'
    Assert ($w.Stops -eq 1) 'stopped so the trace stops growing'
    Assert ($r.Outcome -eq 'Incomplete') 'outcome Incomplete'
}

Invoke-Case 'no session within the timeout: recorder stopped, nothing else' (New-World @($null)) {
    param($r, $w)
    Assert ($w.Stops -eq 0) 'no stop'
    Assert ($w.Killed -eq 1) 'recorder stopped'
    Assert ($r.Outcome -eq 'NotStarted') 'outcome NotStarted'
}

Invoke-Case 'the file match ignores case and a trailing separator' (New-World @($null, $ours.ToUpperInvariant())) {
    param($r, $w)
    Assert ($r.Owned) 'owned'
    Assert ($w.Stops -eq 1) 'stopped once'
}

if ($failures) { "$failures case(s) failed"; exit 1 }
'all cases passed'
