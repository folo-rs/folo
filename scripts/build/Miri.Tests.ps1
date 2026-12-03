#Requires -Version 7.6
#Requires -Modules @{ ModuleName = 'Pester'; ModuleVersion = '5.0' }
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true

# Pester suite for Miri.psm1. Cargo selection tests mock rustup to verify the recipe's
# environment preparation and failure propagation without starting external processes.
# Get-MiriSeedRange is pure, so the seed arithmetic is checked
# directly: the unsharded full range, an even split, the remainder-absorbing final shard, and the
# "more shards than seeds" guard. Malformed specs are covered by Sharding.Tests.ps1; here we only
# confirm they still propagate as failures.

BeforeAll {
    Import-Module (Join-Path $PSScriptRoot 'Miri.psm1') -Force
}

Describe 'Get-MiriCargo' {
    BeforeEach {
        InModuleScope Miri {
            $script:originalEnvironment = @{}
            foreach ($name in @('CARGO', 'RUST_MSRV', 'RUST_NIGHTLY')) {
                $script:originalEnvironment[$name] = [Environment]::GetEnvironmentVariable($name)
            }
            $env:CARGO = 'caller-cargo'
            $env:RUST_MSRV = 'test-msrv'
            $env:RUST_NIGHTLY = 'test-nightly'
            $script:calls = [System.Collections.Generic.List[object]]::new()
            Mock rustup {
                $script:calls.Add(@($args))
                return 'selected-cargo'
            }
        }

    }

    AfterEach {
        InModuleScope Miri {
            foreach ($name in $script:originalEnvironment.Keys) {
                [Environment]::SetEnvironmentVariable($name, $script:originalEnvironment[$name])
            }
        }

    }

    It 'selects <ExpectedToolchain> for Windows=<WindowsPlatform>' -ForEach @(
        @{ WindowsPlatform = $true; ExpectedToolchain = 'test-msrv' }
        @{ WindowsPlatform = $false; ExpectedToolchain = 'test-nightly' }
    ) {
        InModuleScope Miri -Parameters @{
            WindowsPlatform = $WindowsPlatform
            ExpectedToolchain = $ExpectedToolchain
        } {
            param($WindowsPlatform, $ExpectedToolchain)

            $cargo = Get-MiriCargo -IsWindowsPlatform $WindowsPlatform

            $script:calls.Count | Should -Be 1
            $script:calls[0] | Should -Be @('which', '--toolchain', $ExpectedToolchain, 'cargo')
            $cargo | Should -Be 'selected-cargo'
        }
    }

    It 'defaults to the current platform' {
        InModuleScope Miri {
            $cargo = Get-MiriCargo

            $expectedCargo = if ($IsWindows) { 'test-msrv' } else { 'test-nightly' }
            $script:calls.Count | Should -Be 1
            $script:calls[0] | Should -Be @('which', '--toolchain', $expectedCargo, 'cargo')
            $cargo | Should -Be 'selected-cargo'
        }
    }

    It 'propagates a missing toolchain' {
        InModuleScope Miri {
            Mock rustup { throw 'Cargo toolchain unavailable' }

            { Get-MiriCargo } | Should -Throw '*Cargo toolchain unavailable*'
            $script:calls.Count | Should -Be 0
        }
    }
}

Describe 'Get-MiriSeedRange' {
    It 'returns the full range when no shard is given' {
        Get-MiriSeedRange -Spec '' | Should -Be '..64'
    }

    It 'honours a custom total seed budget for the full range' {
        Get-MiriSeedRange -Spec '' -TotalSeeds 32 | Should -Be '..32'
    }

    It 'keeps the full seed budget in a single explicit shard' {
        Get-MiriSeedRange -Spec '1/1' | Should -Be '0..64'
    }

    It 'splits evenly when the count divides the total' {
        Get-MiriSeedRange -Spec '1/8' | Should -Be '0..8'
        Get-MiriSeedRange -Spec '2/8' | Should -Be '8..16'
        Get-MiriSeedRange -Spec '8/8' | Should -Be '56..64'
    }

    It 'gives the final shard the remainder of an uneven split' {
        # 64 / 6 = 10 per shard; shards 1..5 cover 0..50, and shard 6 absorbs 50..64.
        Get-MiriSeedRange -Spec '5/6' | Should -Be '40..50'
        Get-MiriSeedRange -Spec '6/6' | Should -Be '50..64'
    }

    It 'covers the whole budget with no gaps or overlaps across all shards' {
        $count = 7
        $ranges = 1..$count | ForEach-Object { Get-MiriSeedRange -Spec "$_/$count" }
        # First shard starts at 0, last ends at the total, and each shard resumes where the prior ended.
        ($ranges[0] -split '\.\.')[0] | Should -Be '0'
        ($ranges[-1] -split '\.\.')[1] | Should -Be '64'
        for ($i = 1; $i -lt $count; $i++) {
            $prevEnd = ($ranges[$i - 1] -split '\.\.')[1]
            $thisStart = ($ranges[$i] -split '\.\.')[0]
            $thisStart | Should -Be $prevEnd
        }
    }

    It 'rejects a spec with more shards than seeds' {
        { Get-MiriSeedRange -Spec '1/65' } | Should -Throw '*Too many shards*'
    }

    It 'propagates a malformed spec as a failure' {
        { Get-MiriSeedRange -Spec 'x/8' } | Should -Throw '*must be integers*'
    }
}
