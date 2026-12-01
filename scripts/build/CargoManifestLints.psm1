#Requires -Version 7.6

# Checks stable-only Cargo manifest lints without exposing `[lints.cargo]` to the MSRV Cargo or
# pinned nightly toolchains. The overlay preserves the manifest fields Cargo evaluates while
# replacing source and dependency resolution with small independent targets.
# Ref: docs/build-and-tooling.md#cargo-manifest-lints.
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true

Import-Module (Join-Path $PSScriptRoot '..' 'utility' 'ProcessCapture.psm1') -Force

# Reads the development toolchain pin from the repository rust-toolchain manifest.
function Get-CargoPinnedToolchain {
    [CmdletBinding()]
    [OutputType([string])]
    param([Parameter(Mandatory)][string] $RepositoryRoot)

    $manifest = Join-Path $RepositoryRoot 'rust-toolchain.toml'
    $contents = [IO.File]::ReadAllText($manifest)
    $match = [regex]::Match($contents, '(?m)^\s*channel\s*=\s*"([^"]+)"\s*$')
    if (-not $match.Success) {
        throw "Could not read the Rust toolchain channel from '$manifest'."
    }
    return $match.Groups[1].Value
}

# Runs Cargo with stdout and stderr captured separately for JSON parsing and diagnostics.
function Invoke-CargoLintCommand {
    [CmdletBinding()]
    param(
        [Parameter(Mandatory)][string] $Toolchain,
        [Parameter(Mandatory)][string] $WorkingDirectory,
        [Parameter(Mandatory)][string[]] $ArgumentList
    )

    $capture = Join-Path ([IO.Path]::GetTempPath()) (
        'cargo-manifest-lints-' + [Guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Path $capture -Force | Out-Null
    try {
        $stdoutPath = Join-Path $capture 'stdout.txt'
        $stderrPath = Join-Path $capture 'stderr.txt'
        $cargo = Get-Command cargo -CommandType Application -ErrorAction Stop
        $cargoArguments = @("+$Toolchain", '--color', 'never') + $ArgumentList
        $exitCode = Invoke-CapturedProcess `
            -FilePath $cargo.Source `
            -ArgumentList $cargoArguments `
            -WorkingDirectory $WorkingDirectory `
            -StandardOutputPath $stdoutPath `
            -StandardErrorPath $stderrPath
        $stdout = [IO.File]::ReadAllText($stdoutPath)
        $stderr = [IO.File]::ReadAllText($stderrPath)
        if ($exitCode -ne 0) {
            throw "Cargo $($ArgumentList[0]) failed with exit code $exitCode.`n$stderr"
        }
        return [pscustomobject]@{ StandardOutput = $stdout; StandardError = $stderr }
    } finally {
        Remove-Item -LiteralPath $capture -Recurse -Force -ErrorAction Stop
    }
}

# Encodes a PowerShell string as the TOML basic-string form Cargo accepts.
function ConvertTo-TomlString {
    [CmdletBinding()]
    [OutputType([string])]
    param([Parameter(Mandatory)][string] $Value)

    return ConvertTo-Json -InputObject $Value -Compress
}

# Determines whether a package explicitly supplied `package.readme`.
function Test-ExplicitReadme {
    [CmdletBinding()]
    [OutputType([bool])]
    param([Parameter(Mandatory)][string] $ManifestPath)

    $contents = [IO.File]::ReadAllText($ManifestPath)
    $package = [regex]::Match(
        $contents,
        '(?ms)^\s*\[package\]\s*$(.*?)(?=^\s*\[|\z)')
    if (-not $package.Success) {
        throw "Could not find the package table in '$ManifestPath'."
    }
    return [regex]::IsMatch(
        $package.Groups[1].Value,
        '(?m)^\s*(?:readme|"readme"|''readme'')(?:\.workspace)?\s*='
    )
}

# Identifies the conventional README filenames that Cargo's `manual_readme` rule inspects.
function Test-ConventionalReadmeName {
    [CmdletBinding()]
    [OutputType([bool])]
    param([Parameter(Mandatory)][string] $ReadmePath)

    $normalized = $ReadmePath.Replace('\', '/')
    if ($normalized -cne [IO.Path]::GetFileName($normalized)) {
        return $false
    }
    return @('README', 'README.md', 'README.txt') -ccontains $normalized
}

# Builds an isolated workspace containing the target names, feature names and explicit README
# declarations from the real workspace, then enables the selected stable Cargo lints there.
function New-CargoManifestOverlay {
    [CmdletBinding(SupportsShouldProcess)]
    [OutputType([string])]
    param(
        [Parameter(Mandatory)][string] $RepositoryRoot,
        [Parameter(Mandatory)][string] $Toolchain
    )

    $metadataArguments = @(
        'metadata',
        '--manifest-path', (Join-Path $RepositoryRoot 'Cargo.toml'),
        '--no-deps',
        '--format-version', '1'
    )
    if (Test-Path -LiteralPath (Join-Path $RepositoryRoot 'Cargo.lock')) {
        $metadataArguments += '--locked'
    }
    $metadataResult = Invoke-CargoLintCommand `
        -Toolchain $Toolchain `
        -WorkingDirectory $RepositoryRoot `
        -ArgumentList $metadataArguments
    $metadata = $metadataResult.StandardOutput | ConvertFrom-Json -Depth 100 -AsHashTable
    $root = Join-Path ([IO.Path]::GetTempPath()) (
        'cargo-manifest-overlay-' + [Guid]::NewGuid().ToString('N'))
    if (-not $PSCmdlet.ShouldProcess($root, 'Create isolated Cargo manifest overlay')) {
        throw 'Cargo manifest overlay creation was cancelled.'
    }
    New-Item -ItemType Directory -Path $root -Force | Out-Null

    try {
        $packagesDirectory = Join-Path $root 'packages'
        New-Item -ItemType Directory -Path $packagesDirectory -Force | Out-Null
        @'
[workspace]
members = ["packages/*"]
resolver = "3"

[workspace.lints.cargo]
manual_readme = "warn"
non_kebab_case_bins = "warn"
non_kebab_case_features = "warn"
'@ | Set-Content -LiteralPath (Join-Path $root 'Cargo.toml')

        foreach ($package in $metadata.packages) {
            $packageDirectory = Join-Path $packagesDirectory $package.name
            $sourceDirectory = Join-Path $packageDirectory 'src'
            New-Item -ItemType Directory -Path $sourceDirectory -Force | Out-Null
            Set-Content -LiteralPath (Join-Path $sourceDirectory 'lib.rs') -Value ''

            $lines = [Collections.Generic.List[string]]::new()
            $lines.Add('[package]')
            $lines.Add("name = $(ConvertTo-TomlString $package.name)")
            $lines.Add("version = $(ConvertTo-TomlString $package.version)")
            $lines.Add("edition = $(ConvertTo-TomlString $package.edition)")
            $lines.Add('publish = false')

            if (
                $null -ne $package.readme -and
                (Test-ExplicitReadme -ManifestPath $package.manifest_path) -and
                (Test-ConventionalReadmeName -ReadmePath $package.readme)
            ) {
                $lines.Add("readme = $(ConvertTo-TomlString $package.readme)")
                $readmePath = Join-Path $packageDirectory $package.readme
                $readmeDirectory = Split-Path $readmePath -Parent
                New-Item -ItemType Directory -Path $readmeDirectory -Force | Out-Null
                Set-Content -LiteralPath $readmePath -Value '# Overlay'
            }

            $bins = @(
                $package.targets |
                    Where-Object { $_.kind -contains 'bin' } |
                    Sort-Object -Property name
            )
            for ($binIndex = 0; $binIndex -lt $bins.Count; $binIndex++) {
                $bin = $bins[$binIndex]
                $binRelativePath = "src/bin-{0:D3}.rs" -f $binIndex
                Set-Content -LiteralPath (Join-Path $packageDirectory $binRelativePath) -Value 'fn main() {}'
                $lines.Add('')
                $lines.Add('[[bin]]')
                $lines.Add("name = $(ConvertTo-TomlString $bin.name)")
                $lines.Add("path = $(ConvertTo-TomlString $binRelativePath)")
            }

            $features = @($package.features.Keys | Sort-Object)
            if ($features.Count -gt 0) {
                $lines.Add('')
                $lines.Add('[features]')
                foreach ($feature in $features) {
                    $lines.Add("$(ConvertTo-TomlString $feature) = []")
                }
            }

            $lines.Add('')
            $lines.Add('[lints]')
            $lines.Add('workspace = true')
            $lines | Set-Content -LiteralPath (Join-Path $packageDirectory 'Cargo.toml')
        }

        return $root
    } catch {
        Remove-Item -LiteralPath $root -Recurse -Force -ErrorAction Stop
        throw
    }
}

# Returns the selected Cargo lint IDs emitted by a pinned stable check of a workspace.
function Get-CargoManifestLintWarning {
    [CmdletBinding()]
    [OutputType([string[]])]
    param(
        [Parameter(Mandatory)][string] $RepositoryRoot,
        [Parameter(Mandatory)][string] $Toolchain
    )

    $overlay = New-CargoManifestOverlay -RepositoryRoot $RepositoryRoot -Toolchain $Toolchain
    try {
        $result = Invoke-CargoLintCommand `
            -Toolchain $Toolchain `
            -WorkingDirectory $overlay `
            -ArgumentList @('check', '--workspace', '--quiet')
        # These published features predate the naming policy. Renaming them would break consumers,
        # so only the existing package/feature pairs are exempt; new violations still fail.
        $publicFeatureNames = [Collections.Generic.Dictionary[string, string[]]]::new(
            [StringComparer]::Ordinal
        )
        $publicFeatureNames.Add('alloc_tracker', @('panic_on_next_alloc'))
        $publicFeatureNames.Add('par_bench', @('all_the_time', 'alloc_tracker'))
        $warnings = foreach (
            $block in [regex]::Split($result.StandardError, '(?m)(?=^warning:)')
        ) {
            # Cargo can group several lint notices under one rendered warning. Keep each selected
            # identity; retaining only the first would let one violation hide another.
            $lints = @(
                [regex]::Matches(
                    $block,
                    'cargo::(?:manual_readme|non_kebab_case_bins|non_kebab_case_features)'
                ) |
                    ForEach-Object { $_.Value } |
                    Sort-Object -Unique
            )
            if ($lints.Count -eq 0) {
                continue
            }

            $packageMatches = [regex]::Matches(
                $block,
                'packages[\\/]([^\\/]+)[\\/]Cargo\.toml')
            foreach ($lint in $lints) {
                if ($lint -ne 'cargo::non_kebab_case_features') {
                    $lint
                    continue
                }

                $feature = [regex]::Match($block, '(?m)^warning: feature `([^`]+)`')
                if (
                    $feature.Success -and
                    $packageMatches.Count -gt 0
                ) {
                    $packageName = $packageMatches[$packageMatches.Count - 1].Groups[1].Value
                    $featureName = $feature.Groups[1].Value
                    if (
                        $publicFeatureNames.ContainsKey($packageName) -and
                        $publicFeatureNames[$packageName] -ccontains $featureName
                    ) {
                        continue
                    }
                }
                $lint
            }
        }
        $warnings = @($warnings | Sort-Object -Unique)
        return $warnings
    } finally {
        Remove-Item -LiteralPath $overlay -Recurse -Force -ErrorAction Stop
    }
}

# Fails local and CI validation when the pinned Cargo reports any selected manifest warning.
function Invoke-CargoManifestLintCheck {
    [CmdletBinding()]
    param([Parameter(Mandatory)][string] $RepositoryRoot)

    $toolchain = Get-CargoPinnedToolchain -RepositoryRoot $RepositoryRoot
    $warnings = @(Get-CargoManifestLintWarning `
        -RepositoryRoot $RepositoryRoot `
        -Toolchain $toolchain)
    if ($warnings.Count -gt 0) {
        throw "Cargo manifest lint check reported: $($warnings -join ', ')."
    }
    Write-Host "Cargo manifest lint check passed with $toolchain."
}

Export-ModuleMember -Function @(
    'Get-CargoManifestLintWarning',
    'Get-CargoPinnedToolchain',
    'Invoke-CargoManifestLintCheck'
)
