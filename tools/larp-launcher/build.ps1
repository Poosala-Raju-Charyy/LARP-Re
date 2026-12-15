# Builds LarpLauncher.exe using the built-in Windows .NET Framework 4.0 C# compiler.
# Zero external toolchains or downloads required.
param(
    [string]$OutputDirectory
)

$ErrorActionPreference = 'Stop'
$here = $PSScriptRoot
$repo = Split-Path -Parent (Split-Path -Parent $here)
$csc = Join-Path $env:WINDIR 'Microsoft.NET\Framework64\v4.0.30319\csc.exe'
if (-not (Test-Path -LiteralPath $csc)) {
    throw "Built-in .NET Framework C# compiler not found at: $csc"
}

$outDir = if ($OutputDirectory) {
    [IO.Path]::GetFullPath($OutputDirectory)
} else {
    Join-Path $repo 'target\launcher'
}
New-Item -ItemType Directory -Force -Path $outDir | Out-Null
$exe = Join-Path $outDir 'LarpLauncher.exe'

$sources = @(
    (Join-Path $here 'Theme.cs'),
    (Join-Path $here 'SystemInfo.cs'),
    (Join-Path $here 'Config.cs'),
    (Join-Path $here 'LauncherForm.cs')
)

& $csc -nologo -target:winexe -platform:x64 -optimize+ -warn:4 -warnaserror+ `
    "-out:$exe" `
    -r:System.dll `
    -r:System.Drawing.dll `
    -r:System.Windows.Forms.dll `
    @sources

if ($LASTEXITCODE -ne 0) {
    throw "LarpLauncher.exe compilation failed with exit code $LASTEXITCODE."
}

Write-Host "Built $exe"
