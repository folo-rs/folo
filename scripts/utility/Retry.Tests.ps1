#Requires -Modules @{ ModuleName = 'Pester'; ModuleVersion = '5.0' }

# Pester suite for Retry.psm1. Start-Sleep is mocked in the module's scope so the retry timing is
# asserted (attempt counts and the backoff schedule) without the tests actually waiting.

BeforeAll {
    Import-Module (Join-Path $PSScriptRoot 'Retry.psm1') -Force
}

Describe 'Invoke-WithRetry' {
    BeforeEach {
        Mock Start-Sleep -ModuleName Retry { }
    }

    It 'runs the action once when it succeeds immediately' {
        $script:calls = 0
        Invoke-WithRetry -Attempt 3 -DelaySeconds 1 -Action { $script:calls++ }
        $script:calls | Should -Be 1
        Should -Invoke Start-Sleep -ModuleName Retry -Times 0 -Exactly
    }

    It 'retries until the action succeeds' {
        $script:calls = 0
        Invoke-WithRetry -Attempt 5 -DelaySeconds 1 -Action {
            $script:calls++
            if ($script:calls -lt 3) { throw 'transient' }
        }
        $script:calls | Should -Be 3
        Should -Invoke Start-Sleep -ModuleName Retry -Times 2 -Exactly
    }

    It 'rethrows after exhausting all attempts' {
        $script:calls = 0
        { Invoke-WithRetry -Attempt 3 -DelaySeconds 1 -Action { $script:calls++; throw 'always' } } |
            Should -Throw
        $script:calls | Should -Be 3
    }

    It 'does not sleep after the final failed attempt' {
        { Invoke-WithRetry -Attempt 2 -DelaySeconds 1 -Action { throw 'always' } } | Should -Throw
        Should -Invoke Start-Sleep -ModuleName Retry -Times 1 -Exactly
    }

    It 'returns the output of the action' {
        $result = Invoke-WithRetry -Attempt 2 -DelaySeconds 1 -Action { 'value' }
        $result | Should -Be 'value'
    }

    It 'does not sleep when the delay is zero' {
        { Invoke-WithRetry -Attempt 2 -DelaySeconds 0 -Action { throw 'always' } } | Should -Throw
        Should -Invoke Start-Sleep -ModuleName Retry -Times 0 -Exactly
    }

    It 'uses a constant delay by default' {
        { Invoke-WithRetry -Attempt 3 -DelaySeconds 7 -Action { throw 'always' } } | Should -Throw
        Should -Invoke Start-Sleep -ModuleName Retry -ParameterFilter { $Seconds -eq 7 } -Times 2 -Exactly
    }

    It 'applies exponential backoff capped at the maximum' {
        { Invoke-WithRetry -Attempt 5 -DelaySeconds 2 -BackoffMultiplier 2 -MaxDelaySeconds 10 -Action { throw 'always' } } |
            Should -Throw
        Should -Invoke Start-Sleep -ModuleName Retry -Times 4 -Exactly
        Should -Invoke Start-Sleep -ModuleName Retry -ParameterFilter { $Seconds -eq 2 } -Times 1 -Exactly
        Should -Invoke Start-Sleep -ModuleName Retry -ParameterFilter { $Seconds -eq 4 } -Times 1 -Exactly
        Should -Invoke Start-Sleep -ModuleName Retry -ParameterFilter { $Seconds -eq 8 } -Times 1 -Exactly
        Should -Invoke Start-Sleep -ModuleName Retry -ParameterFilter { $Seconds -eq 10 } -Times 1 -Exactly
    }

    It 'rethrows immediately without retrying when the RetryOn predicate returns false' {
        $script:calls = 0
        { Invoke-WithRetry -Attempt 4 -DelaySeconds 1 -RetryOn { $false } -Action { $script:calls++; throw 'fatal' } } |
            Should -Throw
        $script:calls | Should -Be 1
        Should -Invoke Start-Sleep -ModuleName Retry -Times 0 -Exactly
    }

    It 'retries while the RetryOn predicate returns true' {
        $script:calls = 0
        { Invoke-WithRetry -Attempt 3 -DelaySeconds 1 -RetryOn { $true } -Action { $script:calls++; throw 'transient' } } |
            Should -Throw
        $script:calls | Should -Be 3
    }

    It 'passes the caught error record to the RetryOn predicate' {
        { Invoke-WithRetry -Attempt 2 -DelaySeconds 1 -RetryOn { param($e) $e.Exception.Message -match 'retry-me' } -Action { throw 'do not retry-me' } } |
            Should -Throw
        Should -Invoke Start-Sleep -ModuleName Retry -Times 1 -Exactly
    }

    It 'honors a bounded retry-after minimum carried by the failure' {
        $script:calls = 0
        {
            Invoke-WithRetry -Attempt 2 -DelaySeconds 3 -MaxDelaySeconds 30 -Action {
                $script:calls++
                $failure = [InvalidOperationException]::new('HTTP 429')
                $failure.Data['RetryAfterSeconds'] = 17
                throw $failure
            }
        } | Should -Throw
        $script:calls | Should -Be 2
        Should -Invoke Start-Sleep -ModuleName Retry -Times 1 -Exactly `
            -ParameterFilter { $Seconds -eq 17 }
    }

    It 'does not replay when retry-after exceeds the retry budget' {
        $script:calls = 0
        {
            Invoke-WithRetry -Attempt 3 -DelaySeconds 3 -MaxDelaySeconds 30 -Action {
                $script:calls++
                $failure = [InvalidOperationException]::new('HTTP 429')
                $failure.Data['RetryAfterSeconds'] = 60
                throw $failure
            }
        } | Should -Throw
        $script:calls | Should -Be 1
        Should -Invoke Start-Sleep -ModuleName Retry -Times 0 -Exactly
    }

    It 'does not replay an unavailable retry minimum' {
        $script:calls = 0
        {
            Invoke-WithRetry -Attempt 3 -DelaySeconds 3 -MaxDelaySeconds 30 -Action {
                $script:calls++
                $failure = [InvalidOperationException]::new('HTTP 429')
                $failure.Data['RetryAfterRequired'] = $true
                throw $failure
            }
        } | Should -Throw
        $script:calls | Should -Be 1
        Should -Invoke Start-Sleep -ModuleName Retry -Times 0 -Exactly
    }
}

Describe 'Test-TransientFailure' {
    It 'treats a 5xx HTTP status as transient' {
        Test-TransientFailure -Message 'HTTP 503: Service Unavailable' | Should -BeTrue
    }

    It 'treats rate limiting as transient' {
        Test-TransientFailure -Message 'GraphQL: rate limit exceeded' | Should -BeTrue
    }

    It 'treats an explicit HTTP 429 as transient' {
        Test-TransientFailure -Message 'gh: Too Many Requests (HTTP 429)' | Should -BeTrue
        Test-TransientFailure -Message 'HTTP/2.0 429 Too Many Requests' | Should -BeTrue
        Test-TransientFailure -Message 'HTTP/1.1 503 Service Unavailable' | Should -BeTrue
    }

    It 'treats a dropped connection as transient' {
        Test-TransientFailure -Message 'error: connection reset by peer' | Should -BeTrue
        Test-TransientFailure -Message 'The response ended prematurely.' | Should -BeTrue
    }

    It 'treats a runner disk I/O error as transient' {
        Test-TransientFailure -Message 'unable to sync download to disk: Input/output error (os error 5)' | Should -BeTrue
    }

    It 'treats a 404 as non-transient' {
        Test-TransientFailure -Message 'gh: Not Found (HTTP 404)' | Should -BeFalse
    }

    It 'treats an auth failure as non-transient' {
        Test-TransientFailure -Message 'gh: authentication required' | Should -BeFalse
    }

    It 'treats an empty message as non-transient' {
        Test-TransientFailure -Message '' | Should -BeFalse
    }
}

Describe 'Test-TransientException' {
    It 'recognizes a transient nested exception under a generic outer request error' {
        $inner = [IO.IOException]::new('The operation was reset')
        $inner = [InvalidOperationException]::new('connection reset by peer', $inner)
        $outer = [InvalidOperationException]::new(
            'An error occurred while sending the request',
            $inner)
        Test-TransientException -Exception $outer | Should -BeTrue
    }

    It 'recognizes a typed truncated HTTP body' {
        $inner = [Net.Http.HttpIOException]::new(
            [Net.Http.HttpRequestError]::ResponseEnded, 'body ended early')
        $outer = [InvalidOperationException]::new('request failed', $inner)
        Test-TransientException -Exception $outer | Should -BeTrue
    }

    Describe 'GitHub Retry-After metadata' {
        It 'separates one response body from its headers' {
            $response = Split-GitHubHttpText -Text "HTTP/2.0 200 OK`r`nContent-Type: application/json`r`n`r`n{`"ok`":true}"
            $response.Headers | Should -Match 'HTTP/2.0 200 OK'
            $response.Body | Should -BeExactly '{"ok":true}'
        }

        It 'marks HTTP dates and unknown secondary limits as unreplayable' {
            $failure = [InvalidOperationException]::new('HTTP 429')
            Add-RetryAfterRequirement -Exception $failure `
                -Text "HTTP/2.0 429 Too Many Requests`nRetry-After: Wed, 21 Oct 2015 07:28:00 GMT"
            $failure.Data['RetryAfterRequired'] | Should -BeTrue
            $failure.Data['RetryAfterSeconds'] | Should -BeNullOrEmpty
            $failure = [InvalidOperationException]::new('HTTP 429')
            Add-RetryAfterRequirement -Exception $failure `
                -Text "HTTP/2.0 429 Too Many Requests`nRetry-After: 999999999999999999999999"
            $failure.Data['RetryAfterRequired'] | Should -BeTrue
            $failure.Data['RetryAfterSeconds'] | Should -BeNullOrEmpty
            $failure = [InvalidOperationException]::new('HTTP 403')
            Add-RetryAfterRequirement -Exception $failure `
                -Text "HTTP/2.0 403 Forbidden`n`nsecondary rate limit"
            $failure.Data['RetryAfterSeconds'] | Should -Be 60
        }

        It 'blocks exhausted primary quotas without a retry minimum' {
            $failure = [InvalidOperationException]::new('HTTP 403')
            Add-RetryAfterRequirement -Exception $failure `
                -Text "HTTP/2.0 403 Forbidden`nRetry-After: 10`nX-RateLimit-Remaining: 0"
            $failure.Data['RetryAfterRequired'] | Should -BeTrue
            $failure.Data['RetryAfterSeconds'] | Should -BeNullOrEmpty
        }

        It 'requires the bounded fallback for a versionless HTTP 429' {
            $failure = [InvalidOperationException]::new('HTTP 429')
            Add-RetryAfterRequirement -Exception $failure -Text 'HTTP 429 Too Many Requests'
            $failure.Data['HttpStatusCode'] | Should -Be 429
            $failure.Data['RetryAfterRequired'] | Should -BeTrue
            $failure.Data['RetryAfterSeconds'] | Should -Be 60
        }
    }

    It 'does not classify a permanent nested exception as transient' {
        $inner = [InvalidOperationException]::new('HTTP 404 Not Found')
        $outer = [InvalidOperationException]::new('Request failed', $inner)
        Test-TransientException -Exception $outer | Should -BeFalse
    }
}

Describe 'Invoke-GitHubApiRead' {
    BeforeEach {
        Mock Start-Sleep -ModuleName Retry { }
    }

    It 'does not feed successful stderr diagnostics into the response parser' {
        $global:LASTEXITCODE = 0
        Mock gh -ModuleName Retry {
            $global:LASTEXITCODE = 0
            $diagnostic = [Management.Automation.ErrorRecord]::new(
                [InvalidOperationException]::new('diagnostic canary'),
                'DiagnosticCanary',
                [Management.Automation.ErrorCategory]::NotSpecified,
                $null)
            @(
                $diagnostic
                "HTTP/2.0 200 OK`r`nContent-Type: application/json`r`n`r`n[`"value`"]"
            )
        }

        $response = Invoke-GitHubApiRead 'repos/example/repository'
        $response.Headers | Should -Match 'HTTP/2.0 200 OK'
        $response.Body | Should -Be '["value"]'
    }

    It 'retries a bounded secondary-limit response without relying on its message text' {
        $script:calls = 0
        Mock gh -ModuleName Retry {
            $script:calls++
            $global:LASTEXITCODE = if ($script:calls -eq 1) { 1 } else { 0 }
            if ($script:calls -eq 1) {
                return "HTTP/2.0 403 Forbidden`r`nRetry-After: 10`r`n`r`n{}"
            }
            "HTTP/2.0 200 OK`r`nContent-Type: application/json`r`n`r`n{}"
        }

        Invoke-GitHubApiRead 'repos/example/repository'
        $script:calls | Should -Be 2
        Should -Invoke Start-Sleep -ModuleName Retry -Times 1 -Exactly `
            -ParameterFilter { $Seconds -eq 10 }
    }
}
