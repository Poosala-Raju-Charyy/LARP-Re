<#
.SYNOPSIS
  Records a CPU sampling profile of the running larp.exe with samply for a fixed time and
  saves it for offline analysis (tools/perf/profile-summary). Asks for an administrator
  prompt once (ETW kernel tracing needs it).

.DESCRIPTION
  On Windows, `samply record -p <pid>` ignores its duration and waits for Ctrl+C, and it keeps
  the "NT Kernel Logger" session (and a growing <out>.kernel.etl) alive until then. So the
  elevated part (profile-larp-cpu-elevated.ps1) starts samply, waits -DurationS, and stops
  that samply and the kernel session it opened: it refuses to record if another tool already
  holds the "NT Kernel Logger" session, and it stops no other samply. The trace is then
  converted with `samply import`, which needs no elevation. Tested with samply 0.13.1.

  Output in -OutDir: larp-cpu.kernel.etl (raw trace, deleted unless -KeepEtl),
  larp-cpu.json.gz (profile), larp-cpu.json.syms.json (symbols, where samply finds PDBs:
  a larp.exe built locally has its larp.pdb next to it; the official package has none).
  Read-only towards the game: it only samples.

.EXAMPLE
  powershell -File tools\perf\profile-larp-cpu.ps1 -DurationS 60 -OutDir .\larp-profile\candidate
#>
param(
    [int]$DurationS = 60,
    [string]$OutDir = (Join-Path (Get-Location) ("larp-profile-" + (Get-Date -Format 'yyyyMMdd-HHmmss'))),
    [int]$RateHz = 1000,
    [switch]$KeepEtl,
    # The process to sample. Default: the larp process with the largest working set.
    [int]$ProcessId = 0,
    [string]$ProcessName = 'larp'
)
$ErrorActionPreference = 'Stop'
$samply = (Get-Command samply -ErrorAction SilentlyContinue).Source
if (-not $samply) { throw "samply is not on PATH (cargo install samply --locked)" }
$p = if ($ProcessId) { Get-Process -Id $ProcessId -ErrorAction SilentlyContinue }
     else { Get-Process $ProcessName -ErrorAction SilentlyContinue | Sort-Object WorkingSet64 -Descending | Select-Object -First 1 }
if (-not $p) { throw "no process to sample (-ProcessId $ProcessId, -ProcessName '$ProcessName')" }
New-Item -ItemType Directory -Force $OutDir | Out-Null
# Full path: the elevated process starts in another working directory.
$OutDir = (Resolve-Path -LiteralPath $OutDir).ProviderPath
$out = Join-Path $OutDir 'larp-cpu.json.gz'
$etl = Join-Path $OutDir 'larp-cpu.kernel.etl'
$log = Join-Path $OutDir 'samply-record.log'
# The elevated part proves the kernel session is this run's by its log file, so that file
# must be new to this run.
if (Test-Path -LiteralPath $etl) { throw "$etl already exists: choose a new -OutDir" }

# The elevated part (record, wait, stop what it started) is a script of the repository; the
# values reach it as -File parameters, each quoted for the command line, so no path is ever
# parsed as PowerShell in the administrator session. Windows paths cannot contain '"'.
$elevated = Join-Path $PSScriptRoot 'profile-larp-cpu-elevated.ps1'
$quote = { param($v) '"' + $v + '"' }
$argv = @(
    '-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', (& $quote $elevated),
    '-Samply', (& $quote $samply), '-ProcessId', $p.Id, '-RateHz', $RateHz, '-DurationS', $DurationS,
    '-Out', (& $quote $out), '-Etl', (& $quote $etl), '-Log', (& $quote $log)
)

"recording pid $($p.Id) for $DurationS s (an administrator prompt opens once)"
Start-Process powershell -Verb RunAs -Wait -WindowStyle Minimized -ArgumentList $argv | Out-Null
if (-not (Test-Path -LiteralPath $etl)) { throw "no trace at $etl; see $log" }

"converting $etl ($([int]((Get-Item -LiteralPath $etl).Length / 1MB)) MB) with samply import"
& $samply import $etl -s -n --unstable-presymbolicate -o $out 2>&1 | Select-Object -Last 3
if (-not $KeepEtl -and (Test-Path -LiteralPath $out)) { Remove-Item -LiteralPath $etl -Force }
Get-ChildItem -LiteralPath $OutDir | Select-Object Name, Length | Format-Table -AutoSize | Out-String
