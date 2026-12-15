<#
.SYNOPSIS
  The ownership rule for the system-wide "NT Kernel Logger" ETW session, shared by
  profile-larp-cpu-elevated.ps1 and its regression test (tests\kernel-session.Tests.ps1).

.DESCRIPTION
  There is one "NT Kernel Logger" session for the whole system. samply records through it on
  Windows and leaves it running when it is stopped, so the elevated script has to stop it
  afterwards, but only when it can prove the session is the one this run's samply opened.

  The proof is the session's log file: samply writes the kernel trace to the -Etl path this
  run chose (a fresh folder), so a session logging to exactly that file is ours. The session
  is read through Get-EtwTraceSession, whose LocalFilePath does not depend on the Windows
  display language (the text logman prints is localized).

  Invoke-ScopedKernelRecording takes the three operations that touch the system as script
  blocks, so the test can replay the races with fakes and no real session is involved:
    GetSession   { }            -> $null, or an object with a LocalFilePath property
    StopSession  { }            -> stops the "NT Kernel Logger" session
    StartRecorder { }           -> a started process-like object (HasExited, ExitCode, Id, Kill())
#>

$script:KernelSessionName = 'NT Kernel Logger'

function Test-SameFile([string]$A, [string]$B) {
    if (-not $A -or -not $B) { return $false }
    $norm = { param($p) [IO.Path]::GetFullPath($p).TrimEnd('\').ToLowerInvariant() }
    try { return (& $norm $A) -eq (& $norm $B) } catch { return $false }
}

function Invoke-ScopedKernelRecording {
    param(
        [Parameter(Mandatory)][string]$Etl,
        [Parameter(Mandatory)][int]$DurationS,
        [Parameter(Mandatory)][scriptblock]$GetSession,
        [Parameter(Mandatory)][scriptblock]$StopSession,
        [Parameter(Mandatory)][scriptblock]$StartRecorder,
        # How long samply may take to open the session before the run is given up.
        [int]$StartTimeoutS = 15,
        [scriptblock]$Sleep = { param($s) Start-Sleep -Milliseconds ([int]($s * 1000)) }
    )
    # The outcome: Recorded (ours, stopped), NotStarted (refused or failed before owning it),
    # Incomplete (something else holds the session; it is left alone).
    $result = [ordered]@{ Outcome = 'NotStarted'; Owned = $false; Stopped = $false; Messages = @() }
    $say = { param($m) $result.Messages += $m }

    if (& $GetSession) {
        & $say "the $script:KernelSessionName session is already in use by another tool; not recording"
        return [pscustomobject]$result
    }

    $rec = & $StartRecorder
    & $say "recorder pid $($rec.Id) started"

    # Wait for samply to open the session on our file, while samply is still running. A
    # session on another file, or samply exiting first, means the session is not ours.
    $reason = "the recorder did not open the $script:KernelSessionName session within $StartTimeoutS s"
    $waited = 0.0
    while ($waited -lt $StartTimeoutS) {
        $s = & $GetSession
        if ($s) {
            # Our file in our fresh folder: ours, even if samply has exited since.
            if (Test-SameFile $s.LocalFilePath $Etl) {
                $result.Owned = $true
            } else {
                $reason = "the $script:KernelSessionName session logs to '$($s.LocalFilePath)', not '$Etl': another tool opened it; leaving it running"
            }
            break
        }
        if ($rec.HasExited) {
            $reason = "the recorder exited (code $($rec.ExitCode)) before it opened the $script:KernelSessionName session"
            break
        }
        & $Sleep 0.5
        $waited += 0.5
    }
    if (-not $result.Owned) {
        if (-not $rec.HasExited) { $rec.Kill() }
        & $say $reason
        if (& $GetSession) { $result.Outcome = 'Incomplete' }
        return [pscustomobject]$result
    }

    if ($rec.HasExited) {
        # samply died right after opening our session: stop it now so the trace stops growing.
        & $say "the recorder exited (code $($rec.ExitCode)) right after opening the session; stopping it, the trace is incomplete"
        & $StopSession
        $result.Stopped = $true
        $result.Outcome = 'Incomplete'
        return [pscustomobject]$result
    }
    & $say "recording for $DurationS s into $Etl"
    & $Sleep $DurationS
    # samply waits for Ctrl+C on Windows, so the one this run started is stopped here.
    if (-not $rec.HasExited) { $rec.Kill() }
    & $Sleep 2

    # Stop the session only if it still logs to our file: during the recording another tool
    # cannot open a second one, but samply may have closed ours and something else taken it.
    $s = & $GetSession
    if ($s -and (Test-SameFile $s.LocalFilePath $Etl)) {
        & $StopSession
        $result.Stopped = $true
        $result.Outcome = 'Recorded'
    } elseif ($s) {
        & $say "the $script:KernelSessionName session now logs to '$($s.LocalFilePath)': not ours; leaving it running"
        $result.Outcome = 'Incomplete'
    } else {
        $result.Outcome = 'Recorded'
    }
    [pscustomobject]$result
}
