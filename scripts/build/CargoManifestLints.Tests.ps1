#Requires -Version 7.6
#Requires -Modules @{ ModuleName = 'Pester'; ModuleVersion = '5.0' }

# Exercises the isolated overlay against real Cargo diagnostics, so a spelling change or a
# disabled Cargo rule cannot make the manifest policy a no-op.
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true

BeforeAll {
    Import-Module (Join-Path $PSScriptRoot 'CargoManifestLints.psm1') -Force
    $script:RepositoryRoot = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..' '..'))
    $script:Toolchain = Get-CargoPinnedToolchain -RepositoryRoot $script:RepositoryRoot
}

Describe 'Cargo manifest lint overlay' {
    It 'reports each selected warning from a representative violation' {
        $workspace = Join-Path $TestDrive 'violations'
        $package = Join-Path $workspace 'packages' 'probe'
        New-Item -ItemType Directory -Path $package -Force | Out-Null
        @'
[workspace]
members = ["packages/*"]
resolver = "3"
'@ | Set-Content -LiteralPath (Join-Path $workspace 'Cargo.toml')
        @'
[package]
name = "cargo-lint-probe"
version = "0.1.0"
edition = "2024"
"readme" = "README.md"

[[bin]]
name = "bad_bin"
path = "src/main.rs"

[features]
bad_feature = []
'@ | Set-Content -LiteralPath (Join-Path $package 'Cargo.toml')
        New-Item -ItemType Directory -Path (Join-Path $package 'src') -Force | Out-Null
        Set-Content -LiteralPath (Join-Path $package 'src' 'main.rs') -Value 'fn main() {}'
        Set-Content -LiteralPath (Join-Path $package 'README.md') -Value '# Probe'

        $warnings = @(Get-CargoManifestLintWarning `
            -RepositoryRoot $workspace `
            -Toolchain $script:Toolchain)

        $warnings | Should -Contain 'cargo::manual_readme'
        $warnings | Should -Contain 'cargo::non_kebab_case_bins'
        $warnings | Should -Contain 'cargo::non_kebab_case_features'
    }

    It 'compares exempt feature names case-sensitively' {
        $workspace = Join-Path $TestDrive 'feature-case'
        $package = Join-Path $workspace 'packages' 'alloc_tracker'
        New-Item -ItemType Directory -Path $package -Force | Out-Null
        @'
[workspace]
members = ["packages/*"]
resolver = "3"
'@ | Set-Content -LiteralPath (Join-Path $workspace 'Cargo.toml')
        @'
[package]
name = "alloc_tracker"
version = "0.1.0"
edition = "2024"

[features]
panic_on_next_alloc = []
'@ | Set-Content -LiteralPath (Join-Path $package 'Cargo.toml')
        New-Item -ItemType Directory -Path (Join-Path $package 'src') -Force | Out-Null
        Set-Content -LiteralPath (Join-Path $package 'src' 'lib.rs') -Value ''
        Set-Content -LiteralPath (Join-Path $package 'README.md') -Value '# Probe'

        @(Get-CargoManifestLintWarning `
            -RepositoryRoot $workspace `
            -Toolchain $script:Toolchain) | Should -BeNullOrEmpty

        Add-Content -LiteralPath (Join-Path $package 'Cargo.toml') `
            -Value 'PANIC_ON_NEXT_ALLOC = []'
        @(Get-CargoManifestLintWarning `
            -RepositoryRoot $workspace `
            -Toolchain $script:Toolchain) | Should -Contain 'cargo::non_kebab_case_features'
    }

    It 'reports no selected warnings for conforming names and inferred README' {
        $workspace = Join-Path $TestDrive 'clean'
        $package = Join-Path $workspace 'packages' 'probe'
        New-Item -ItemType Directory -Path $package -Force | Out-Null
        @'
[workspace]
members = ["packages/*"]
resolver = "3"
'@ | Set-Content -LiteralPath (Join-Path $workspace 'Cargo.toml')
        @'
[package]
name = "cargo-lint-probe"
version = "0.1.0"
edition = "2024"

[[bin]]
name = "good-bin"
path = "src/main.rs"

[features]
good-feature = []
'@ | Set-Content -LiteralPath (Join-Path $package 'Cargo.toml')
        New-Item -ItemType Directory -Path (Join-Path $package 'src') -Force | Out-Null
        Set-Content -LiteralPath (Join-Path $package 'src' 'main.rs') -Value 'fn main() {}'
        Set-Content -LiteralPath (Join-Path $package 'README.md') -Value '# Probe'

        @(Get-CargoManifestLintWarning `
            -RepositoryRoot $workspace `
            -Toolchain $script:Toolchain) | Should -BeNullOrEmpty
    }
}
