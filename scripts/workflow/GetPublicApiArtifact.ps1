#Requires -Version 7.6

# Entry point for the trusted workflow_run publisher to acquire one bounded producer artifact.
# It resolves exact GitHub metadata, streams only up to the archive budget, validates the ZIP
# without auto-extraction and atomically stages the expected JSON for the comment publisher.
# Ref: ../../.github/workflows/design.md#public-api-diff-publication.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string] $Repository,
    [Parameter(Mandatory)][long] $RunId,
    [Parameter(Mandatory)][long] $RunAttempt,
    [Parameter(Mandatory)][string] $ArtifactName,
    [Parameter(Mandatory)][string] $OutputPath
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
$VerbosePreference = 'Continue'

Import-Module (Join-Path $PSScriptRoot 'PublicApiComment.psm1') -Force
Get-PublicApiArtifact -Repository $Repository -RunId $RunId -RunAttempt $RunAttempt `
    -ArtifactName $ArtifactName -OutputPath $OutputPath
