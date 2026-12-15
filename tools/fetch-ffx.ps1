<#
.SYNOPSIS
Fetches the FidelityFX SDK v2.4.0 files crates/larp-gpu/build.rs compiles the
frame-interpolation passes from. Run it once before the first build for a
Windows target; the build itself never fetches.

.DESCRIPTION
Reads the SDK commit and the file list (FILES, with the SHA-256 beside each)
from crates/larp-gpu/build.rs, downloads each file from the SDK's repository
on GitHub and checks its SHA-256. Nothing is written for a file that does not
match.

By default the files go to target\ffx-fg-v2.4.0\stock, where build.rs
reads them, with CRLF line endings as the patches expect. With -Dest they go
to that folder, in the SDK's layout, for LARP_FFX_DIR (e.g. to copy to an
offline builder).

.EXAMPLE
powershell -ExecutionPolicy Bypass -File tools\fetch-ffx.ps1

.EXAMPLE
powershell -ExecutionPolicy Bypass -File tools\fetch-ffx.ps1 -Dest D:\ffx
$env:LARP_FFX_DIR = 'D:\ffx'; cargo build --frozen
#>
param(
    [string]$Dest
)

$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent $PSScriptRoot
if (-not $Dest) {
    $Dest = Join-Path $repo 'target\ffx-fg-v2.4.0\stock'
}
$buildRs = Get-Content -Raw (Join-Path $repo 'crates\larp-gpu\build.rs')

$sdk = [regex]::Match($buildRs, 'const SDK: &str = "([0-9a-f]{40})";').Groups[1].Value
if (-not $sdk) { throw 'build.rs: no SDK commit' }
$files = [regex]::Matches($buildRs, '// sha256: ([0-9a-f]{64})\s*\(\s*"([^"]+)"') |
    ForEach-Object { @{ Sha256 = $_.Groups[1].Value; Path = $_.Groups[2].Value } }
if (@($files).Count -eq 0) { throw 'build.rs: no FILES' }
# Each path stays under the SDK's folder and $Dest, as linux/fetch-ffx.sh checks.
# \z: .NET's $ also matches before a last newline.
foreach ($file in $files) {
    if ($file.Path -cnotmatch '^[A-Za-z0-9_][A-Za-z0-9_./-]*\z' -or $file.Path.Contains('..')) {
        throw "build.rs: not a FILES entry: $($file.Path)"
    }
}

# Windows PowerShell 5.1 does not offer TLS 1.2 by default.
[Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

$failed = 0
foreach ($file in $files) {
    $to = Join-Path $Dest ($file.Path -replace '/', '\')
    $part = "$to.part"
    New-Item -ItemType Directory -Force -Path (Split-Path -Parent $to) | Out-Null
    $url = "https://raw.githubusercontent.com/GPUOpen-LibrariesAndSDKs/FidelityFX-SDK/$sdk/$($file.Path)"
    Invoke-WebRequest -UseBasicParsing -Uri $url -OutFile $part
    $actual = (Get-FileHash -Algorithm SHA256 $part).Hash.ToLowerInvariant()
    if ($actual -ne $file.Sha256) {
        Remove-Item $part
        Write-Host "$($file.Path): SHA-256 $actual, expected $($file.Sha256)"
        $failed++
        continue
    }
    # As a Windows checkout of the SDK has them and the patches expect: LF as CRLF.
    $lf = [IO.File]::ReadAllBytes($part)
    $out = New-Object System.IO.MemoryStream
    for ($i = 0; $i -lt $lf.Length; $i++) {
        if ($lf[$i] -eq 10 -and ($i -eq 0 -or $lf[$i - 1] -ne 13)) { $out.WriteByte(13) }
        $out.WriteByte($lf[$i])
    }
    [IO.File]::WriteAllBytes($part, $out.ToArray())
    Move-Item -Force $part $to
    Write-Host "ok  $($file.Path)"
}
if ($failed) { throw "$failed of $(@($files).Count) files did not match" }
Write-Host "$(@($files).Count) files of FidelityFX SDK v2.4.0 ($sdk) in $Dest"
