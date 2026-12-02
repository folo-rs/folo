#Requires -Version 7.6

# Validates many_cpus release executables for Standard validation. The module owns the
# representative example build, Cargo artifact resolution, Visual Studio tool discovery, PE import
# inspection and the exact symbol policy; the thin entry point forwards caller inputs to this
# boundary.
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true

Import-Module (Join-Path $PSScriptRoot 'CargoExecutable.psm1') -Force

$script:ForbiddenCpuSetImports = @(
    'GetProcessDefaultCpuSetMasks',
    'GetThreadSelectedCpuSetMasks',
    'SetThreadSelectedCpuSetMasks'
)

function Get-WindowsImportInspector {
    [CmdletBinding()]
    [OutputType([string])]
    param(
        [AllowNull()]
        [AllowEmptyString()]
        [string] $ExplicitPath
    )

    if (-not [string]::IsNullOrWhiteSpace($ExplicitPath)) {
        $resolved = Resolve-Path -LiteralPath $ExplicitPath -ErrorAction Stop
        return $resolved.ProviderPath
    }

    $command = Get-Command dumpbin.exe -CommandType Application -ErrorAction SilentlyContinue
    if ($command) {
        return $command.Source
    }

    $programFilesX86 = ${env:ProgramFiles(x86)}
    if ([string]::IsNullOrWhiteSpace($programFilesX86)) {
        throw 'Program Files (x86) is unavailable, so Visual Studio tool discovery cannot continue.'
    }

    $vswhere = Join-Path $programFilesX86 'Microsoft Visual Studio\Installer\vswhere.exe'
    if (-not (Test-Path -LiteralPath $vswhere -PathType Leaf)) {
        throw "Visual Studio Installer did not provide '$vswhere'; dumpbin cannot be inspected."
    }

    $installationPaths = @(
        & $vswhere -latest -products '*' `
            -requires 'Microsoft.VisualStudio.Component.VC.Tools.x86.x64' `
            -property installationPath |
            Where-Object { -not [string]::IsNullOrWhiteSpace($_) }
    )
    if ($installationPaths.Count -ne 1) {
        throw 'Visual Studio tool discovery did not identify exactly one C++ tool installation.'
    }

    $toolsRoot = Join-Path $installationPaths[0] 'VC\Tools\MSVC'
    $candidates = @(
        Get-ChildItem -LiteralPath $toolsRoot -Recurse -File -Filter dumpbin.exe -ErrorAction Stop |
            Where-Object {
                $_.FullName -match '[\\/]bin[\\/]Hostx64[\\/]x64[\\/]dumpbin\.exe$'
            } |
            Sort-Object -Property FullName -Descending
    )
    if ($candidates.Count -eq 0) {
        throw "Visual Studio C++ tools did not contain an x64 dumpbin under '$toolsRoot'."
    }

    return $candidates[0].FullName
}

function Assert-NoForbiddenWindowsImport {
    [CmdletBinding()]
    param(
        [Parameter(Mandatory)]
        [AllowEmptyCollection()]
        [AllowEmptyString()]
        [string[]] $DumpbinOutput
    )

    $text = $DumpbinOutput -join [Environment]::NewLine
    if ($text -notmatch '(?m)^Dump of file ') {
        throw 'dumpbin output did not identify an inspected PE file.'
    }
    if ($text -notmatch '(?m)^\s*Section contains the following imports:') {
        throw 'dumpbin output did not contain a PE import section.'
    }

    foreach ($name in $script:ForbiddenCpuSetImports) {
        $pattern = '(?m)^\s+\S+\s+' + [regex]::Escape($name) + '\s*$'
        if ($text -cmatch $pattern) {
            throw "The inspected executable statically imports '$name'."
        }
    }
}

function Invoke-WindowsImportValidation {
    [CmdletBinding()]
    param(
        [Parameter(Mandatory)]
        [string] $RepositoryRoot,

        [AllowNull()]
        [AllowEmptyString()]
        [string] $ExecutablePath,

        [AllowNull()]
        [AllowEmptyString()]
        [string] $DumpbinPath
    )

    if (-not $IsWindows) {
        throw 'PE import validation requires Windows.'
    }

    if ([string]::IsNullOrWhiteSpace($ExecutablePath)) {
        $targetName = 'many_cpus_spawn_on_inherited_processors'

        Push-Location -LiteralPath $RepositoryRoot
        try {
            $cargoMessage = @(
                & cargo build -p many_cpus --example $targetName `
                    --release --all-features --locked --message-format=json-render-diagnostics
            )
        } finally {
            Pop-Location
        }

        $ExecutablePath = Resolve-CargoExecutable -CargoMessage $cargoMessage `
            -TargetName $targetName
    }

    $executable = Get-Item -LiteralPath $ExecutablePath -ErrorAction Stop
    $inspector = Get-WindowsImportInspector -ExplicitPath $DumpbinPath
    $dumpbinOutput = @(
        & $inspector /nologo /imports $executable.FullName |
            Where-Object { -not [string]::IsNullOrWhiteSpace($_) }
    )

    Assert-NoForbiddenWindowsImport -DumpbinOutput $dumpbinOutput
}

Export-ModuleMember -Function Assert-NoForbiddenWindowsImport, Invoke-WindowsImportValidation
