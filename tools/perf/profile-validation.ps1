function Assert-CargoProfileDefined {
    [CmdletBinding()]
    param(
        [Parameter(Mandatory = $true)][string]$Root,
        [Parameter(Mandatory = $true)][string]$Profile
    )

    if ($Profile -eq 'release') {
        return
    }

    $manifestPath = Join-Path $Root 'Cargo.toml'
    if (-not (Test-Path -LiteralPath $manifestPath -PathType Leaf)) {
        throw "Cargo workspace manifest not found: $manifestPath"
    }

    $manifest = [System.IO.File]::ReadAllText($manifestPath)
    $profileHeader = '(?m)^[ \t]*\[profile\.' + [regex]::Escape($Profile) + '\][ \t]*(?:#.*)?$'
    if ($manifest -notmatch $profileHeader) {
        throw "Cargo profile '$Profile' is not defined in '$manifestPath'. Use 'release' until the profile is added to the workspace."
    }
}
