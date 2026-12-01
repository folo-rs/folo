#Requires -Version 7.6
#Requires -Modules @{ ModuleName = 'Pester'; ModuleVersion = '5.0' }

# Exercises the hosted no-work verifier against synthetic GitHub job evidence,
# including failed preparation and accidentally executed benchmark jobs.
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true

BeforeAll {
    Import-Module (Join-Path $PSScriptRoot '..\utility\Retry.psm1') -Force
    $script:Verify = Join-Path $PSScriptRoot 'Assert-BackfillNoWorkCanary.ps1'
    function gh { throw 'The GitHub boundary must be mocked.' }
}

Describe 'No-work backfill caller verification' {
    BeforeEach {
        Mock Start-Sleep -ModuleName Retry { }
        $script:Invocation = @{
            Repository = 'fixture/repository'
            RunId = 123
            RunAttempt = 2
            OutputPath = Join-Path $TestDrive 'jobs.json'
        }
        $script:Evidence = @{
            pages = @(
                @{ jobs = @(@{ name = 'benchmark-canary / no-eligible-backfill / prepare'; conclusion = 'success' }) }
                @{ jobs = @(
                        @{ name = 'benchmark-canary / no-eligible-backfill / backfill'; conclusion = 'skipped' }
                        @{ name = 'backfill / backfill (ubuntu-latest)'; conclusion = 'success' }
                    ) }
            )
        }
        $evidence = $script:Evidence
        $state = @{ Calls = 0 }
        Mock gh -ModuleName Retry -MockWith ({
            $state.Calls++
            $page = [int](@($args | Where-Object { $_ -clike 'page=*' })[0] -replace '^page=')
            $current = $evidence.pages[$page - 1]
            $payload = @{
                total_count = @($evidence.pages | ForEach-Object { $_.jobs }).Count
                jobs = $current.jobs
            }
            $body = ConvertTo-Json -InputObject $payload -Depth 6 -Compress
            $link = if ($page -lt $evidence.pages.Count) {
                "Link: <https://api.github.test/next>; rel=`"next`"`r`n"
            } else { '' }
            "HTTP/2.0 200 OK`r`n$link" +
                "Content-Type: application/json`r`n`r`n$body"
            $global:LASTEXITCODE = 0
        }.GetNewClosure())
    }

    It 'queries the current attempt and accepts unrelated executed work' {
        & $script:Verify @script:Invocation
        $state.Calls | Should -Be 2
        Should -Invoke gh -ModuleName Retry -Times 2 -Exactly -ParameterFilter {
            ($args -notcontains '--paginate') -and ($args -notcontains '--slurp') -and
            ($args -contains 'repos/fixture/repository/actions/runs/123/attempts/2/jobs') -and
            ($args -contains 'per_page=100')
        }
        $written = @(Get-Content -LiteralPath $script:Invocation.OutputPath -Raw | ConvertFrom-Json)
        $written.Count | Should -Be 3
        $written[0].name | Should -Be 'benchmark-canary / no-eligible-backfill / prepare'
    }

    It 'accepts an unexpanded matrix without a skipped-job record' {
        $script:Evidence.pages = @($script:Evidence.pages[0])
        { & $script:Verify @script:Invocation } | Should -Not -Throw
    }

    It 'classifies no-work jobs under <Prefix> without accepting a similar job segment' -ForEach @(
        @{ Prefix = '' }
        @{ Prefix = 'standard / ' }
    ) {
        foreach ($page in $script:Evidence.pages) {
            foreach ($job in $page.jobs) { $job.name = "$Prefix$($job.name)" }
        }
        $script:Evidence.pages[1].jobs += @{
            name = "${Prefix}benchmark-canary-macos / no-eligible-backfill / prepare"; conclusion = 'skipped'
        }
        { & $script:Verify @script:Invocation } | Should -Not -Throw
        $script:Evidence.pages[1].jobs[0].conclusion = 'success'
        { & $script:Verify @script:Invocation } | Should -Throw
    }

    It 'rejects <Case> rather than claiming a successful no-work result' -ForEach @(
        @{ Case = 'missing preparation' }
        @{ Case = 'failed preparation' }
        @{ Case = 'duplicate preparation' }
        @{ Case = 'executed backfill' }
        @{ Case = 'pending backfill' }
    ) {
        switch ($Case) {
            'missing preparation' {
                $script:Evidence.pages = @($script:Evidence.pages[1])
            }
            'failed preparation' { $script:Evidence.pages[0].jobs[0].conclusion = 'failure' }
            'duplicate preparation' { $script:Evidence.pages[0].jobs += $script:Evidence.pages[0].jobs[0] }
            'executed backfill' { $script:Evidence.pages[1].jobs[0].conclusion = 'success' }
            'pending backfill' { $script:Evidence.pages[1].jobs[0].conclusion = $null }
        }
        { & $script:Verify @script:Invocation } | Should -Throw
        Test-Path -LiteralPath $script:Invocation.OutputPath | Should -BeTrue
    }

    It 'propagates unavailable GitHub evidence' {
        Mock gh -ModuleName Retry { throw 'Synthetic GitHub failure.' }
        { & $script:Verify @script:Invocation } | Should -Throw
    }

    It 'retries a transient GitHub read once' {
        $state = @{ Attempts = 0 }
        $evidence = $script:Evidence
        Mock gh -ModuleName Retry -MockWith ({
            $state.Attempts++
            if ($state.Attempts -eq 1) {
                $global:LASTEXITCODE = 1
                return 'HTTP 503 Service Unavailable'
            }
            $global:LASTEXITCODE = 0
            $page = [int](@($args | Where-Object { $_ -clike 'page=*' })[0] -replace '^page=')
            $current = $evidence.pages[$page - 1]
            $payload = @{
                total_count = @($evidence.pages | ForEach-Object { $_.jobs }).Count
                jobs = $current.jobs
            }
            $body = ConvertTo-Json -InputObject $payload -Depth 6 -Compress
            "HTTP/2.0 200 OK`r`nContent-Type: application/json`r`n`r`n$body"
        }.GetNewClosure())

        { & $script:Verify @script:Invocation } | Should -Not -Throw
        Should -Invoke gh -ModuleName Retry -Times 3 -Exactly
        Should -Invoke Start-Sleep -ModuleName Retry -Times 1 -Exactly
        $state.Attempts | Should -Be 3
    }

    It 'restarts a moving inventory from the first page' {
        $state = @{ Calls = 0 }
        $evidence = $script:Evidence
        Mock gh -ModuleName Retry -MockWith ({
            $state.Calls++
            $global:LASTEXITCODE = 0
            $page = [int](@($args | Where-Object { $_ -clike 'page=*' })[0] -replace '^page=')
            $current = $evidence.pages[$page - 1]
            $total = if ($state.Calls -eq 2) { 4 } else { 3 }
            $body = ConvertTo-Json -InputObject @{
                total_count = $total
                jobs = $current.jobs
            } -Depth 6 -Compress
            "HTTP/2.0 200 OK`r`nContent-Type: application/json`r`n`r`n$body"
        }.GetNewClosure())

        { & $script:Verify @script:Invocation } | Should -Not -Throw
        $state.Calls | Should -Be 4
        Should -Invoke Start-Sleep -ModuleName Retry -Times 1 -Exactly
        @(Get-Content -LiteralPath $script:Invocation.OutputPath -Raw | ConvertFrom-Json).
            Count | Should -Be 3
    }

    It 'does not replay a throttled read whose retry-after exceeds the budget' {
        $state = @{ Calls = 0 }
        Mock gh -ModuleName Retry {
            $state.Calls++
            $global:LASTEXITCODE = 1
            return "HTTP/2.0 429 Too Many Requests`r`nRetry-After: 60`r`n`r`n{}"
        }

        { & $script:Verify @script:Invocation } | Should -Throw
        $state.Calls | Should -Be 1
        Should -Invoke Start-Sleep -ModuleName Retry -Times 0 -Exactly
    }
}
