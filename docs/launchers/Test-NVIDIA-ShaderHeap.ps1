param([Parameter(Mandatory = $true)][string]$Executable)

# Keep the runner unelevated. The setup command affects only the selected
# executable, and the actual run starts in a fresh process after read-back.
function Get-HeapStatus {
    $name = [regex]::Escape([IO.Path]::GetFileName($Executable))
    $lines = & $Executable nv-profile 2>$null
    if ($LASTEXITCODE -ne 0) { return }
    $lines | Where-Object { $_ -match "^${name}: " } | Select-Object -First 1
}

if ([Console]::IsInputRedirected) { return }
$status = Get-HeapStatus
if (!$status -or $status -notmatch ': in no profile, shader heap ') { return }

Write-Host $status
$choice = Read-Host 'Apply the NVIDIA shader-heap workaround for this executable? [1] 1024 MiB  [2] 2048 MiB  [Enter] Continue'
$size = switch ($choice) {
    '1' { 1024 }
    '2' { 2048 }
    default { return }
}

try {
    $setup = Start-Process -FilePath $Executable -ArgumentList @('nv-profile', '--this-exe', '--mb', $size) `
        -Verb RunAs -Wait -PassThru -ErrorAction Stop
    if ($setup.ExitCode -ne 0) { throw "Setup exited with code $($setup.ExitCode)." }
    $status = Get-HeapStatus
    $expectedBytes = '0x{0:X8}' -f ([long]$size * 1MB)
    if ($status -notmatch "shader heap $size MiB \($expectedBytes\)(?:,|$)") { throw "Could not verify $size MiB for the selected executable." }
    Write-Host $status
} catch {
    Write-Warning "NVIDIA shader-heap setup did not complete. $($_.Exception.Message) Continuing with the current driver profile."
}
