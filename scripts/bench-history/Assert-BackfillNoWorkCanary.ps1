#Requires -Version 7.6

# The hosted caller canary reconciles job evidence across every attempt to prove that successful
# no-eligible preparation completed the v3 result job without starting benchmark work.
# This is test orchestration, not an output or credential requirement of the public backfill workflow.
# Ref: .github/workflows/implementation.md#reusable-workflow-canary.
[CmdletBinding()]
param(
    [Parameter(Mandatory)][ValidateNotNullOrEmpty()][string] $Repository,
    [Parameter(Mandatory)][ValidateRange(1, [long]::MaxValue)][long] $RunId,
    [Parameter(Mandatory)][ValidateRange(1, [int]::MaxValue)][int] $RunAttempt,
    [Parameter(Mandatory)][ValidateNotNullOrEmpty()][string] $OutputPath
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
$VerbosePreference = 'Continue'

Import-Module (Join-Path $PSScriptRoot '..\utility\Retry.psm1')

function Get-RunAttemptJobInventory {
    # One call collects a stable snapshot; the caller restarts from page one when totals move.
    [CmdletBinding()]
    param(
        [Parameter(Mandatory)][string] $Endpoint,
        [Parameter(Mandatory)][long] $RunId,
        [Parameter(Mandatory)][int] $RunAttempt
    )

    $jobs = [Collections.Generic.List[object]]::new()
    $expected = $null
    $page = 1
    while ($page -le 100) {
        $response = Invoke-GitHubApiRead -Endpoint $Endpoint -Field @{
            per_page = 100
            page = $page
        }
        $pageValue = $response.Body | ConvertFrom-Json -AsHashtable -NoEnumerate
        if ($null -eq $expected) {
            $expected = [int]$pageValue.total_count
        } elseif ($expected -ne [int]$pageValue.total_count) {
            $failure = [InvalidOperationException]::new(
                "GitHub job total changed during pagination for run $RunId attempt $RunAttempt.")
            $failure.Data['JobInventoryChanged'] = $true
            throw $failure
        }
        $batch = @($pageValue.jobs)
        foreach ($job in $batch) { $jobs.Add($job) }
        if ($jobs.Count -ge $expected) { break }
        if ($batch.Count -eq 0) {
            throw "GitHub job pagination did not advance for run $RunId attempt $RunAttempt."
        }
        $page++
    }
    if ($page -gt 100 -or $jobs.Count -ne $expected) {
        throw "GitHub job pagination for run $RunId attempt $RunAttempt did not complete."
    }
    return $jobs.ToArray()
}

$evidence = [Collections.Generic.List[object]]::new()
$latestJobs = [Collections.Generic.Dictionary[string, object]]::new(
    [StringComparer]::Ordinal)
$duplicateJobMessage = $null

# A retry of only failed jobs omits successful jobs from the later attempt. Reconcile in order so
# the latest execution of each exact job name wins while evidence from other attempts is retained.
for ($attempt = 1; $attempt -le $RunAttempt; $attempt++) {
    $endpoint = "repos/$Repository/actions/runs/$RunId/attempts/$attempt/jobs"
    $attemptJobs = @(
        Invoke-WithRetry -Attempt 3 -DelaySeconds 1 -BackoffMultiplier 2 -MaxDelaySeconds 4 `
            -RetryOn {
                param($failure)
                $failure.Exception.Data.Contains('JobInventoryChanged') -and
                    $failure.Exception.Data['JobInventoryChanged']
            } `
            -Action {
                Get-RunAttemptJobInventory `
                    -Endpoint $endpoint -RunId $RunId -RunAttempt $attempt
            }
    )

    $seenRequiredJobs = [Collections.Generic.HashSet[string]]::new(
        [StringComparer]::Ordinal)
    foreach ($job in $attemptJobs) {
        $evidence.Add($job)
        if ($job.name -cnotmatch '(^| / )benchmark-canary / no-eligible-backfill / ') {
            continue
        }

        if (($job.name -cmatch '(^| / )no-eligible-backfill / (prepare|result)$') -and
            -not $seenRequiredJobs.Add([string]$job.name) -and
            $null -eq $duplicateJobMessage) {
            $duplicateJobMessage =
                "The no-eligible canary has duplicate '$($job.name)' jobs in run attempt $attempt."
        }
        $latestJobs[[string]$job.name] = $job
    }
}

$evidence | ConvertTo-Json -Depth 10 | Set-Content -LiteralPath $OutputPath -Encoding utf8
if ($null -ne $duplicateJobMessage) {
    throw $duplicateJobMessage
}

# Reusable callers prepend their job names, including Standard nested under Deep validation.
# Only the required caller runs this case. Ignore any skipped descendants of the advisory call.
$jobs = @($latestJobs.Values)
$preparation = @($jobs | Where-Object { $_.name -cmatch '(^| / )no-eligible-backfill / prepare$' })
if ($preparation.Count -ne 1 -or $preparation[0].conclusion -cne 'success') {
    throw 'The no-eligible canary must have successful preparation across the run attempts.'
}
$result = @($jobs | Where-Object { $_.name -cmatch '(^| / )no-eligible-backfill / result$' })
if ($result.Count -ne 1 -or $result[0].conclusion -cne 'success') {
    throw 'The no-eligible canary must have one successful latest v3 result job.'
}
foreach ($job in $jobs) {
    if ($job.name -cmatch '(^| / )no-eligible-backfill / prepare$') { continue }
    # `result` is the exact v3 backfill.yml job name and always runs for no-work selections.
    if ($job.name -cmatch '(^| / )no-eligible-backfill / result$') { continue }
    if ($job.conclusion -cne 'skipped') {
        throw "The no-eligible canary executed unexpected work: $($job.name)."
    }
}
