# Builds LarpLauncher.exe, verifies all referenced LARP_* env vars exist in
# docs/environment-variables.md, and runs the headless --self-test suite.
$ErrorActionPreference = 'Stop'
$here = $PSScriptRoot
$repo = Split-Path -Parent (Split-Path -Parent $here)

& (Join-Path $here 'build.ps1')
if ($LASTEXITCODE -ne 0) {
    throw "LarpLauncher.exe build failed with exit code $LASTEXITCODE."
}

$docsPath = Join-Path $repo 'docs\environment-variables.md'
$docsText = Get-Content -Raw -LiteralPath $docsPath
$vars = Select-String -Path (Join-Path $here '*.cs') -Pattern 'LARP_[A-Z0-9_]+' -AllMatches |
    ForEach-Object { $_.Matches.Value } | Sort-Object -Unique
$missing = @()
foreach ($v in $vars) {
    if (-not $docsText.Contains($v)) {
        $missing += $v
    }
}
if ($missing.Count -gt 0) {
    throw ("Undocumented LARP_* variable(s) referenced by tools/larp-launcher: " + ($missing -join ', '))
}
Write-Host ("Verified {0} LARP_* environment variable references against docs/environment-variables.md." -f $vars.Count)

$exe = Join-Path $repo 'target\launcher\LarpLauncher.exe'
$stderrLog = [IO.Path]::GetTempFileName()
try {
    $p = Start-Process -FilePath $exe -ArgumentList '--self-test' -NoNewWindow -Wait -PassThru -RedirectStandardError $stderrLog
    if ($p.ExitCode -ne 0) {
        $errText = (Get-Content -Raw -LiteralPath $stderrLog -ErrorAction SilentlyContinue)
        if ($errText) {
            Write-Host $errText
        }
        throw "LarpLauncher.exe --self-test failed with exit code $($p.ExitCode)."
    }
} finally {
    Remove-Item -LiteralPath $stderrLog -Force -ErrorAction SilentlyContinue
}
Write-Host "LarpLauncher.exe --self-test passed."
