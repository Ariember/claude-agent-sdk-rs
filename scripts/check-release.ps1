#Requires -Version 7.0
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string] $Version,
    [Parameter(Mandatory)][string] $Ref
)

$ErrorActionPreference = 'Stop'
$metadata = cargo metadata --locked --no-deps --format-version 1 --manifest-path (Join-Path $PSScriptRoot '../Cargo.toml')
if ($LASTEXITCODE -ne 0) {
    throw 'Could not read the locked Cargo workspace.'
}
$workspace = $metadata | ConvertFrom-Json
$package = $workspace.packages | Where-Object name -CEQ 'claude-agent-sdk-stdio'
if ($null -eq $package -or $Version -cne $package.version -or $Ref -cne "refs/tags/v$Version") {
    throw 'The package version, requested version and selected release tag must match.'
}
$changelog = Get-Content -LiteralPath (Join-Path $PSScriptRoot '../CHANGELOG.md')
if ($changelog -cnotcontains "## [$Version]") {
    throw 'Add the release heading and notes to CHANGELOG.md before publishing.'
}
Write-Output "Verified $($package.name) v$Version"
