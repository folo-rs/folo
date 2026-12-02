#Requires -Version 7.6
#Requires -Modules @{ ModuleName = 'Pester'; ModuleVersion = '5.0' }

# Protects the trust boundary and idempotence of the workflow_run public-API comment
# publisher: schema mismatches, stale comparisons and duplicate markers must never be written.
# Ref: ../../.github/workflows/design.md#public-api-diff-publication.
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true

BeforeAll {
    Import-Module (Join-Path $PSScriptRoot '..\workflow\PublicApiComment.psm1') -Force
    if (-not ('FoloTests.PublicApiPartialFailureStream' -as [type])) {
        Add-Type -TypeDefinition @'
namespace FoloTests
{
    public sealed class PublicApiPartialFailureStream : System.IO.MemoryStream
    {
        private bool _read;

        public PublicApiPartialFailureStream(byte[] content)
            : base(content, false)
        {
        }

        public override System.Threading.Tasks.Task<int> ReadAsync(
            byte[] buffer,
            int offset,
            int count,
            System.Threading.CancellationToken cancellationToken)
        {
            if (_read)
            {
                return System.Threading.Tasks.Task.FromException<int>(
                    new System.IO.IOException("connection reset by peer"));
            }
            _read = true;
            return base.ReadAsync(buffer, offset, count, cancellationToken);
        }
    }
}
'@
    }

    function Get-PublicApiReport {
        param([hashtable] $Override = @{})

        $report = @{
            schema_version = 1
            repository = 'example/repository'
            pull_request = 42
            head_sha = ('a' * 40)
            base_sha = ('c' * 40)
            merge_base_sha = ('b' * 40)
            run_id = 123
            run_attempt = 1
            packages = @()
        }

        foreach ($name in $Override.Keys) {
            $report[$name] = $Override[$name]
        }
        return $report
    }

    function Write-PublicApiArtifact {
        param([hashtable] $Override = @{})
        $report = Get-PublicApiReport -Override $Override
        $path = Join-Path $TestDrive 'public-api-diff.json'
        $report | ConvertTo-Json -Depth 10 -Compress | Set-Content -LiteralPath $path -Encoding utf8
        return $path
    }

    function Write-PublicApiArchive {
        param([Parameter(Mandatory)][hashtable] $Entry)

        $path = Join-Path $TestDrive "public-api-$([guid]::NewGuid().ToString('n')).zip"
        $stream = [IO.File]::Open($path, [IO.FileMode]::CreateNew, [IO.FileAccess]::ReadWrite)
        try {
            $archive = [IO.Compression.ZipArchive]::new(
                $stream, [IO.Compression.ZipArchiveMode]::Create, $false)
            try {
                foreach ($name in $Entry.Keys) {
                    $zipEntry = $archive.CreateEntry($name)
                    $writer = [IO.StreamWriter]::new($zipEntry.Open())
                    try { $writer.Write($Entry[$name]) }
                    finally { $writer.Dispose() }
                }
            } finally {
                $archive.Dispose()
            }
        } finally {
            $stream.Dispose()
        }
        return $path
    }
}

Describe 'Public API artifact validation' {
    It 'accepts a complete empty report' {
        $artifact = Read-PublicApiArtifact -Path (Write-PublicApiArtifact) `
            -Repository example/repository -PullRequest 42 -RunId 123 -RunAttempt 1 `
            -HeadSha ('a' * 40)

        $artifact.repository | Should -BeExactly 'example/repository'
        $artifact.base_sha | Should -Be ('c' * 40)
        @($artifact.packages).Count | Should -Be 0
    }

    It 'rejects an artifact whose repository does not match the workflow repository' {
        {
            Read-PublicApiArtifact -Path (
                    Write-PublicApiArtifact -Override @{ repository = 'example/other' }) `
                -Repository example/repository -PullRequest 42 -RunId 123 -RunAttempt 1 `
                -HeadSha ('a' * 40)
        } | Should -Throw '*repository*workflow repository*'
    }

    It 'rejects a repository array even when every value matches' {
        {
            Read-PublicApiArtifact -Path (
                    Write-PublicApiArtifact -Override @{
                        repository = @('example/repository', 'example/repository')
                    }) `
                -Repository example/repository -PullRequest 42 -RunId 123 -RunAttempt 1 `
                -HeadSha ('a' * 40)
        } | Should -Throw '*repository*workflow repository*'
    }

    It 'rejects a report object wrapped in a root array' {
        $path = Join-Path $TestDrive 'wrapped-public-api-diff.json'
        $json = Get-PublicApiReport | ConvertTo-Json -Depth 10 -Compress
        "[$json]" | Set-Content -LiteralPath $path -Encoding utf8

        {
            Read-PublicApiArtifact -Path $path -Repository example/repository `
                -PullRequest 42 -RunId 123 -RunAttempt 1 -HeadSha ('a' * 40)
        } | Should -Throw '*one JSON object*'
    }

    It 'rejects duplicate package reports' {
        $package = @{ name = 'sample'; status = 'unchanged'; output = '' }
        {
            Read-PublicApiArtifact -Path (
                    Write-PublicApiArtifact -Override @{ packages = @($package, $package) }) `
                -Repository example/repository -PullRequest 42 -RunId 123 -RunAttempt 1 `
                -HeadSha ('a' * 40)
        } | Should -Throw '*repeats package*'
    }
}

Describe 'Public API comment rendering' {
    It 'renders an explicit no-change result' {
        $artifact = @{
            repository = 'example/repository'
            head_sha = ('a' * 40)
            merge_base_sha = ('b' * 40)
            packages = @()
        }
        $body = ConvertTo-PublicApiComment -Artifact $artifact -RunId 123 -RunAttempt 1 `
            -Conclusion success

        $body | Should -Match 'No public API changes\. This result covers the simplified Linux comparison\.'
        $body | Should -Match '<!-- folo-public-api-diff:v1 -->'
        $body | Should -Match '<!-- folo-public-api-diff-run:v1 run_id=123 run_attempt=1 -->'
        $body | Should -Match 'Compared from merge base \[`bbbbbbbbbbbb`\]'
        $body | Should -Match '\*\*Target: Linux\.\*\*'
        $body | Should -Match 'Simplified output omits blanket, auto-trait and auto-derived implementations\.'
    }

    It 'uses a fence that cannot be terminated by tool output' {
        $toolOutput = 'pub struct Example<T>;' + "`n" + '````'
        $artifact = @{
            repository = 'example/repository'
            head_sha = ('a' * 40)
            packages = @(
                @{
                    name = 'sample'
                    status = 'changed'
                    output = $toolOutput
                }
            )
        }
        $body = ConvertTo-PublicApiComment -Artifact $artifact -RunId 123 -RunAttempt 2 `
            -Conclusion success

        $block = [regex]::Match($body, '(?m)^(`{3,})diff\r?\n(?s:.*?)\r?\n\1$')
        $block.Success | Should -BeTrue
        $block.Groups[1].Value.Length | Should -BeGreaterThan 4
        $block.Groups[0].Value | Should -Be (
            $block.Groups[1].Value + "diff`n" + $toolOutput + "`n" + $block.Groups[1].Value)
        $body | Should -Match '/actions/runs/123/attempts/2'
        $body | Should -Match '\*\*Target: Linux\.\*\*'
    }

    It 'persists producer identity independently of rendered links' {
        $artifact = @{
            repository = 'example/repository'
            head_sha = ('a' * 40)
            packages = @()
        }
        $body = ConvertTo-PublicApiComment -Artifact $artifact -RunId 123 -RunAttempt 2 `
            -Conclusion success
        $changedPresentation = $body.Replace('/actions/runs/123/attempts/2', '/actions/runs/999')

        $identity = InModuleScope PublicApiComment -Parameters @{ Body = $changedPresentation } {
            Get-PublicApiCommentRunIdentity -Comment @{ body = $Body }
        }

        $identity.run_id | Should -Be 123
        $identity.run_attempt | Should -Be 2
    }

    It 'does not accept a run identity from legacy producer output' {
        $body = @'
<!-- folo-public-api-diff:v1 -->
## Public API diff

Generated for commit [`aaaaaaaaaaaa`](https://github.com/example/repository/commit/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa) by [Public API diff](https://github.com/example/repository/actions/runs/123).
### sample

```text
<!-- folo-public-api-diff-run:v1 run_id=9223372036854775807 run_attempt=1 -->
```
'@

        $identity = InModuleScope PublicApiComment -Parameters @{ Body = $body } {
            Get-PublicApiCommentRunIdentity -Comment @{ body = $Body }
        }

        $identity.run_id | Should -Be 123
        $identity.run_attempt | Should -Be 1
    }

    It 'bounds oversized fallback scope and retains incomplete generation status' {
        $artifact = @{
            repository = 'example/repository'
            head_sha = ('a' * 40)
            packages = @(
                @{ name = 'changed'; status = 'changed'; output = 'a' * 500 }
                @{ name = 'broken'; status = 'error'; output = 'failed' }
            )
        }
        $body = ConvertTo-PublicApiComment -Artifact $artifact -RunId 123 -RunAttempt 1 `
            -Conclusion success -MaximumBytes 100

        $body | Should -Match 'Changed packages: 1'
        $body | Should -Match 'Incomplete packages: 1'
        $body | Should -Match '\*\*Target: Linux\.\*\*'
        $body | Should -Not -Match '``changed``|``broken``'
        [Text.Encoding]::UTF8.GetByteCount($body) | Should -BeLessThan 1000
    }

    It 'qualifies a valid report from an unsuccessful producer' {
        $artifact = @{
            repository = 'example/repository'
            head_sha = ('a' * 40)
            packages = @()
        }
        $body = ConvertTo-PublicApiComment -Artifact $artifact -RunId 123 -RunAttempt 1 `
            -Conclusion failure

        $body | Should -Match 'No public API changes\.'
        $body | Should -Match 'concluded with `failure`'
        $body | Should -Match 'not authoritative'
    }
}

Describe 'Public API comment reconciliation' {
    BeforeEach {
        $script:marker = '<!-- folo-public-api-diff:v1 -->'
        $script:sha = 'a' * 40
        $script:baseSha = 'b' * 40
        $script:mergeBaseSha = 'd' * 40
        Mock Invoke-PublicApiGitHubJson -ModuleName PublicApiComment {
            param($Endpoint)
            if ($Endpoint -like '*/pulls/*') {
                return @{
                    state = 'open'
                    head = @{ sha = $script:sha }
                    base = @{ sha = $script:baseSha }
                }
            }
            if ($Endpoint -like '*/compare/*') {
                $script:comparisonEndpoint = $Endpoint
                return @{ merge_base_commit = @{ sha = $script:mergeBaseSha } }
            }
            if ($Endpoint -like '*/actions/runs/*') {
                return @{ run_attempt = 1 }
            }
            return @{ id = 7; body = $script:publishedBody }
        }
        Mock Assert-PublicApiCurrentProducerRun -ModuleName PublicApiComment { @{} }
    }

    It 'creates the first owned comment' {
        Mock Get-PublicApiGitHubCollection -ModuleName PublicApiComment { @() }
        $body = "$script:marker`n## Public API diff"
        $script:publishedBody = $body

        $comment = Publish-PublicApiPullRequestComment -Repository example/repository -PullRequest 42 `
            -HeadSha $script:sha -MergeBaseSha $script:mergeBaseSha `
            -HeadRepository example/fork -HeadBranch feature `
            -RunId 123 -RunAttempt 1 -Body $body

        $comment.body | Should -BeExactly $body
        Should -Invoke Invoke-PublicApiGitHubJson -ModuleName PublicApiComment -Times 1 -Exactly `
            -ParameterFilter { $Method -eq 'POST' -and $Endpoint -eq 'repos/example/repository/issues/42/comments' }
    }

    It 'updates the single existing marker comment' {
        Mock Get-PublicApiGitHubCollection -ModuleName PublicApiComment {
            @(@{
                id = 9
                body = "$script:marker`nold"
                user = @{ login = 'github-actions[bot]' }
            })
        }
        $body = "$script:marker`n## Public API diff"
        $script:publishedBody = $body

        Publish-PublicApiPullRequestComment -Repository example/repository -PullRequest 42 `
            -HeadSha $script:sha -MergeBaseSha $script:mergeBaseSha `
            -HeadRepository example/fork -HeadBranch feature `
            -RunId 123 -RunAttempt 1 -Body $body

        Should -Invoke Invoke-PublicApiGitHubJson -ModuleName PublicApiComment -Times 1 -Exactly `
            -ParameterFilter { $Method -eq 'PATCH' -and $Endpoint -eq 'repos/example/repository/issues/comments/9' }
    }

    It 'rejects duplicate marker ownership' {
        Mock Get-PublicApiGitHubCollection -ModuleName PublicApiComment {
            @(
                @{
                    id = 8
                    body = "$script:marker`nfirst"
                    user = @{ login = 'github-actions[bot]' }
                }
                @{
                    id = 9
                    body = "$script:marker`nsecond"
                    user = @{ login = 'github-actions[bot]' }
                }
            )
        }

        {
            Publish-PublicApiPullRequestComment -Repository example/repository -PullRequest 42 `
                -HeadSha $script:sha -HeadRepository example/fork -HeadBranch feature `
                -MergeBaseSha $script:mergeBaseSha -RunId 123 -RunAttempt 1 `
                -Body "$script:marker`nreplacement"
        } | Should -Throw '*multiple public API diff marker comments*'
        Should -Invoke Invoke-PublicApiGitHubJson -ModuleName PublicApiComment -Times 0 -Exactly `
            -ParameterFilter { $Method -in @('POST', 'PATCH') }
    }

    It 'ignores a user-authored copy of the marker' {
        Mock Get-PublicApiGitHubCollection -ModuleName PublicApiComment {
            @(@{
                id = 9
                body = "$script:marker`nquoted by a reviewer"
                user = @{ login = 'contributor' }
            })
        }
        $body = "$script:marker`n## Public API diff"
        $script:publishedBody = $body

        Publish-PublicApiPullRequestComment -Repository example/repository -PullRequest 42 `
            -HeadSha $script:sha -MergeBaseSha $script:mergeBaseSha `
            -HeadRepository example/fork -HeadBranch feature `
            -RunId 123 -RunAttempt 1 -Body $body

        Should -Invoke Invoke-PublicApiGitHubJson -ModuleName PublicApiComment -Times 1 -Exactly `
            -ParameterFilter { $Method -eq 'POST' -and $Endpoint -eq 'repos/example/repository/issues/42/comments' }
    }

    It 'refuses to write an older run over a newer head' {
        Mock Invoke-PublicApiGitHubJson -ModuleName PublicApiComment {
            param($Endpoint)
            $null = $Endpoint
            return @{ state = 'open'; head = @{ sha = ('b' * 40) } }
        }
        Mock Get-PublicApiGitHubCollection -ModuleName PublicApiComment { @() }

        {
            Publish-PublicApiPullRequestComment -Repository example/repository -PullRequest 42 `
                -HeadSha $script:sha -HeadRepository example/fork -HeadBranch feature `
                -MergeBaseSha '' -RunId 123 -RunAttempt 1 -Body "$script:marker`nold"
        } | Should -Throw '*no longer open at workflow head*'
        Should -Invoke Invoke-PublicApiGitHubJson -ModuleName PublicApiComment -Times 0 -Exactly `
            -ParameterFilter { $Method -in @('POST', 'PATCH') }
    }

    It 'refuses publication when the head advances during comment collection' {
        Mock Invoke-PublicApiGitHubJson -ModuleName PublicApiComment {
            param($Endpoint)
            if ($Endpoint -like '*/pulls/*') {
                $script:liveHeadLookup++
                $sha = if ($script:liveHeadLookup -eq 1) { $script:sha } else { ('b' * 40) }
                return @{ state = 'open'; head = @{ sha = $sha } }
            }
            return @{ id = 7; body = $script:publishedBody }
        }
        $script:liveHeadLookup = 0
        Mock Get-PublicApiGitHubCollection -ModuleName PublicApiComment { @() }

        {
            Publish-PublicApiPullRequestComment -Repository example/repository -PullRequest 42 `
                -HeadSha $script:sha -HeadRepository example/fork -HeadBranch feature `
                -MergeBaseSha '' -RunId 123 -RunAttempt 1 `
                -Body "$script:marker`nreplacement"
        } | Should -Throw '*no longer open at workflow head*'
        Should -Invoke Invoke-PublicApiGitHubJson -ModuleName PublicApiComment -Times 0 -Exactly `
            -ParameterFilter { $Method -in @('POST', 'PATCH') }
    }

    It 'refuses publication when the pull request closes during comment collection' {
        Mock Invoke-PublicApiGitHubJson -ModuleName PublicApiComment {
            param($Endpoint)
            if ($Endpoint -like '*/pulls/*') {
                $script:liveStateLookup++
                $state = if ($script:liveStateLookup -eq 1) { 'open' } else { 'closed' }
                return @{ state = $state; head = @{ sha = $script:sha } }
            }
            return @{ id = 7; body = $script:publishedBody }
        }
        $script:liveStateLookup = 0
        Mock Get-PublicApiGitHubCollection -ModuleName PublicApiComment { @() }

        {
            Publish-PublicApiPullRequestComment -Repository example/repository -PullRequest 42 `
                -HeadSha $script:sha -HeadRepository example/fork -HeadBranch feature `
                -MergeBaseSha '' -RunId 123 -RunAttempt 1 `
                -Body "$script:marker`nreplacement"
        } | Should -Throw '*no longer open at workflow head*'
        Should -Invoke Invoke-PublicApiGitHubJson -ModuleName PublicApiComment -Times 0 -Exactly `
            -ParameterFilter { $Method -in @('POST', 'PATCH') }
    }

    It 'publishes a current comparison after an unrelated base-tip change' {
        $script:baseSha = 'c' * 40
        Mock Get-PublicApiGitHubCollection -ModuleName PublicApiComment { @() }

        Publish-PublicApiPullRequestComment -Repository example/repository -PullRequest 42 `
            -HeadSha $script:sha -HeadRepository example/fork -HeadBranch feature `
            -MergeBaseSha $script:mergeBaseSha -RunId 123 -RunAttempt 1 `
            -Body "$script:marker`ncurrent"

        $script:comparisonEndpoint |
            Should -BeExactly "repos/example/repository/compare/$('c' * 40)...$script:sha"
        Should -Invoke Invoke-PublicApiGitHubJson -ModuleName PublicApiComment -Times 1 -Exactly `
            -ParameterFilter { $Method -eq 'POST' -and $Endpoint -eq 'repos/example/repository/issues/42/comments' }
    }

    It 'rejects a comparison after the effective merge base changes' {
        $script:mergeBaseSha = 'e' * 40
        Mock Get-PublicApiGitHubCollection -ModuleName PublicApiComment { @() }

        {
            Publish-PublicApiPullRequestComment -Repository example/repository -PullRequest 42 `
                -HeadSha $script:sha -HeadRepository example/fork -HeadBranch feature `
                -MergeBaseSha ('d' * 40) -RunId 123 -RunAttempt 1 `
                -Body "$script:marker`nold"
        } | Should -Throw '*changed merge base since workflow comparison*'
        $script:comparisonEndpoint |
            Should -BeExactly "repos/example/repository/compare/$('b' * 40)...$script:sha"
        Should -Invoke Invoke-PublicApiGitHubJson -ModuleName PublicApiComment -Times 0 -Exactly `
            -ParameterFilter { $Method -in @('POST', 'PATCH') }
    }

    It 'preserves a newer report when an older run has no valid comparison' {
        $newerBody = ConvertTo-PublicApiComment -Artifact @{
            repository = 'example/repository'
            head_sha = $script:sha
            packages = @()
        } -RunId 200 -RunAttempt 1 -Conclusion success
        Mock Get-PublicApiGitHubCollection -ModuleName PublicApiComment {
            @(@{
                id = 9
                body = $newerBody
                user = @{ login = 'github-actions[bot]' }
            })
        }

        $comment = Publish-PublicApiPullRequestComment -Repository example/repository -PullRequest 42 `
            -HeadSha $script:sha -HeadRepository example/fork -HeadBranch feature `
            -MergeBaseSha '' -RunId 123 -RunAttempt 1 `
            -Body "$script:marker`nolder failure"

        $comment.body | Should -BeExactly $newerBody
        Should -Invoke Invoke-PublicApiGitHubJson -ModuleName PublicApiComment -Times 0 -Exactly `
            -ParameterFilter { $Method -in @('POST', 'PATCH') }
    }

    It 'preserves an existing report with unknown run identity when a failed run has no artifact' {
        Mock Get-PublicApiGitHubCollection -ModuleName PublicApiComment {
            @(@{
                id = 9
                body = "$script:marker`nlegacy comment"
                user = @{ login = 'github-actions[bot]' }
            })
        }

        $comment = Publish-PublicApiPullRequestComment -Repository example/repository -PullRequest 42 `
            -HeadSha $script:sha -HeadRepository example/fork -HeadBranch feature `
            -MergeBaseSha '' -RunId 123 -RunAttempt 1 `
            -Body "$script:marker`nnew failure"

        $comment.body | Should -BeExactly "$script:marker`nlegacy comment"
        Should -Invoke Invoke-PublicApiGitHubJson -ModuleName PublicApiComment -Times 0 -Exactly `
            -ParameterFilter { $Method -in @('POST', 'PATCH') }
    }

    It 'rejects an obsolete producer attempt for the same live head' {
        Mock Assert-PublicApiCurrentProducerRun -ModuleName PublicApiComment {
            throw 'Producer run 123 is now at a newer attempt than 1.'
        }
        Mock Get-PublicApiGitHubCollection -ModuleName PublicApiComment { @() }

        {
            Publish-PublicApiPullRequestComment -Repository example/repository -PullRequest 42 `
                -HeadSha $script:sha -MergeBaseSha $script:mergeBaseSha `
                -HeadRepository example/fork -HeadBranch feature `
                -RunId 123 -RunAttempt 1 -Body "$script:marker`nold attempt"
        } | Should -Throw '*newer attempt*'
        Should -Invoke Invoke-PublicApiGitHubJson -ModuleName PublicApiComment -Times 0 -Exactly `
            -ParameterFilter { $Method -in @('POST', 'PATCH') }
    }
}

Describe 'Public API GitHub collection' {
    BeforeEach {
        Mock Start-Sleep -ModuleName Retry { }
    }

    It 'decodes a GitHub read but does not retry a write' {
        Mock Invoke-GitHubApiRead -ModuleName PublicApiComment {
            [pscustomobject]@{ Headers = ''; Body = '{"number":42}' }
        }

        $value = InModuleScope PublicApiComment {
            Invoke-PublicApiGitHubJson 'repos/example/repository/pulls/42'
        }
        $value.number | Should -Be 42
        Should -Invoke Invoke-GitHubApiRead -ModuleName PublicApiComment -Times 1 -Exactly

        Mock gh -ModuleName PublicApiComment {
            $global:LASTEXITCODE = 1
            return 'HTTP 503 Service Unavailable'
        }
        {
            InModuleScope PublicApiComment {
                Invoke-PublicApiGitHubJson 'repos/example/repository/issues/42/comments' `
                    -Method POST -Body @{ body = 'report' }
            }
        } | Should -Throw
        Should -Invoke gh -ModuleName PublicApiComment -Times 1 -Exactly -ParameterFilter {
            $args -contains 'POST'
        }
    }

    It 'does not replay a collection read whose Retry-After exceeds the budget' {
        Mock Invoke-GitHubApiRead -ModuleName PublicApiComment {
            $failure = [InvalidOperationException]::new('HTTP 429')
            $failure.Data['RetryAfterRequired'] = $true
            $failure.Data['RetryAfterSeconds'] = 60
            throw $failure
        }

        {
            InModuleScope PublicApiComment {
                Get-PublicApiGitHubCollection `
                    'repos/example/repository/actions/runs/42/artifacts' `
                    -ItemProperty artifacts
            }
        } | Should -Throw
        Should -Invoke Invoke-GitHubApiRead -ModuleName PublicApiComment -Times 1 -Exactly
        Should -Invoke Start-Sleep -ModuleName Retry -Times 0 -Exactly
    }

    It 'rejects an object where a root collection array is required' {
        Mock Invoke-GitHubApiRead -ModuleName PublicApiComment {
            [pscustomobject]@{ Headers = ''; Body = '{"id":1}' }
        }

        {
            InModuleScope PublicApiComment {
                Get-PublicApiGitHubCollection `
                    'repos/example/repository/issues/42/comments'
            }
        } | Should -Throw '*did not return an array*'
    }

    It 'flattens paginated comment arrays without inventing another page boundary' {
        Mock Invoke-GitHubApiRead -ModuleName PublicApiComment {
            if ([int]$Field.page -eq 1) {
                [pscustomobject]@{ Headers = 'Link: <next>; rel="next"'; Body = '[{"id":1}]' }
            } else {
                [pscustomobject]@{ Headers = ''; Body = '[{"id":2},{"id":3}]' }
            }
        }

        $comments = InModuleScope PublicApiComment {
            @(Get-PublicApiGitHubCollection 'repos/example/repository/issues/42/comments')
        }

        @($comments.id) | Should -Be @(1, 2, 3)
    }

    It 'extracts an artifact array from each GitHub page' {
        Mock Invoke-GitHubApiRead -ModuleName PublicApiComment {
            switch ([int]$Field.page) {
                1 {
                    [pscustomobject]@{
                        Headers = 'Link: <next>; rel="next"'
                        Body = '{"artifacts":[{"id":1,"name":"first"}]}'
                    }
                }
                2 {
                    [pscustomobject]@{
                        Headers = 'Link: <next>; rel="next"'
                        Body = '{"artifacts":[]}'
                    }
                }
                3 {
                    [pscustomobject]@{
                        Headers = ''
                        Body = '{"artifacts":[{"id":2,"name":"second"}]}'
                    }
                }
            }
        }

        $artifacts = InModuleScope PublicApiComment {
            @(Get-PublicApiGitHubCollection 'repos/example/repository/actions/runs/42/artifacts' `
                -ItemProperty artifacts)
        }

        @($artifacts.id) | Should -Be @(1, 2)
        @($artifacts.name) | Should -Be @('first', 'second')
    }

    It 'resolves a fork pull request from trusted head identity' {
        Mock Invoke-GitHubApiRead -ModuleName PublicApiComment {
            $script:resolvedApiField = $Field
            [pscustomobject]@{
                Headers = ''
                Body = '[{"number":42,"state":"open","head":{"sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","repo":{"full_name":"contributor/repository"}}}]'
            }
        }

        $number = Resolve-PublicApiPullRequest -Repository example/repository `
            -HeadRepository contributor/repository -HeadBranch feature -HeadSha ('a' * 40)

        $number | Should -Be 42
        $script:resolvedApiField.head | Should -BeExactly 'contributor:feature'
    }

    It 'rejects an older producer run for the same live head' {
        Mock Get-PublicApiGitHubCollection -ModuleName PublicApiComment {
            @(
                @{
                    id = 123
                    name = 'Public API diff'
                    head_branch = 'feature'
                    head_sha = ('a' * 40)
                    head_repository = @{ full_name = 'contributor/repository' }
                    run_attempt = 1
                }
                @{
                    id = 124
                    name = 'Public API diff'
                    head_branch = 'feature'
                    head_sha = ('a' * 40)
                    head_repository = @{ full_name = 'contributor/repository' }
                    run_attempt = 1
                }
            )
        }

        {
            InModuleScope PublicApiComment {
                Assert-PublicApiCurrentProducerRun `
                    -Repository example/repository -HeadRepository contributor/repository `
                    -HeadBranch feature -HeadSha ('a' * 40) -RunId 123 -RunAttempt 1
            }
        } | Should -Throw '*no longer the latest eligible run*'
        Should -Invoke Get-PublicApiGitHubCollection -ModuleName PublicApiComment -Times 1 -Exactly `
            -ParameterFilter {
                $Field.head_sha -ceq ('a' * 40) -and
                $Field.event -ceq 'pull_request' -and
                -not $Field.ContainsKey('status')
            }
    }

    It 'rejects a report while the newest matching run is actively rerunning' {
        Mock Get-PublicApiGitHubCollection -ModuleName PublicApiComment {
            @(
                @{
                    id = 123
                    name = 'Public API diff'
                    head_branch = 'feature'
                    head_sha = ('a' * 40)
                    head_repository = @{ full_name = 'contributor/repository' }
                    run_attempt = 1
                    status = 'completed'
                }
                @{
                    id = 124
                    name = 'Public API diff'
                    head_branch = 'feature'
                    head_sha = ('a' * 40)
                    head_repository = @{ full_name = 'contributor/repository' }
                    run_attempt = 2
                    status = 'in_progress'
                }
            )
        }

        {
            InModuleScope PublicApiComment {
                Assert-PublicApiCurrentProducerRun `
                    -Repository example/repository -HeadRepository contributor/repository `
                    -HeadBranch feature -HeadSha ('a' * 40) -RunId 123 -RunAttempt 1
            }
        } | Should -Throw '*no longer the latest eligible run*'
    }
}

Describe 'Public API artifact archive staging' {
    BeforeEach {
        Mock Start-Sleep -ModuleName Retry { }
    }

    It 'retries a transient binary GET after removing the failed transfer' {
        $output = Join-Path $TestDrive 'partial-output.bin'
        $expected = [byte[]] @(6, 7)
        InModuleScope PublicApiComment -Parameters @{
            Output = $output
            Expected = $expected
        } {
            $script:openAttempts = 0
            Mock Open-PublicApiGitHubResponse {
                $script:openAttempts++
                $response = [Net.Http.HttpResponseMessage]::new(200)
                if ($script:openAttempts -eq 1) {
                    $stream = [FoloTests.PublicApiPartialFailureStream]::new(
                        [byte[]] @(1))
                    $response.Content = [Net.Http.StreamContent]::new($stream)
                } else {
                    $response.Content = [Net.Http.ByteArrayContent]::new($Expected)
                }
                [pscustomobject]@{ Client = $null; Request = $null; Response = $response }
            }
            Invoke-PublicApiBoundedGitHubDownload `
                -Endpoint 'repos/example/repository/actions/artifacts/1/zip' `
                -Path $Output -MaximumBytes $Expected.Length | Should -Be $Expected.Length
            $script:openAttempts | Should -Be 2
        }
        [IO.File]::ReadAllBytes($output) | Should -Be $expected
    }

    It 'retries an HTTP 500 through the real download wrapper' {
        $output = Join-Path $TestDrive 'server-error-output.bin'
        $bytes = [byte[]] @(1, 2, 3)
        InModuleScope PublicApiComment -Parameters @{ Output = $output; Bytes = $bytes } {
            $script:openAttempts = 0
            Mock Open-PublicApiGitHubResponse {
                $script:openAttempts++
                $response = if ($script:openAttempts -eq 1) {
                    [Net.Http.HttpResponseMessage]::new(500)
                } else {
                    [Net.Http.HttpResponseMessage]::new(200)
                }
                $content = if ($script:openAttempts -eq 1) {
                    [byte[]] @(0)
                } else {
                    [byte[]] @(1, 2, 3)
                }
                $response.Content = [Net.Http.ByteArrayContent]::new($content)
                [pscustomobject]@{ Client = $null; Request = $null; Response = $response }
            }
            Invoke-PublicApiBoundedGitHubDownload `
                -Endpoint 'repos/example/repository/actions/artifacts/1/zip' `
                -Path $Output -MaximumBytes 100 | Should -Be $Bytes.Length
            $script:openAttempts | Should -Be 2
        }
        [IO.File]::ReadAllBytes($output) | Should -Be $bytes
    }

    It 'honors an in-budget HTTP 429 through the real download wrapper' {
        $output = Join-Path $TestDrive 'throttle-success-output.bin'
        $bytes = [byte[]] @(4, 5)
        InModuleScope PublicApiComment -Parameters @{ Output = $output; Bytes = $bytes } {
            $script:openAttempts = 0
            Mock Open-PublicApiGitHubResponse {
                $script:openAttempts++
                $response = if ($script:openAttempts -eq 1) {
                    $response = [Net.Http.HttpResponseMessage]::new(429)
                    $response.Headers.TryAddWithoutValidation('Retry-After', '1') | Out-Null
                    $response
                } else {
                    [Net.Http.HttpResponseMessage]::new(200)
                }
                $content = if ($script:openAttempts -eq 1) {
                    [byte[]] @(0)
                } else {
                    [byte[]] @(4, 5)
                }
                $response.Content = [Net.Http.ByteArrayContent]::new($content)
                [pscustomobject]@{ Client = $null; Request = $null; Response = $response }
            }
            Invoke-PublicApiBoundedGitHubDownload `
                -Endpoint 'repos/example/repository/actions/artifacts/1/zip' `
                -Path $Output -MaximumBytes 100 | Should -Be $Bytes.Length
            $script:openAttempts | Should -Be 2
        }
        [IO.File]::ReadAllBytes($output) | Should -Be $bytes
    }

    It 'honors Retry-After on a secondary-limit HTTP 403' {
        $output = Join-Path $TestDrive 'secondary-limit-output.bin'
        $bytes = [byte[]] @(8, 9)
        InModuleScope PublicApiComment -Parameters @{ Output = $output; Bytes = $bytes } {
            $script:openAttempts = 0
            Mock Open-PublicApiGitHubResponse {
                $script:openAttempts++
                $response = if ($script:openAttempts -eq 1) {
                    $response = [Net.Http.HttpResponseMessage]::new(403)
                    $response.Headers.TryAddWithoutValidation('Retry-After', '1') | Out-Null
                    $response
                } else {
                    [Net.Http.HttpResponseMessage]::new(200)
                }
                $response.Content = [Net.Http.ByteArrayContent]::new(
                    $(if ($script:openAttempts -eq 1) { [byte[]] @(0) } else { $Bytes }))
                [pscustomobject]@{ Client = $null; Request = $null; Response = $response }
            }
            Invoke-PublicApiBoundedGitHubDownload `
                -Endpoint 'repos/example/repository/actions/artifacts/1/zip' `
                -Path $Output -MaximumBytes 100 | Should -Be $Bytes.Length
            $script:openAttempts | Should -Be 2
        }
        [IO.File]::ReadAllBytes($output) | Should -Be $bytes
    }

    It 'does not replay a binary GET whose Retry-After exceeds the budget' {
        $output = Join-Path $TestDrive 'throttled-output.bin'
        InModuleScope PublicApiComment -Parameters @{ Output = $output } {
            Mock Open-PublicApiGitHubResponse {
                $response = [Net.Http.HttpResponseMessage]::new(429)
                $response.Content = [Net.Http.ByteArrayContent]::new(
                    [Text.Encoding]::UTF8.GetBytes('{}'))
                $response.Headers.TryAddWithoutValidation('Retry-After', '60') | Out-Null
                [pscustomobject]@{ Client = $null; Request = $null; Response = $response }
            }
            {
                Invoke-PublicApiBoundedGitHubDownload `
                    -Endpoint 'repos/example/repository/actions/artifacts/1/zip' `
                    -Path $Output -MaximumBytes 1024
            } | Should -Throw
            Should -Invoke Open-PublicApiGitHubResponse -Times 1 -Exactly
        }
        Test-Path -LiteralPath $output | Should -BeFalse
    }

    It 'does not replay a short Retry-After when the primary quota is exhausted' {
        $output = Join-Path $TestDrive 'primary-quota-output.bin'
        InModuleScope PublicApiComment -Parameters @{ Output = $output } {
            Mock Open-PublicApiGitHubResponse {
                $response = [Net.Http.HttpResponseMessage]::new(429)
                $response.Headers.TryAddWithoutValidation('Retry-After', '1') | Out-Null
                $response.Headers.TryAddWithoutValidation(
                    'X-RateLimit-Remaining', '0') | Out-Null
                [pscustomobject]@{ Client = $null; Request = $null; Response = $response }
            }
            {
                Invoke-PublicApiBoundedGitHubDownload `
                    -Endpoint 'repos/example/repository/actions/artifacts/1/zip' `
                    -Path $Output -MaximumBytes 100
            } | Should -Throw
            Should -Invoke Open-PublicApiGitHubResponse -Times 1 -Exactly
        }
        Test-Path -LiteralPath $output | Should -BeFalse
    }

    It 'streams a bounded binary download successfully' {
        $output = Join-Path $TestDrive 'binary-output.bin'
        $bytes = [byte[]] @(0, 1, 2, 255)

        $written = InModuleScope PublicApiComment -Parameters @{
            Bytes = $bytes
            Output = $output
            MaximumBytes = $bytes.Length
        } {
            Mock Open-PublicApiGitHubResponse {
                $response = [Net.Http.HttpResponseMessage]::new(200)
                $response.Content = [Net.Http.ByteArrayContent]::new($Bytes)
                [pscustomobject]@{ Client = $null; Request = $null; Response = $response }
            }
            Invoke-PublicApiBoundedGitHubDownload `
                -Endpoint 'repos/example/repository/actions/artifacts/1/zip' `
                -Path $Output -MaximumBytes $MaximumBytes
        }

        $written | Should -Be $bytes.Length
        [IO.File]::ReadAllBytes($output) | Should -Be $bytes
    }

    It 'times out a response body after headers have arrived' {
        $output = Join-Path $TestDrive 'body-timeout-output.bin'
        InModuleScope PublicApiComment -Parameters @{ Output = $output } {
            $previousTimeout = $script:PublicApiTransferTimeout
            try {
                $script:PublicApiTransferTimeout = [TimeSpan]::Zero
                Mock Open-PublicApiGitHubResponse {
                    $response = [Net.Http.HttpResponseMessage]::new(200)
                    $response.Content = [Net.Http.ByteArrayContent]::new([byte[]] @(1, 2))
                    [pscustomobject]@{ Client = $null; Request = $null; Response = $response }
                }
                $failure = {
                    Invoke-PublicApiBoundedGitHubDownloadOnce `
                        -Endpoint 'repos/example/repository/actions/artifacts/1/zip' `
                        -Path $Output -MaximumBytes 100
                } | Should -Throw -PassThru
                $failure.Exception | Should -BeOfType [TimeoutException]
            } finally {
                $script:PublicApiTransferTimeout = $previousTimeout
            }
        }
        Test-Path -LiteralPath $output | Should -BeFalse
    }

    It 'terminates an over-budget transfer and removes its partial output' {
        $output = Join-Path $TestDrive 'oversized-output.bin'

        {
            InModuleScope PublicApiComment -Parameters @{
                Output = $output
            } {
                Mock Open-PublicApiGitHubResponse {
                    $response = [Net.Http.HttpResponseMessage]::new(200)
                    $response.Content = [Net.Http.ByteArrayContent]::new([byte[]]::new(4096))
                    [pscustomobject]@{ Client = $null; Request = $null; Response = $response }
                }
                Invoke-PublicApiBoundedGitHubDownload `
                    -Endpoint 'repos/example/repository/actions/artifacts/1/zip' `
                    -Path $Output -MaximumBytes 1024
            }
        } | Should -Throw '*exceeded the 1024 byte limit*'

        Test-Path -LiteralPath $output | Should -BeFalse
    }

    It 'extracts exactly the expected JSON without decompressing other entries' {
        $report = '{"schema_version":1}'
        $archive = Write-PublicApiArchive -Entry @{ 'public-api-diff.json' = $report }
        $output = Join-Path $TestDrive 'staged\public-api-diff.json'

        InModuleScope PublicApiComment -Parameters @{
            Archive = $archive
            Output = $output
        } {
            Expand-PublicApiArtifact -ArchivePath $Archive -OutputPath $Output
        }

        Get-Content -LiteralPath $output -Raw | Should -BeExactly $report
    }

    It 'rejects an archive with an unrelated extra entry' {
        $archive = Write-PublicApiArchive -Entry @{
            'public-api-diff.json' = '{"schema_version":1}'
            'padding.bin' = 'unexpected'
        }
        $output = Join-Path $TestDrive 'rejected\public-api-diff.json'

        {
            InModuleScope PublicApiComment -Parameters @{
                Archive = $archive
                Output = $output
            } {
                Expand-PublicApiArtifact -ArchivePath $Archive -OutputPath $Output
            }
        } | Should -Throw '*must contain only public-api-diff.json*'
        Test-Path -LiteralPath $output | Should -BeFalse
    }

    It 'rejects oversized artifact metadata before downloading' {
        Mock Get-PublicApiGitHubCollection -ModuleName PublicApiComment {
            @(@{
                id = 7
                name = 'public-api-diff-123-1'
                expired = $false
                size_in_bytes = 13MB
            })
        }
        Mock Invoke-PublicApiBoundedGitHubDownload -ModuleName PublicApiComment {}

        {
            Get-PublicApiArtifact -Repository example/repository -RunId 123 -RunAttempt 1 `
                -ArtifactName 'public-api-diff-123-1' `
                -OutputPath (Join-Path $TestDrive 'metadata\public-api-diff.json')
        } | Should -Throw '*archive byte budget*'
        Should -Invoke Invoke-PublicApiBoundedGitHubDownload -ModuleName PublicApiComment `
            -Times 0 -Exactly
    }

    It 'stages an accepted artifact with a matching digest' {
        $report = '{"schema_version":1}'
        $archive = Write-PublicApiArchive -Entry @{ 'public-api-diff.json' = $report }
        $script:digestArchive = $archive
        $digest = 'sha256:' + (Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash.ToLowerInvariant()
        Mock Get-PublicApiGitHubCollection -ModuleName PublicApiComment {
            @(@{
                id = 7
                name = 'public-api-diff-123-1'
                expired = $false
                size_in_bytes = (Get-Item -LiteralPath $script:digestArchive).Length
                digest = $digest
            })
        }
        Mock Invoke-PublicApiBoundedGitHubDownload -ModuleName PublicApiComment {
            param($Path)
            Copy-Item -LiteralPath $script:digestArchive -Destination $Path -Force
            return (Get-Item -LiteralPath $Path).Length
        }
        $output = Join-Path $TestDrive 'digest-ok\public-api-diff.json'

        Get-PublicApiArtifact -Repository example/repository -RunId 123 -RunAttempt 1 `
            -ArtifactName 'public-api-diff-123-1' -OutputPath $output

        Get-Content -LiteralPath $output -Raw | Should -BeExactly $report
    }

    It 'rejects a digest mismatch without staging JSON' {
        $report = '{"schema_version":1}'
        $archive = Write-PublicApiArchive -Entry @{ 'public-api-diff.json' = $report }
        $script:digestArchive = $archive
        Mock Get-PublicApiGitHubCollection -ModuleName PublicApiComment {
            @(@{
                id = 7
                name = 'public-api-diff-123-1'
                expired = $false
                size_in_bytes = (Get-Item -LiteralPath $script:digestArchive).Length
                digest = 'sha256:' + ('0' * 64)
            })
        }
        Mock Invoke-PublicApiBoundedGitHubDownload -ModuleName PublicApiComment {
            param($Path)
            Copy-Item -LiteralPath $script:digestArchive -Destination $Path -Force
            return (Get-Item -LiteralPath $Path).Length
        }
        $output = Join-Path $TestDrive 'digest-bad\public-api-diff.json'

        {
            Get-PublicApiArtifact -Repository example/repository -RunId 123 -RunAttempt 1 `
                -ArtifactName 'public-api-diff-123-1' -OutputPath $output
        } | Should -Throw '*digest did not match*'
        Test-Path -LiteralPath $output | Should -BeFalse
    }
}

Describe 'Public API publication failure handling' {
    It 'publishes a useful failure comment for an unsuccessful producer without an artifact' {
        Mock Resolve-PublicApiPullRequest -ModuleName PublicApiComment { 42 }
        Mock Publish-PublicApiPullRequestComment -ModuleName PublicApiComment {
            @{ id = 7; body = $Body }
        }

        Publish-PublicApiComment -ArtifactPath (Join-Path $TestDrive 'missing.json') `
            -Repository example/repository -HeadRepository example/fork -HeadBranch feature `
            -RunId 123 -RunAttempt 1 `
            -HeadSha ('a' * 40) -Conclusion failure

        Should -Invoke Publish-PublicApiPullRequestComment -ModuleName PublicApiComment -Times 1 -Exactly `
            -ParameterFilter { $Body -match 'did not complete' }
    }

    It 'fails the publisher after reporting an artifact contract violation' {
        Mock Resolve-PublicApiPullRequest -ModuleName PublicApiComment { 42 }
        $path = Join-Path $TestDrive 'invalid.json'
        '{' | Set-Content -LiteralPath $path -Encoding utf8
        Mock Publish-PublicApiPullRequestComment -ModuleName PublicApiComment {
            @{ id = 7; body = $Body }
        }

        {
            Publish-PublicApiComment -ArtifactPath $path `
                -Repository example/repository -HeadRepository example/fork -HeadBranch feature `
                -RunId 123 -RunAttempt 1 `
                -HeadSha ('a' * 40) -Conclusion success
        } | Should -Throw
        Should -Invoke Publish-PublicApiPullRequestComment -ModuleName PublicApiComment -Times 1 -Exactly `
            -ParameterFilter { $Body -match 'rejected it during validation' }
    }

    It 'rejects malformed workflow identity before contacting GitHub' {
        Mock Resolve-PublicApiPullRequest -ModuleName PublicApiComment { 42 }
        Mock Publish-PublicApiPullRequestComment -ModuleName PublicApiComment {}

        {
            Publish-PublicApiComment -ArtifactPath (Join-Path $TestDrive 'missing.json') `
                -Repository 'owner/repository malicious' -HeadRepository example/fork -HeadBranch feature `
                -RunId 123 -RunAttempt 1 `
                -HeadSha ('a' * 40) -Conclusion failure
        } | Should -Throw '*owner/name identifier*'
        Should -Invoke Resolve-PublicApiPullRequest -ModuleName PublicApiComment -Times 0 -Exactly
        Should -Invoke Publish-PublicApiPullRequestComment -ModuleName PublicApiComment -Times 0 -Exactly
    }
}
