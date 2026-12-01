#requires -Version 7

# Shared transient-fault retry helper for the CI tooling.
#
# Network and external-infrastructure operations (crates.io publishes, binary-tool downloads,
# `rustup toolchain install`, read-only `gh` queries) fail intermittently for reasons that have
# nothing to do with the operation itself - a runner disk hiccup, a rate-limit, a dropped TLS
# handshake. Retrying the single failing operation is almost always enough to get past it, so the
# retry lives here once, is exercised by Pester (Retry.Tests.ps1), and is imported by every module
# that drives such an operation rather than each hand-rolling its own loop.
#
# It is deliberately the LOWEST-level seam: callers wrap the smallest possible unit (one download,
# one `rustup` call) so a retry re-runs that unit alone, not the whole recipe. Only clearly
# transient, idempotent operations should be wrapped - see docs in the consuming modules.

Set-StrictMode -Version Latest

function Invoke-WithRetry {
    # Runs $Action, retrying up to $Attempt times when it throws, and rethrows the last failure if
    # every attempt fails. The wait before each retry starts at $DelaySeconds and is multiplied by
    # $BackoffMultiplier after each failure (so a multiplier > 1 gives exponential backoff), capped
    # at $MaxDelaySeconds when that is greater than zero. The defaults (multiplier 1.0, no cap) give
    # a constant delay, so a caller that passes only -Attempt/-DelaySeconds gets simple fixed-delay
    # retries. Returns whatever $Action returns on the first successful attempt.
    #
    # By default it retries on ANY terminating error, so the caller must scope $Action to a
    # genuinely transient, repeatable unit (a retried non-idempotent mutation can double its
    # effect). Pass $RetryOn - a predicate that receives the caught ErrorRecord and returns $true
    # only for retryable failures (e.g. Test-TransientFailure) - to retry selectively and rethrow a
    # deterministic error immediately rather than burning every attempt on it.
    [CmdletBinding()]
    param(
        [Parameter(Mandatory)][scriptblock] $Action,
        [ValidateRange(1, [int]::MaxValue)][int] $Attempt = 3,
        [ValidateRange(0, [int]::MaxValue)][int] $DelaySeconds = 5,
        [ValidateRange(1.0, [double]::MaxValue)][double] $BackoffMultiplier = 1.0,
        [ValidateRange(0, [int]::MaxValue)][int] $MaxDelaySeconds = 0,
        [scriptblock] $RetryOn
    )

    $delay = $DelaySeconds
    for ($n = 1; $n -le $Attempt; $n++) {
        try {
            return (& $Action)
        } catch {
            $retryable = if ($RetryOn) { [bool] (& $RetryOn $_) } else { $true }
            $attemptDelay = $delay
            $retryAfterRequired = $_.Exception.Data.Contains('RetryAfterRequired') -and
                $_.Exception.Data['RetryAfterRequired']
            $retryAfter = $_.Exception.Data['RetryAfterSeconds']
            if ($retryAfterRequired) {
                if ($null -eq $retryAfter) {
                    $retryable = $false
                }
                else {
                    $attemptDelay = [int] [Math]::Max($attemptDelay, [int]$retryAfter)
                    if ($MaxDelaySeconds -gt 0 -and $attemptDelay -gt $MaxDelaySeconds) {
                        $retryable = $false
                    }
                }
            }
            elseif ($null -ne $retryAfter) {
                $attemptDelay = [int] [Math]::Max($attemptDelay, [int]$retryAfter)
                if ($MaxDelaySeconds -gt 0 -and $attemptDelay -gt $MaxDelaySeconds) {
                    $retryable = $false
                }
            }
            if ($n -eq $Attempt -or -not $retryable) { throw }

            Write-Warning "Attempt $n of $Attempt failed: $($_.Exception.Message). Retrying in $attemptDelay seconds..."
            if ($attemptDelay -gt 0) { Start-Sleep -Seconds $attemptDelay }

            $delay = [int][math]::Ceiling($delay * $BackoffMultiplier)
            if ($MaxDelaySeconds -gt 0 -and $delay -gt $MaxDelaySeconds) { $delay = $MaxDelaySeconds }
        }
    }
}

function Test-TransientFailure {
    # Heuristic predicate for Invoke-WithRetry's -RetryOn: does $Message look like a transient
    # infrastructure fault worth retrying (server-side 5xx, rate-limiting, a network/TLS blip, or a
    # runner disk I/O error) rather than a deterministic failure (a 4xx, auth error, or bad request)
    # that will fail identically on every attempt? Deliberately conservative - an unrecognized
    # message is treated as NON-transient so a genuine error surfaces immediately instead of hiding
    # behind slow retries.
    [CmdletBinding()]
    [OutputType([bool])]
    param(
        [string] $Message
    )

    if ([string]::IsNullOrWhiteSpace($Message)) { return $false }

    $transient = @(
        'HTTP(?:/\S+)?\s+429',
        'HTTP(?:/\S+)?\s+5\d\d',
        'rate limit',
        'timed out',
        'timeout',
        'service unavailable',
        'bad gateway',
        'gateway time-?out',
        'temporarily unavailable',
        'connection reset',
        'connection refused',
        'could not resolve host',
        'temporary failure in name resolution',
        'network is unreachable',
        'TLS handshake',
        'unexpected eof',
        'response ended prematurely',
        # Runner disk I/O faults - the `os error 5` blip that motivated owning the toolchain step.
        # Match the descriptive EIO text (rustc renders io errors as "<description> (os error N)")
        # rather than the raw errno, which on Windows means access-denied and is often deterministic.
        'input/output error',
        'i/o error'
    ) -join '|'

    return [bool] ($Message -match "(?i)($transient)")
}

function Test-TransientException {
    # Checks every nested cause because PowerShell/.NET can replace a specific socket/TLS detail
    # with a generic outer request message.
    [CmdletBinding()]
    [OutputType([bool])]
    param(
        [Parameter(Mandatory)][Exception] $Exception
    )

    $current = $Exception
    while ($null -ne $current) {
        if ($current -is [Net.Http.HttpIOException] -and
            $current.HttpRequestError -eq [Net.Http.HttpRequestError]::ResponseEnded) {
            return $true
        }
        if (Test-TransientFailure -Message $current.Message) { return $true }
        $current = $current.InnerException
    }
    return $false
}

function Split-GitHubHttpText {
    # Separates one gh `--include` response into headers and body. Paginated callers read
    # pages individually, so delimiters from `gh --paginate --slurp` never enter this helper.
    [CmdletBinding()]
    [OutputType([pscustomobject])]
    param(
        [Parameter(Mandatory)][AllowEmptyString()][string] $Text
    )

    $parts = $Text -split '\r?\n\r?\n', 2
    if ($parts.Count -ne 2) {
        return [pscustomobject]@{
            Headers = ''
            Body = $Text
        }
    }
    return [pscustomobject]@{
        Headers = $parts[0]
        Body = $parts[1]
    }
}

function Add-RetryAfterRequirement {
    # Records either a concrete bounded wait or an unrepresentable required minimum.
    [CmdletBinding()]
    param(
        [Parameter(Mandatory)][Exception] $Exception,
        [Parameter(Mandatory)][AllowEmptyString()][string] $Text
    )

    $status = [regex]::Match($Text, '(?im)^HTTP(?:/\S+)?\s+(?<value>\d{3})\b')
    if ($status.Success) {
        $Exception.Data['HttpStatusCode'] = [int]$status.Groups['value'].Value
    }
    $remaining = [regex]::Match(
        $Text, '(?im)^x-ratelimit-remaining:\s*(?<value>[^\r\n]+)\s*$')
    if ($remaining.Success -and $remaining.Groups['value'].Value.Trim() -ceq '0') {
        # Primary quota exhaustion cannot be bypassed by an immediate replay. If no explicit
        # Retry-After value is available, the unknown reset distance blocks the retry.
        $Exception.Data['RetryAfterRequired'] = $true
        return
    }

    $header = [regex]::Match($Text, '(?im)^retry-after:\s*(?<value>[^\r\n]+)\s*$')
    if ($header.Success) {
        $Exception.Data['RetryAfterRequired'] = $true
        $seconds = 0
        $value = $header.Groups['value'].Value.Trim()
        if ([uint64]::TryParse($value, [ref]$seconds) -and $seconds -le [int]::MaxValue) {
            $Exception.Data['RetryAfterSeconds'] = [int]$seconds
        }
        return
    }

    if ($Text -match '(?im)^HTTP(?:/\S+)?\s+429\b' -or
        ($Text -match '(?im)^HTTP(?:/\S+)?\s+403\b' -and
            $Text -match '(?i)secondary rate limit|temporarily blocked from content creation')) {
        $Exception.Data['RetryAfterRequired'] = $true
        $Exception.Data['RetryAfterSeconds'] = 60
    }
}

function Invoke-GitHubApiRead {
    # Reads one GitHub API page with complete headers. Callers own semantic pagination and
    # JSON decoding, while this boundary owns one bounded read/retry and Retry-After metadata.
    [CmdletBinding()]
    [OutputType([pscustomobject])]
    param(
        [Parameter(Mandatory)][string] $Endpoint,
        [hashtable] $Field = @{},
        [ValidateRange(1, 20)][int] $Attempt = 4,
        [ValidateRange(0, 300)][int] $DelaySeconds = 3,
        [ValidateRange(1.0, [double]::MaxValue)][double] $BackoffMultiplier = 2,
        [ValidateRange(0, 300)][int] $MaxDelaySeconds = 30
    )

    $arguments = @('api', $Endpoint, '--method', 'GET', '--include')
    foreach ($name in @($Field.Keys | Sort-Object)) {
        $arguments += @('-f', "$name=$($Field[$name])")
    }
    return Invoke-WithRetry -Attempt $Attempt -DelaySeconds $DelaySeconds `
        -BackoffMultiplier $BackoffMultiplier -MaxDelaySeconds $MaxDelaySeconds `
        -RetryOn {
            param($failure)
            $status = $failure.Exception.Data['HttpStatusCode']
            return (Test-TransientFailure $failure.Exception.Message) -or
                ($status -eq 403 -and $failure.Exception.Data['RetryAfterRequired'])
        } `
        -Action {
            $previousNativeErrorPreference = $PSNativeCommandUseErrorActionPreference
            try {
                $PSNativeCommandUseErrorActionPreference = $false
                $output = @(& gh @arguments 2>&1)
                $exitCode = $LASTEXITCODE
            } finally {
                $PSNativeCommandUseErrorActionPreference = $previousNativeErrorPreference
            }
            if ($exitCode -ne 0) {
                $text = $output -join "`n"
                $failure = [InvalidOperationException]::new(
                    "GitHub API GET failed (exit $exitCode): $Endpoint`: $text")
                Add-RetryAfterRequirement -Exception $failure -Text $text
                throw $failure
            }
            $text = (
                $output | Where-Object { $_ -isnot [Management.Automation.ErrorRecord] }
            ) -join "`n"
            return Split-GitHubHttpText -Text $text
        }
}

Export-ModuleMember -Function `
    Add-RetryAfterRequirement, `
    Invoke-GitHubApiRead, `
    Invoke-WithRetry, `
    Split-GitHubHttpText, `
    Test-TransientFailure, `
    Test-TransientException
