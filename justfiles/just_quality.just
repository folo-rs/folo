[group('quality')]
clippy PROFILE='dev':
    cargo clippy {{ target_package }} --profile {{ PROFILE }} --all-targets --all-features --locked -- \
        -D warnings

[group('quality')]
[script]
coverage-measure:
    Set-StrictMode -Version Latest
    $ErrorActionPreference = "Stop"
    $PSNativeCommandUseErrorActionPreference = $true

    # Before running the tests, we need to clear old test coverage data because the coverage report
    # simply sums up all the data in the target folder, even if it is from old builds.
    cargo +{{ env_var('RUST_NIGHTLY') }} llvm-cov clean --workspace

    # Pre-build the benchmark faker once and hand each per-test process its path via
    # CBH_FAKER. nextest runs every test in its own process, so this spares each
    # cargo-bench-history integration test a redundant on-demand Cargo freshness check. The
    # faker keeps each preparation's executable separate from its shared build cache, so
    # later builds cannot unlink a path that a coverage test is about to spawn.
    # Ref: packages/cargo-bench-history-faker/docs/implementation.md#executable-ownership.
    $env:CBH_FAKER = just _faker-path | Select-Object -Last 1
    if ($IsWindows) {
        $env:DURE_TEST_HELPER = just _dure-test-helper-path | Select-Object -Last 1
    }

    # This will run tests and generate test coverage data files, to be analyzed separately.
    #
    # --tests selects library, binary and integration tests without requiring a library target;
    # --examples additionally tests the examples. Do not use --all-targets: benchmark targets
    # belong to the separate test-benches smoke pass, not coverage measurement.
    # Ref: docs/build-and-tooling.md#coverage-target-selection.
    cargo +{{ env_var('RUST_NIGHTLY') }} llvm-cov nextest {{ target_package }} --no-fail-fast --tests --examples --no-report --all-features --locked

# This tool needs a different way to specify the package.
coverage-package := if package == "" { "" } else { "-p " + replace(package, " ", " -p ") }

[group('quality')]
coverage-report:
    cargo +{{ env_var('RUST_NIGHTLY') }} llvm-cov report {{ coverage-package }} --open

# Writes the lcov report the CI coverage upload consumes. A measured scope that contains no
# instrumented code at all yields no report file instead of an error - see
# scripts/build/Coverage.psm1 (Pester-tested via `just test-scripts`), which owns that decision,
# leaving this recipe a thin import + call.
[group('quality')]
[script]
coverage-report-ci:
    Set-StrictMode -Version Latest
    $ErrorActionPreference = "Stop"
    $PSNativeCommandUseErrorActionPreference = $true

    Import-Module "{{ justfile_directory() }}/scripts/build/Coverage.psm1" -Force

    Export-CoverageReport -Toolchain "{{ env_var('RUST_NIGHTLY') }}" -OutputPath "lcov.info" | Out-Null

# Formatting is workspace-wide, but each rustfmt process receives only one package's targets
# to stay within Windows command-line limits. Run from the root to share the same configuration.
# Ref: docs/build-and-tooling.md#workspace-formatting.
[group('quality')]
format:
    cargo each --workspace --keep-going -- cargo +{{ env_var('RUST_NIGHTLY') }} fmt \
        --verbose -p "{name}" -- --config-path unstable-rustfmt.toml
    cargo sort --workspace
    cargo sort-derives

# Keep the same package batches and configuration as format; collect every formatter failure.
# Ref: docs/build-and-tooling.md#workspace-formatting.
[group('quality')]
format-check:
    cargo each --workspace --keep-going -- cargo +{{ env_var('RUST_NIGHTLY') }} fmt \
        --verbose -p "{name}" --check -- --config-path unstable-rustfmt.toml
    cargo sort --workspace --check
    cargo sort-derives --check

# Statically validates the GitHub Actions workflow files under .github/workflows with actionlint
# (installed by `just install-tools`), catching invalid `${{ }}` expressions, unknown `runs-on`
# labels, misuse of `needs`/`if`, deprecated action versions and similar mistakes before they
# reach CI. Run with no arguments, actionlint discovers the workflow files itself. Repo-wide, not
# package-scoped.
[group('quality')]
[script]
validate-workflows:
    Set-StrictMode -Version Latest
    $ErrorActionPreference = "Stop"
    $PSNativeCommandUseErrorActionPreference = $true

    actionlint -color

# The synthetic caller is a standalone Cargo workspace, so root-workspace checks do not
# validate its lockfile. Run from a clean checkout before collection, including on fork PRs.
# Ref: .github/workflows/implementation.md#reusable-workflow-canary.
[group('quality')]
[script]
verify-caller-fixture:
    Set-StrictMode -Version Latest
    $ErrorActionPreference = "Stop"
    $PSNativeCommandUseErrorActionPreference = $true

    Import-Module ./scripts/bench-history/CallerFixture.psm1 -Force
    Assert-CallerFixture -Workspace "{{justfile_directory()}}"

# Validates that many_cpus uses runtime resolution instead of statically importing CPU-set APIs
# that older Windows cannot load. Ref: .github/workflows/implementation.md#standard-validation-structure.
[group('quality')]
[script]
verify-windows-imports PACKAGES="{{ package }}":
    #Requires -Version 7.6

    Set-StrictMode -Version Latest
    $ErrorActionPreference = "Stop"
    $PSNativeCommandUseErrorActionPreference = $true

    if (-not $IsWindows) {
        return
    }

    $selectedPackages = @("{{ PACKAGES }}" -split '\s+' | Where-Object { $_ })
    $selectedManyCpusPackages = @(
        $selectedPackages | Where-Object { $_ -cin @('many_cpus', 'many_cpus_impl') }
    )
    if ($selectedPackages.Count -gt 0 -and $selectedManyCpusPackages.Count -eq 0) {
        return
    }

    & "{{justfile_directory()}}/scripts/build/Assert-ManyCpusWindowsImports.ps1"

# Statically analyzes repository scripts and the packaged Azure deployment bundle with PSScriptAnalyzer
# (installed and version-pinned by `just install-tools`). It runs the built-in rule set filtered by
# the curated PSScriptAnalyzerSettings.psd1 PLUS the repo-local custom rules in
# scripts/analyzer/FoloAnalyzerRules.psm1 - which catch classes the built-in rules miss, notably the
# case-insensitive foreach variable-shadowing bug that once shipped a broken release. Any Error/
# Warning finding fails the recipe; the ruleset is tuned so a clean tree has zero findings (a
# genuine false positive is silenced with a justified SuppressMessageAttribute, not by relaxing the
# gate). Repo-wide, not package-scoped.
[group('quality')]
[script]
validate-scripts:
    Set-StrictMode -Version Latest
    $ErrorActionPreference = "Stop"
    $PSNativeCommandUseErrorActionPreference = $true

    $root = "{{justfile_directory()}}"
    Import-Module (Join-Path $root 'scripts\build\ScriptAnalysis.psm1') -Force
    Invoke-WorkspaceScriptAnalysis -RepositoryRoot $root -AnalyzerVersion $env:PSSCRIPTANALYZER_VERSION `
        -DiagnosticsDirectory (Join-Path $root 'target\script-analysis')

[group('quality')]
hack:
    cargo hack check {{ target_package }} --feature-powerset --locked

# Offline compiler/type-catalog checks own Bicep semantics; no Azure authentication or deployment.
# Ref: docs/build-and-tooling.md#bicep-validation.
[group('quality')]
[script]
validate-bicep:
    Set-StrictMode -Version Latest
    $ErrorActionPreference = "Stop"
    $PSNativeCommandUseErrorActionPreference = $true

    Import-Module ./scripts/build/Bicep.psm1 -Force
    Invoke-BicepValidation -RepositoryRoot "{{justfile_directory()}}" -Version $env:BICEP_VERSION `
        -DiagnosticsDirectory (Join-Path "{{justfile_directory()}}" 'target/bicep-validation')

[group('quality')]
machete:
    cargo machete --skip-target-dir
    cargo +{{ env_var('RUST_NIGHTLY') }} udeps
    cargo +{{ env_var('RUST_NIGHTLY') }} udeps --all-targets

[group('quality')]
default-features-check:
    cargo ensure-no-default-features

# Fails when a library exposes an external type (one that is neither std nor defined by the crate
# itself - a type from another crate, first-party or not) in its public API that is not on that
# crate's allow-list, so accidental growth of the external surface is caught in review rather than
# shipped. Removing an exposure is not a failure, so this is an additive allow policy, not an exact
# two-way baseline. The allow-list lives in each crate's
# `[package.metadata.cargo_check_external_types]`; see docs/external-types.md for the principle and
# how to intentionally allow a type. A dedicated nightly toolchain (RUST_NIGHTLY_EXTERNAL_TYPES) is
# required because the tool consumes an exact, unstable rustdoc JSON schema. The check runs once per
# package so the delta-scoped CI job can check only the crates a branch changed; the tool skips
# crates it cannot document (proc-macro and binary-only) via `--skip-unsupported`. The public surface
# is platform-dependent (cfg-gated items), so this runs on every OS that `validate-local` targets.
[group('quality')]
[script]
check-external-types:
    Set-StrictMode -Version Latest
    $ErrorActionPreference = "Stop"
    $PSNativeCommandUseErrorActionPreference = $true

    Import-Module "{{ justfile_directory() }}/scripts/build/ExternalTypes.psm1" -Force

    $filter = "{{ package }}"
    $manifests = @(Get-ExternalTypesManifest -PackagesRoot "packages" -PackageFilter $filter)
    if ($manifests.Count -eq 0) {
        if ([string]::IsNullOrWhiteSpace($filter)) {
            # An empty filter means "all packages", so resolving nothing implies a broken workspace
            # rather than a legitimately empty selection.
            Write-Host "No packages found to check for external types." -ForegroundColor Red
            exit 1
        }
        # A non-empty filter that resolves to nothing is a typo or a stale name, not a clean pass:
        # cargo-delta only names extant, affected packages, so surface it loudly.
        Write-Host "No packages matched '$filter'; nothing to check for external types." -ForegroundColor Red
        exit 1
    }

    $packageWord = if ($manifests.Count -eq 1) { "package" } else { "packages" }
    Write-Host "Checking external types in $($manifests.Count) $packageWord (toolchain $env:RUST_NIGHTLY_EXTERNAL_TYPES)"
    Write-Host ""

    # This check only consumes rustdoc's JSON description of the public type surface; doc lints are
    # irrelevant to it and are validated separately by the docs job. Capping lints is not cosmetic:
    # the pinned nightly's rustdoc can ICE while rendering a doc-link warning (it panics inside the
    # annotate-snippet renderer), which would fail the check for a reason unrelated to external types.
    # Suppressing the warning avoids that. Deliberately no `--cfg docsrs`: it only toggles doc-cfg
    # badges, never the type surface, and the baselines were captured without it.
    $env:RUSTDOCFLAGS = "--cap-lints allow"

    # Inspect each manifest's exit code by hand so one failing crate does not abort the loop: this
    # aggregates every failure into one report instead of stopping at the first. A nonzero cargo exit
    # must therefore not throw, so native-command error promotion is disabled for the loop.
    $PSNativeCommandUseErrorActionPreference = $false

    $failures = @()
    foreach ($manifest in $manifests) {
        Write-Host "Checking $manifest..." -ForegroundColor Cyan
        cargo +$env:RUST_NIGHTLY_EXTERNAL_TYPES check-external-types --skip-unsupported --all-features --manifest-path $manifest
        if ($LASTEXITCODE -ne 0) {
            $failures += $manifest
        }
    }

    if ($failures.Count -gt 0) {
        Write-Host ""
        Write-Host "External-types check failed for:" -ForegroundColor Red
        foreach ($failure in $failures) {
            Write-Host "  - $failure" -ForegroundColor Red
        }
        Write-Host ""
        Write-Host ("A library exposes an external type that is not on its allow-list. If the exposure " +
            "is intentional, add the type to that crate's [package.metadata.cargo_check_external_types] " +
            "allowed_external_types in Cargo.toml. See docs/external-types.md.") -ForegroundColor Yellow
        exit 1
    }

    Write-Host ""
    Write-Host "External-types check passed." -ForegroundColor Green

[group('quality')]
[script]
careful FILTER="":
    Set-StrictMode -Version Latest
    $ErrorActionPreference = "Stop"
    $PSNativeCommandUseErrorActionPreference = $true

    # Pre-build the benchmark faker once and pass its path via CBH_FAKER, so the
    # cargo-bench-history integration tests skip the per-process on-demand faker build (the
    # same pattern the `test` and `coverage-measure` recipes use).
    $env:CBH_FAKER = just _faker-path | Select-Object -Last 1
    if ($IsWindows) {
        $env:DURE_TEST_HELPER = just _dure-test-helper-path | Select-Object -Last 1
    }

    # Compilation remains instrumented; only the executed test process restores caller flags.
    # Native fixture builds then use their own source toolchain. See docs/build-and-tooling.md,
    # "Careful test execution". The runner preserves native argv and the test exit status.
    $env:FOLO_CAREFUL_BUILD_FLAGS = @{
        RUSTFLAGS = [Environment]::GetEnvironmentVariable('RUSTFLAGS')
        CARGO_ENCODED_RUSTFLAGS = [Environment]::GetEnvironmentVariable('CARGO_ENCODED_RUSTFLAGS')
        RUSTDOCFLAGS = [Environment]::GetEnvironmentVariable('RUSTDOCFLAGS')
        CARGO_ENCODED_RUSTDOCFLAGS = [Environment]::GetEnvironmentVariable('CARGO_ENCODED_RUSTDOCFLAGS')
    } | ConvertTo-Json -Compress
    $runner = @('pwsh', '-NoLogo', '-NoProfile', '-NonInteractive', '-File',
        '{{ justfile_directory() }}/scripts/build/Invoke-CarefulTest.ps1') | ConvertTo-Json -Compress
    # A host-specific runner takes precedence over any ambient cfg-based runner.
    $hostLine = @(rustc +$env:RUST_NIGHTLY -vV) | Where-Object { $_.StartsWith('host: ') }
    if (-not $hostLine) { throw 'Could not identify the careful toolchain host.' }
    $hostTriple = $hostLine.Substring('host: '.Length)
    cargo +$env:RUST_NIGHTLY careful test {{ target_package }} --no-fail-fast --all-features {{ FILTER }} --locked --config "target.$hostTriple.runner=$runner"

# Separate file because it is a giant script.
import 'just_quality_mutants.just'

# Run shallow validation on Windows and Linux, plus release-version readiness.
# Explicit deep checks use validate-deep-local; optional checks use validate-extra.
# Ref: .github/workflows/design.md#shallow-and-deep-validation.
[group('quality')]
validate: validate-local validate-linux validate-versions

# Performs the part of the `validate` recipe that must run on Linux, when commanded from Windows.
[group('quality')]
validate-linux:
    wsl -e bash -l -c "just package='{{ package }}' validate-local"

# Run shallow validation on the current platform independently of scheduling authorization.
# Ref: .github/workflows/design.md#shallow-and-deep-validation.
[group('quality')]
validate-local:
    just package="{{ package }}" format-check
    just package="{{ package }}" validate-workflows
    just validate-versions
    just package="{{ package }}" validate-scripts
    just package="{{ package }}" validate-bicep
    just package="{{ package }}" check dev
    just package="{{ package }}" clippy dev
    just package="{{ package }}" test
    just package="{{ package }}" test-benches-criterion
    just package="{{ package }}" test-docs
    just package="{{ package }}" docs
    just package="{{ package }}" docs-default-features
    just package="{{ package }}" machete
    just package="{{ package }}" default-features-check
    just package="{{ package }}" check-external-types
    just package="{{ package }}" check release
    just package="{{ package }}" clippy release
    just package="{{ package }}" build release
    just package="{{ package }}" verify-windows-imports

# Run explicit deep checks without rerunning shallow checks.
# Ref: .github/workflows/design.md#shallow-and-deep-validation.
[group('quality')]
validate-deep-local:
    just package="{{ package }}" miri
    just package="{{ package }}" mutants
    just package="{{ package }}" miri-harder
    just package="{{ package }}" careful

# Run optional examples and feature combinations on Windows and Linux.
[group('quality')]
validate-extra: validate-extra-local validate-extra-linux

# Performs the part of the `validate-extra` recipe that must run on Linux, when commanded from Windows.
[group('quality')]
validate-extra-linux:
    wsl -e bash -l -c "just package='{{ package }}' validate-extra-local"

# Run optional examples and feature combinations on the current platform.
# Deep checks belong to validate-deep-local.
# Ref: .github/workflows/design.md#shallow-and-deep-validation.
[group('quality')]
validate-extra-local:
    just package="{{ package }}" run-examples
    just package="{{ package }}" hack
