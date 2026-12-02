#Requires -Version 7.6

# Standard validation calls this thin boundary after many_cpus test compilation. It forwards the
# optional artifact and tool overrides to the Pester-tested WindowsImports module, which owns the
# release example build and PE import policy.
[CmdletBinding()]
param(
    [AllowNull()]
    [AllowEmptyString()]
    [string] $ExecutablePath,

    [AllowNull()]
    [AllowEmptyString()]
    [string] $DumpbinPath
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true

$repositoryRoot = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..\..'))
Import-Module (Join-Path $PSScriptRoot 'WindowsImports.psm1') -Force

Invoke-WindowsImportValidation -RepositoryRoot $repositoryRoot `
    -ExecutablePath $ExecutablePath -DumpbinPath $DumpbinPath
