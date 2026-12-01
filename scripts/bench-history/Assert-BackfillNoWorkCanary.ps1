#Requires -Version 7.6

# The hosted caller canary uses current-attempt job evidence to prove that a successful
# no-eligible preparation did not start benchmark work. This is test orchestration, not
# an output or credential requirement of the public backfill workflow.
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

$endpoint = "repos/$Repository/actions/runs/$RunId/attempts/$RunAttempt/jobs?per_page=100"
$json = Invoke-WithRetry -Attempt 4 -DelaySeconds 3 -BackoffMultiplier 2 -MaxDelaySeconds 30 `
    -RetryOn { param($failure) Test-TransientFailure $failure.Exception.Message } -Action {
        $previousNativeErrorPreference = $PSNativeCommandUseErrorActionPreference
        try {
            $PSNativeCommandUseErrorActionPreference = $false
            $output = @(gh api --paginate --slurp --include `
                    $endpoint 2>&1)
            $exitCode = $LASTEXITCODE
        } finally {
            $PSNativeCommandUseErrorActionPreference = $previousNativeErrorPreference
        }
        if ($exitCode -ne 0) {
            $text = $output -join "`n"
            $failure = [InvalidOperationException]::new(
                "GitHub job read failed (exit $exitCode): $text")
            $retryAfter = Get-RetryAfterDelay -Text $text
            if ($null -ne $retryAfter) {
                $failure.Data['RetryAfterSeconds'] = $retryAfter
            }
            throw $failure
        }
        return ($output | Where-Object { $_ -isnot [Management.Automation.ErrorRecord] }) -join "`n"
    }
$parts = ([string]$json) -split '\r?\n\r?\n', 2
if ($parts.Count -eq 2) { $json = $parts[1] }
$json | Set-Content -LiteralPath $OutputPath -Encoding utf8
$pages = $json | ConvertFrom-Json
# Reusable callers prepend their job names, including Standard nested under Deep validation.
# Only the required caller runs this case. Ignore any skipped descendants of the advisory call.
$jobs = @($pages.jobs | Where-Object { $_.name -cmatch '(^| / )benchmark-canary / no-eligible-backfill / ' })
$preparation = @($jobs | Where-Object { $_.name -cmatch '(^| / )no-eligible-backfill / prepare$' })
if ($preparation.Count -ne 1 -or $preparation[0].conclusion -cne 'success') {
    throw 'The no-eligible canary must have successful preparation in this run attempt.'
}
foreach ($job in $jobs) {
    if ($job.name -cmatch '(^| / )no-eligible-backfill / prepare$') { continue }
    if ($job.conclusion -cne 'skipped') {
        throw "The no-eligible canary executed unexpected work: $($job.name)."
    }
}
