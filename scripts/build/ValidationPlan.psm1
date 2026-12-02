#requires -Version 7.6

# Plans non-Cargo Standard validation in the prepare job before toolchain setup, using only
# Git and the runner's PowerShell. The same job adds Cargo dependency impact after setup.
# Ref: .github/workflows/implementation.md#non-cargo-change-planning.
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true

# Directories are test domains, not independent dependency islands. Shared consumers below
# supplement the owning directory; unknown script/recipe locations select the full suite.
$script:ScriptDomains = @('analyzer', 'bench-history', 'book', 'build', 'release', 'scheduled', 'setup', 'utility')
$script:RecipeDomains = @{
    'just_action_releases.just' = @('release')
    'just_basics.just' = @('build', 'scheduled')
    'just_bench_history.just' = @('bench-history')
    'just_book.just' = @('book')
    'just_delta.just' = @('build')
    'just_quality.just' = @('build', 'scheduled')
    'just_quality_mutants.just' = @('build', 'scheduled')
    'just_release.just' = @('release')
}

function Get-ValidationPlan {
    [CmdletBinding()]
    [OutputType([hashtable])]
    param(
        [Parameter(Mandatory)][AllowEmptyCollection()][string[]] $ChangedPath,
        [switch] $Full,
        [bool] $CanaryTrusted = $false
    )

    $domains = [System.Collections.Generic.HashSet[string]]::new([StringComparer]::Ordinal)
    $workflows = $Full.IsPresent
    $analysis = $Full.IsPresent
    $bicep = $Full.IsPresent
    $releaseBinarySmoke = $Full.IsPresent
    $canary = $Full.IsPresent
    $fixture = $Full.IsPresent
    $windowsImports = $Full.IsPresent
    if ($Full) { $domains.UnionWith([string[]] $script:ScriptDomains) }

    foreach ($path in $ChangedPath) {
        # Reserve hosted collection for inputs to the actual caller, fixture or verification jobs.
        # Shared CI machinery still exercises the credential-free preflight below.
        # Ref: .github/workflows/implementation.md#reusable-workflow-canary.
        if (($path -cmatch '^\.github/fixtures/bench-history-caller/' -and $path -cnotmatch '\.md$') -or
            $path -cmatch '^\.github/actions/(artifact-download|bench-history-setup|setup-environment)/' -or
            $path -cin @('.github/workflows/benchmark-action-canary.yml', '.github/workflows/standard-validation.yml',
                'scripts/bench-history/Assert-BackfillCanary.ps1', 'scripts/bench-history/Assert-BackfillNoWorkCanary.ps1',
                'scripts/bench-history/HistoryCanary.psm1', 'scripts/workflow/ArtifactVisibility.psm1',
                'scripts/utility/Constants.psm1', 'scripts/utility/Retry.psm1', 'scripts/build/RequiredChecks.psm1',
                'justfile', 'justfiles/just_setup.just', 'scripts/setup/install-just.ps1',
                'scripts/setup/CargoTools.psm1', 'scripts/setup/RustToolchain.psm1',
                'constants.env', 'rust-toolchain.toml', '.cargo/config', '.cargo/config.toml')) {
            $canary = $true
            $null = $domains.Add('bench-history')
            Write-Verbose "'$path' affects hosted benchmark collection or verification."
        }

        # These inputs define selection or the shared invocation environment. Changes to the
        # planner and fan-in exercise the local checks, including their own tests.
        $shared = $path -cin @('justfile', 'constants.env', 'rust-toolchain.toml', '.gitattributes', '.gitconfig', '.gitignore') -or
            $path -cmatch '^scripts/(build/(ValidationPlan|RequiredChecks|Delta)(\.Tests\.ps1|\.psm1)|setup/.+|utility/.+)$' -or
            $path -cmatch '^justfiles/just_(setup|testing)\.just$' -or
            $path -cmatch '^\.github/actions/setup-environment/'
        if ($shared) {
            $workflows = $true
            $analysis = $true
            $bicep = $true
            $releaseBinarySmoke = $true
            $fixture = $true
            $windowsImports = $true
            $domains.UnionWith([string[]] $script:ScriptDomains)
            Write-Verbose "'$path' changes shared validation machinery; selecting all local tooling checks."
            continue
        }

        if ($path -cmatch '^\.github/fixtures/bench-history-caller/' -or
            $path -cmatch '^scripts/bench-history/' -or
            $path -cin @('.github/workflows/deep-validation.yml', 'justfiles/just_quality.just', 'delta.toml')) {
            $fixture = $true
            $null = $domains.Add('bench-history')
            Write-Verbose "'$path' affects fixture or validation tooling; selecting the local preflight."
        }

        if ($path -cmatch '^\.github/workflows/[^/]+\.ya?ml$' -or
            $path -cmatch '^\.github/actions/.+\.ya?ml$' -or
            $path -cin @('.github/actionlint.yaml', '.github/actionlint.yml')) {
            $workflows = $true
            Write-Verbose "'$path' is workflow/lint configuration; selecting workflow lint."
        }
        if ($path -ceq '.github/workflows/standard-validation.yml' -or
            $path -ceq 'justfiles/just_quality.just' -or
            $path -cin @(
                'scripts/build/Assert-ManyCpusWindowsImports.ps1',
                'scripts/build/WindowsImports.psm1',
                'scripts/build/WindowsImports.Tests.ps1',
                'scripts/build/CargoExecutable.psm1',
                'scripts/build/CargoExecutable.Tests.ps1'
            )) {
            $windowsImports = $true
            Write-Verbose "'$path' owns the Windows many_cpus import guard; selecting that check."
        }
        if ($path -cin @('.github/workflows/public-api-diff.yml', '.github/workflows/public-api-diff-publish.yml')) {
            $null = $domains.Add('build')
            Write-Verbose "'$path' is part of public API comment publication; selecting producer/publisher contract tests."
        }
        if ($path -cmatch '^infra/azure-bench-history-(prod|test)/' -or
            $path -cmatch '^packages/cargo-bench-history/src/azure_bundle/' -or
            $path -cmatch '^packages/cargo-bench-history/tests/fixtures/.+\.ps(m1|d1|1)$' -or
            $path -cmatch '^\.github/actions/bench-history-setup/' -or
            $path -cin @('.github/workflows/bench-history.yml', '.github/workflows/pr-bench-history.yml', '.github/workflows/bench-history-backfill.yml')) {
            $null = $domains.Add('bench-history')
            if ($path -cmatch '\.ps(m1|d1|1)$') { $analysis = $true }
            Write-Verbose "'$path' owns benchmark deployment or invocation wiring; selecting benchmark helper tests."
        }
        if ($path -ceq 'bicepconfig.json' -or
            $path -cmatch '^(infra/|packages/cargo-bench-history/src/azure_bundle/).+\.bicep(param)?$' -or
            $path -cmatch '^scripts/build/Bicep(\.[^.]+)*\.(psm1|ps1)$') {
            $bicep = $true
            $domains.UnionWith([string[]] @('build', 'scheduled'))
            Write-Verbose "'$path' affects Bicep inputs or their compiler invocation; selecting offline Bicep validation."
        }

        if ($path -ceq 'PSScriptAnalyzerSettings.psd1') {
            $analysis = $true
            $null = $domains.Add('analyzer')
            Write-Verbose "'$path' configures script analysis; selecting analysis and its rule tests."
        }
        if ($path -cmatch '^scripts/') {
            if ($path -cmatch '\.ps(m1|d1|1)$') { $analysis = $true }
            if ($path -ceq 'scripts/workflow/ArtifactVisibility.psm1') {
                $null = $domains.Add('bench-history')
                Write-Verbose "'$path' owns benchmark artifact handoff behavior; selecting that domain's tests."
            } elseif ($path -cin @(
                    'scripts/workflow/PublicApiComment.psm1'
                    'scripts/workflow/PublishPublicApiComment.ps1'
                )) {
                $domains.Add('build') | Out-Null
                Write-Verbose "'$path' owns workflow publication behavior; selecting build helper tests."
            } elseif ($path -ceq 'scripts/workflow/GetPublicApiArtifact.ps1') {
                $domains.Add('build') | Out-Null
                Write-Verbose "'$path' owns public API artifact acquisition; selecting build helper tests."
            } elseif ($path -cmatch '^scripts/([^/]+)/' -and $Matches[1] -cin $script:ScriptDomains) {
                $null = $domains.Add($Matches[1])
                Write-Verbose "'$path' belongs to script domain '$($Matches[1])'; selecting that domain's tests."
            } else {
                $domains.UnionWith([string[]] $script:ScriptDomains)
                Write-Verbose "'$path' has no registered script domain; conservatively selecting every script suite."
            }
        }
        if ($path -cmatch '^justfiles/(.+)$') {
            $recipe = $Matches[1]
            if ($script:RecipeDomains.ContainsKey($recipe)) {
                $domains.UnionWith([string[]] $script:RecipeDomains[$recipe])
                Write-Verbose "'$path' owns recipes for $($script:RecipeDomains[$recipe] -join ', '); selecting those suites."
            } else {
                $domains.UnionWith([string[]] $script:ScriptDomains)
                Write-Verbose "'$path' has no registered recipe owner; conservatively selecting every script suite."
            }
            # The quality recipe owns both lint commands, including their arguments/settings.
            if ($recipe -ceq 'just_quality.just') { $workflows = $true; $analysis = $true; $bicep = $true }
        }
        if ($path -cin @('delta.toml', '.cargo/mutants.toml', '.config/nextest.toml')) {
            $null = $domains.Add('build')
            Write-Verbose "'$path' configures build/check execution; selecting build-helper tests."
        }
        if ($path -ceq '.cargo/release_plan.toml') {
            $null = $domains.Add('release')
            Write-Verbose "'$path' configures release automation; selecting release tests."
        }
        if ($path -ceq '.github/workflows/release.yml' -or
            $path -cmatch '^scripts/build/CargoExecutable\.(psm1|Tests\.ps1)$') {
            $null = $domains.Add('release')
            Write-Verbose "'$path' supplies the release workflow or its native executable boundary; selecting release tests."
        }
        if ($path -cin @('.github/workflows/release.yml', '.github/workflows/standard-validation.yml', 'justfiles/just_release.just', '.cargo/release_plan.toml') -or
            $path -cmatch '^scripts/build/CargoExecutable\.(psm1|Tests\.ps1)$' -or
            $path -cmatch '^\.cargo/config(\.toml)?$') {
            $releaseBinarySmoke = $true
            Write-Verbose "'$path' affects native binary staging; selecting the release binary smoke."
        }
        if ($path -cmatch '^\.cargo/config(\.toml)?$') {
            # Cargo fixture tests and real helper builds consume workspace Cargo configuration.
            $domains.UnionWith([string[]] @('release', 'scheduled'))
            Write-Verbose "'$path' affects Cargo fixture and native-helper execution; selecting release and scheduled tests."
        }
        if ($path -ceq 'Cargo.toml' -or $path -cmatch '^packages/[^/]+/Cargo\.toml$') {
            # Scheduled check planning reads live workspace metadata.
            $null = $domains.Add('scheduled')
            Write-Verbose "'$path' is a live metadata input to scheduled integration tests."
        }
    }

    # Scheduled execution tests import build helpers. Other cross-domain sharing goes through
    # setup/utility and selects all above.
    if ($domains.Contains('build')) {
        $null = $domains.Add('scheduled')
        Write-Verbose 'Scheduled tests consume build helpers; including that dependent domain.'
    }
    Write-Verbose "Tooling selection: workflows=$workflows, script analysis=$analysis, Bicep=$bicep, release binary smoke=$releaseBinarySmoke, script domains=$(@($domains | Sort-Object) -join ', '). Inputs outside declared tooling domains are left to Cargo/package checks."
    return @{
        workflows = $workflows
        script_analysis = $analysis
        bicep = $bicep
        release_binary_smoke = $releaseBinarySmoke
        windows_imports = $windowsImports
        benchmark_canary = $canary
        benchmark_fixture = $fixture
        benchmark_canary_trusted = $CanaryTrusted
        script_domains = @($domains | Sort-Object)
    }
}

function Read-ValidationPlan {
    [CmdletBinding()]
    [OutputType([hashtable])]
    param([Parameter(Mandatory)][AllowEmptyString()][string] $Json)

    $plan = ConvertFrom-Json -InputObject $Json -AsHashtable
    if ($plan -isnot [hashtable] -or $plan.workflows -isnot [bool] -or
        $plan.script_analysis -isnot [bool] -or $plan.bicep -isnot [bool] -or
        $plan.release_binary_smoke -isnot [bool] -or
        $plan.windows_imports -isnot [bool] -or
        $plan.benchmark_fixture -isnot [bool] -or $plan.benchmark_canary -isnot [bool] -or
        $plan.benchmark_canary_trusted -isnot [bool]) {
        throw 'Validation plan must contain explicit tooling and canary scope/trust decisions.'
    }
    $null = Read-ScriptDomain -Value $plan.script_domains
    return $plan
}

function Read-ScriptDomain {
    [CmdletBinding()]
    [OutputType([string])]
    param([Parameter(Mandatory)][AllowNull()][AllowEmptyCollection()][object] $Value)

    if ($Value -isnot [array]) { throw 'Script domains must be an explicit array.' }
    foreach ($domain in $Value) {
        if ($domain -isnot [string] -or $domain -cnotin $script:ScriptDomains) {
            throw "Unknown script test domain '$domain'."
        }
    }
    return @($Value | Sort-Object -Unique)
}

function Get-ValidationScriptDomain {
    # Preparation adds dependency-aware selection for native helpers exercised by Pester.
    # In particular, an unrelated Cargo.lock edit is not a reason to run every script suite.
    [CmdletBinding()]
    [OutputType([string])]
    param(
        [Parameter(Mandatory)][AllowEmptyString()][string] $PlanJson,
        [Parameter(Mandatory)][AllowEmptyString()][string] $AffectedPackageJson
    )

    $plan = Read-ValidationPlan -Json $PlanJson
    $packages = @(Read-ValidationAffectedPackage -Json $AffectedPackageJson)
    $domains = @($plan.script_domains)
    foreach ($package in $packages) {
        if ($package -ceq 'cargo-release-plan') {
            $domains += 'release'
            Write-Verbose "Cargo delta selected '$package'; selecting its release verification tests."
        }
    }
    if ((Get-ValidationCanarySelection -PlanJson $PlanJson -AffectedPackageJson $AffectedPackageJson).check_fixture) {
        $domains += 'bench-history'
    }
    return @($domains | Sort-Object -Unique)
}

function Test-ReleaseBinarySmokeSelected {
    # Path selection covers the native adapters; Cargo delta covers helper dependency changes.
    # Both prepare and the required-checks fan-in use this same union.
    # Cargo delta already supplies transitive affected consumers, so private partitions need
    # no separate inventory.
    # Ref: .github/workflows/implementation.md#release-binary-batches.
    [CmdletBinding()]
    [OutputType([bool])]
    param(
        [Parameter(Mandatory)][AllowEmptyString()][string] $PlanJson,
        [Parameter(Mandatory)][AllowEmptyString()][string] $AffectedPackageJson
    )

    $plan = Read-ValidationPlan -Json $PlanJson
    $packages = @(Read-ValidationAffectedPackage -Json $AffectedPackageJson)
    return $plan.release_binary_smoke -or @($packages | Where-Object {
        $_ -ceq 'cargo-release-plan'
    }).Count -gt 0
}

function Test-WindowsImportCheckSelected {
    # The check selects from its tooling inputs and from the affected public/private Windows
    # package pair. Other Cargo scopes do not need a many_cpus release artifact inspection.
    [CmdletBinding()]
    [OutputType([bool])]
    param(
        [Parameter(Mandatory)][AllowEmptyString()][string] $PlanJson,
        [Parameter(Mandatory)][AllowEmptyString()][string] $AffectedPackageJson
    )

    $plan = Read-ValidationPlan -Json $PlanJson
    $packages = @(Read-ValidationAffectedPackage -Json $AffectedPackageJson)
    return $plan.windows_imports -or @($packages | Where-Object {
        $_ -cin @('many_cpus', 'many_cpus_impl')
    }).Count -gt 0
}

function Read-ValidationAffectedPackage {
    [CmdletBinding()]
    [OutputType([string])]
    param([Parameter(Mandatory)][AllowEmptyString()][string] $Json)

    $packages = ConvertFrom-Json -InputObject $Json -NoEnumerate
    if ($packages -isnot [array]) { throw 'Affected packages must be an explicit array.' }
    foreach ($package in $packages) {
        if ($package -isnot [string] -or [string]::IsNullOrWhiteSpace($package)) {
            throw 'Affected package names must be nonempty strings.'
        }
    }
    return $packages
}

function Get-ValidationCanarySelection {
    # These are the executable consumers the canary exercises. Cargo delta supplies their
    # transitive dependency impact, including private CBH partitions; do not list those again.
    # Ref: .github/workflows/implementation.md#reusable-workflow-canary.
    [CmdletBinding()]
    [OutputType([hashtable])]
    param(
        [Parameter(Mandatory)][AllowEmptyString()][string] $PlanJson,
        [Parameter(Mandatory)][AllowEmptyString()][string] $AffectedPackageJson
    )

    $plan = Read-ValidationPlan -Json $PlanJson
    $packages = @(Read-ValidationAffectedPackage -Json $AffectedPackageJson)
    $affected = @($packages | Where-Object {
            $_ -cin @('cargo-bench-history', 'cargo-bench-history-github', 'cargo-bench-history-faker')
        })
    $scope = $plan.benchmark_canary -or $affected.Count -gt 0
    Write-Verbose "Caller integration: fixture inputs=$($plan.benchmark_fixture), hosted inputs=$($plan.benchmark_canary), affected consumers=$($affected -join ', '), trusted event=$($plan.benchmark_canary_trusted). Fixture checks need no credentials; hosted collection requires both scope and trust."
    return @{
        check_fixture = $scope -or $plan.benchmark_fixture
        run_hosted = $scope -and $plan.benchmark_canary_trusted
    }
}

function Get-ScriptTestPath {
    # Local `just test-scripts` defaults to the full tree. Explicit domains must exist and contain
    # tests: a misspelled or obsolete selection must not become a successful empty Pester run.
    [CmdletBinding()]
    [OutputType([string])]
    param(
        [string] $Domains = '',
        [string] $Root = (Join-Path $PSScriptRoot '..')
    )

    if ([string]::IsNullOrWhiteSpace($Domains)) { return $Root }
    $selected = @(Read-ScriptDomain -Value @($Domains -split '\s+' | Where-Object { $_ }))
    foreach ($domain in $selected) {
        $path = Join-Path $Root $domain
        if (-not (Test-Path -LiteralPath $path -PathType Container) -or
            @(Get-ChildItem -LiteralPath $path -Filter '*.Tests.ps1' -Recurse -File).Count -eq 0) {
            throw "Selected script domain '$domain' contains no test suite."
        }
        $path
    }
}

function Invoke-ValidationGit {
    # Keep NUL-delimited Git output intact, including filenames with whitespace/newlines, and
    # propagate native failures. PowerShell's line-oriented native pipeline cannot do that.
    [CmdletBinding()]
    [OutputType([string])]
    param([Parameter(Mandatory)][string[]] $Argument)

    $start = [Diagnostics.ProcessStartInfo]::new('git')
    $start.WorkingDirectory = (Get-Location).ProviderPath
    $start.UseShellExecute = $false
    $start.RedirectStandardOutput = $true
    $start.RedirectStandardError = $true
    $start.StandardOutputEncoding = [Text.Encoding]::UTF8
    foreach ($item in $Argument) { $start.ArgumentList.Add($item) }
    $process = [Diagnostics.Process]::new()
    $process.StartInfo = $start
    try {
        $null = $process.Start()
        $stdout = $process.StandardOutput.ReadToEndAsync()
        $stderr = $process.StandardError.ReadToEndAsync()
        $process.WaitForExit()
        $output = $stdout.GetAwaiter().GetResult()
        $errorText = $stderr.GetAwaiter().GetResult()
        if ($process.ExitCode -ne 0) { throw "Git validation-scope lookup failed: $errorText" }
        return $output
    } finally {
        $process.Dispose()
    }
}

function Get-ValidationChangedPath {
    [CmdletBinding()]
    [OutputType([string])]
    param(
        [Parameter(Mandatory)][hashtable] $EventData
    )

    $base = $EventData.pull_request.base.sha
    $head = $EventData.pull_request.head.sha
    foreach ($revision in @($base, $head)) {
        if ($revision -isnot [string] -or $revision -cnotmatch '^[0-9a-f]{40}$') {
            throw 'Change planning requires the event base and head commit SHAs.'
        }
    }
    $base = (Invoke-ValidationGit -Argument @('merge-base', $base, $head)).Trim()
    Write-Verbose "Comparing pull-request commits $base..$head; renames contribute both removed and added paths."
    $output = Invoke-ValidationGit -Argument @('diff', '--no-ext-diff', '--no-renames', '--name-only', '-z', $base, $head, '--')
    return $output.Split([char] 0, [StringSplitOptions]::RemoveEmptyEntries)
}

function Get-ValidationWorkflowPlan {
    [CmdletBinding()]
    [OutputType([hashtable])]
    param(
        [Parameter(Mandatory)][ValidateSet('push', 'pull_request', 'schedule', 'workflow_dispatch')][string] $EventName,
        [Parameter(Mandatory)][hashtable] $EventData,
        [Parameter(Mandatory)][string] $Ref,
        [Parameter(Mandatory)][ValidateNotNullOrEmpty()][string] $Repository
    )

    if ($EventName -cne 'pull_request') {
        if ($Ref -cne 'refs/heads/main') { throw 'Full validation is reserved for main.' }
        Write-Verbose "$EventName on main selects every tooling check without a changed-path comparison."
        return Get-ValidationPlan -ChangedPath @() -Full -CanaryTrusted ($Repository -ceq 'folo-rs/folo')
    }
    $headRepository = $EventData.pull_request.head.repo.full_name
    if ($headRepository -isnot [string] -or [string]::IsNullOrWhiteSpace($headRepository)) {
        throw 'Canary credential selection requires the pull-request head repository.'
    }
    $trusted = $Repository -ceq 'folo-rs/folo' -and $headRepository -ceq $Repository
    $paths = @(Get-ValidationChangedPath -EventData $EventData)
    return Get-ValidationPlan -ChangedPath $paths -CanaryTrusted $trusted
}

Export-ModuleMember -Function Get-ValidationPlan, Read-ValidationPlan, Read-ScriptDomain,
    Get-ValidationScriptDomain, Get-ScriptTestPath, Get-ValidationWorkflowPlan,
    Test-ReleaseBinarySmokeSelected, Test-WindowsImportCheckSelected, Get-ValidationCanarySelection
