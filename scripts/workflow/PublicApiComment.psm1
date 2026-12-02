#Requires -Version 7.6

# The trusted public-API publisher workflow uses this module to validate an artifact produced
# by untrusted PR code and reconcile one marker-owned GitHub comment. PowerShell is appropriate
# at this boundary because the workflow must remain able to report a failed Rust/tool setup.
# Ref: ../../.github/workflows/design.md#public-api-diff-publication.
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true

Import-Module (Join-Path $PSScriptRoot '..\utility\Retry.psm1') -Force

$script:PublicApiCommentMarker = '<!-- folo-public-api-diff:v1 -->'
# These are internal input budgets, not limits advertised by cargo-public-api. The total cap
# permits several substantial package reports in one artifact while bounding downloaded JSON.
# The smaller per-package cap prevents one package from consuming the complete input budget.
$script:MaximumArtifactBytes = 8MB
$script:MaximumPackageOutputBytes = 2MB
# This internal cap permits one worst-case accepted JSON report plus ZIP metadata and rejects
# archives padded with unrelated data before the full download reaches disk.
$script:MaximumArtifactArchiveBytes = 12MB
# Match the existing operational allowance for one authenticated response, including headers
# and body. This bound also applies after HttpCompletionOption::ResponseHeadersRead.
$script:PublicApiTransferTimeout = [TimeSpan]::FromSeconds(120)
# GitHub comment limits apply to the final body. Keep the normal rendered report below that
# boundary and use the compact count-based fallback for exceptionally large API surfaces.
# The 60 KiB presentation cutoff leaves about 4 KiB below the 64 KiB writer guard. The writer's
# byte guard is deliberately tighter than the platform's character-oriented limit.
$script:MaximumCommentBytes = 60KB

function Get-PublicApiJsonProperty {
    # Makes schema-field access explicit while preserving the distinction between a missing
    # field and a present field with a falsey value.
    [CmdletBinding()]
    param(
        [Parameter(Mandatory)][hashtable] $Object,
        [Parameter(Mandatory)][string] $Name
    )

    if (-not $Object.ContainsKey($Name)) {
        throw "Public API artifact is missing '$Name'."
    }
    $value = $Object[$Name]
    if ($value -is [array]) { return ,$value }
    return $value
}

function Assert-PublicApiText {
    # Public API output crosses a trust boundary into GitHub Markdown. Control characters
    # provide no useful diff content and can make rendering or logging ambiguous, so reject them.
    [CmdletBinding()]
    param(
        [Parameter(Mandatory)][AllowEmptyString()][string] $Text,
        [Parameter(Mandatory)][string] $Name
    )

    if ($Text -cmatch '[\x00-\x08\x0B\x0C\x0E-\x1F]') {
        throw "Public API artifact field '$Name' contains unsupported control characters."
    }
}

function Assert-PublicApiEventIdentity {
    # These values come from workflow_run expressions, but API endpoints and Markdown links still
    # benefit from rejecting malformed identities before the publisher uses them.
    [CmdletBinding()]
    param(
        [Parameter(Mandatory)][string] $Repository,
        [Parameter(Mandatory)][long] $PullRequest,
        [Parameter(Mandatory)][long] $RunId,
        [Parameter(Mandatory)][long] $RunAttempt,
        [Parameter(Mandatory)][string] $HeadSha
    )

    if ($Repository -cnotmatch '^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$') {
        throw "Workflow repository '$Repository' is not an owner/name identifier."
    }
    if ($PullRequest -le 0 -or $RunId -le 0 -or $RunAttempt -le 0) {
        throw 'Workflow PR, run and attempt identities must be positive integers.'
    }
    if ($HeadSha -cnotmatch '^[0-9a-f]{40}([0-9a-f]{24})?$') {
        throw 'Workflow head_sha must be a full Git object ID.'
    }
}

function Assert-PublicApiRunIdentity {
    # Validates all event-bound values that do not require resolving a PR, so malformed trusted
    # event input cannot trigger a GitHub read before local validation completes.
    [CmdletBinding()]
    param(
        [Parameter(Mandatory)][string] $Repository,
        [Parameter(Mandatory)][string] $HeadRepository,
        [Parameter(Mandatory)][string] $HeadBranch,
        [Parameter(Mandatory)][long] $RunId,
        [Parameter(Mandatory)][long] $RunAttempt,
        [Parameter(Mandatory)][string] $HeadSha
    )

    if ($Repository -cnotmatch '^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$' -or
        $HeadRepository -cnotmatch '^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$') {
        throw 'Workflow and head repositories must be owner/name identifiers.'
    }
    if ([string]::IsNullOrWhiteSpace($HeadBranch) -or $HeadBranch -cmatch '[\x00-\x1F]') {
        throw 'Workflow head branch is missing or contains control characters.'
    }
    if ($RunId -le 0 -or $RunAttempt -le 0) {
        throw 'Workflow run and attempt identities must be positive integers.'
    }
    if ($HeadSha -cnotmatch '^[0-9a-f]{40}([0-9a-f]{24})?$') {
        throw 'Workflow head SHA must be a full Git object ID.'
    }
}

function Read-PublicApiArtifact {
    # Validates the complete producer/publisher exchange before any GitHub write. The publisher
    # must not infer repository, PR or commit identity from user-controlled report content.
    [CmdletBinding()]
    [OutputType([hashtable])]
    param(
        [Parameter(Mandatory)][string] $Path,
        [Parameter(Mandatory)][string] $Repository,
        [Parameter(Mandatory)][long] $PullRequest,
        [Parameter(Mandatory)][long] $RunId,
        [Parameter(Mandatory)][long] $RunAttempt,
        [Parameter(Mandatory)][string] $HeadSha
    )

    $file = Get-Item -LiteralPath $Path -ErrorAction Stop
    if ($file.Length -gt $script:MaximumArtifactBytes) {
        throw "Public API artifact exceeds the $($script:MaximumArtifactBytes) byte limit."
    }

    $artifact = Get-Content -LiteralPath $Path -Raw | ConvertFrom-Json -AsHashtable -NoEnumerate
    if ($artifact -isnot [hashtable]) {
        throw 'Public API artifact must contain one JSON object.'
    }
    if ((Get-PublicApiJsonProperty $artifact 'schema_version') -isnot [long] -or
        $artifact.schema_version -ne 1) {
        throw 'Public API artifact has an unsupported schema_version.'
    }
    $artifactRepository = Get-PublicApiJsonProperty $artifact 'repository'
    if ($artifactRepository -isnot [string] -or $artifactRepository -cne $Repository) {
        throw 'Public API artifact repository does not match the workflow repository.'
    }
    foreach ($field in @(
            @{ Name = 'pull_request'; Expected = $PullRequest }
            @{ Name = 'run_id'; Expected = $RunId }
            @{ Name = 'run_attempt'; Expected = $RunAttempt }
        )) {
        $value = Get-PublicApiJsonProperty $artifact $field.Name
        if ($value -isnot [long] -and $value -isnot [int]) {
            throw "Public API artifact field '$($field.Name)' must be an integer."
        }
        if ([long]$value -ne [long]$field.Expected) {
            throw "Public API artifact field '$($field.Name)' does not match the workflow event."
        }
    }
    foreach ($field in @('head_sha', 'base_sha', 'merge_base_sha')) {
        $sha = Get-PublicApiJsonProperty $artifact $field
        if ($sha -isnot [string] -or $sha -notmatch '^[0-9a-f]{40}([0-9a-f]{24})?$') {
            throw "Public API artifact field '$field' must be a full Git object ID."
        }
    }
    if ($artifact.head_sha -cne $HeadSha) {
        throw 'Public API artifact head_sha does not match the completed workflow run.'
    }

    $packageValue = Get-PublicApiJsonProperty $artifact 'packages'
    if ($packageValue -isnot [array]) {
        throw "Public API artifact field 'packages' must be an array."
    }

    $names = [System.Collections.Generic.HashSet[string]]::new([StringComparer]::Ordinal)
    $packages = @(
        foreach ($package in $packageValue) {
            if ($package -isnot [hashtable]) {
                throw 'Every public API package report must be a JSON object.'
            }
            $name = Get-PublicApiJsonProperty $package 'name'
            $status = Get-PublicApiJsonProperty $package 'status'
            $output = Get-PublicApiJsonProperty $package 'output'
            if ($name -isnot [string] -or $name -notmatch '^[A-Za-z0-9_-]+$') {
                throw 'Every public API package report must have a valid Cargo package name.'
            }
            if (-not $names.Add($name)) {
                throw "Public API artifact repeats package '$name'."
            }
            if ($status -isnot [string] -or $status -cnotin @('changed', 'unchanged', 'error')) {
                throw "Public API package '$name' has an unsupported status."
            }
            if ($output -isnot [string]) {
                throw "Public API package '$name' output must be text."
            }
            Assert-PublicApiText -Text $output -Name "packages[$name].output"
            $outputBytes = [Text.Encoding]::UTF8.GetByteCount($output)
            if ($outputBytes -gt $script:MaximumPackageOutputBytes) {
                throw "Public API package '$name' output exceeds the $($script:MaximumPackageOutputBytes) byte limit."
            }
            if ($status -eq 'changed' -and [string]::IsNullOrWhiteSpace($output)) {
                throw "Public API package '$name' is changed but has no diff output."
            }
            @{
                name = $name
                status = $status
                output = $output
            }
        }
    )

    return @{
        schema_version = $artifact.schema_version
        repository = $artifact.repository
        pull_request = [long]$artifact.pull_request
        head_sha = $artifact.head_sha
        base_sha = $artifact.base_sha
        merge_base_sha = $artifact.merge_base_sha
        run_id = [long]$artifact.run_id
        run_attempt = [long]$artifact.run_attempt
        packages = $packages
    }
}

function Format-PublicApiCodeFence {
    # A fence longer than every run of backticks in tool output keeps arbitrary Rust tokens
    # from terminating the Markdown code block.
    [CmdletBinding()]
    [OutputType([string])]
    param([Parameter(Mandatory)][AllowEmptyString()][string] $Text)

    $longest = 0
    foreach ($match in [regex]::Matches($Text, '`+')) {
        $longest = [Math]::Max($longest, $match.Length)
    }
    return ('`' * [Math]::Max(3, $longest + 1))
}

function Get-PublicApiCommentHeader {
    # Every report state uses one provenance header so marker placement, commit attribution and
    # rerun links cannot drift between complete, compact and failure comments.
    [CmdletBinding()]
    [OutputType([string[]])]
    param(
        [Parameter(Mandatory)][string] $Repository,
        [Parameter(Mandatory)][string] $HeadSha,
        [Parameter(Mandatory)][long] $RunId,
        [Parameter(Mandatory)][long] $RunAttempt,
        [AllowEmptyString()][string] $MergeBaseSha = ''
    )

    $commitUrl = "https://github.com/$Repository/commit/$HeadSha"
    $runUrl = "https://github.com/$Repository/actions/runs/$RunId"
    if ($RunAttempt -gt 1) {
        $runUrl += "/attempts/$RunAttempt"
    }
    $lines = @(
        $script:PublicApiCommentMarker
        "<!-- folo-public-api-diff-run:v1 run_id=$RunId run_attempt=$RunAttempt -->"
        '## Public API diff'
        ''
        "Generated for commit [``$($HeadSha.Substring(0, 12))``]($commitUrl) " +
            "by [Public API diff]($runUrl)."
    )
    if (-not [string]::IsNullOrWhiteSpace($MergeBaseSha)) {
        $lines += "Compared from merge base " +
            "[``$($MergeBaseSha.Substring(0, 12))``]" +
            "(https://github.com/$Repository/commit/$MergeBaseSha)."
    }
    $lines += '**Target: Linux.** Simplified output omits APIs not present on this target.'
    $lines += 'Simplified output omits blanket, auto-trait and auto-derived implementations.'
    return $lines
}

function ConvertTo-PublicApiComment {
    # Renders only validated structured fields. Tool output stays inside a dynamically sized
    # code fence, so report text cannot create comment headings, mentions or the ownership marker.
    [CmdletBinding()]
    [OutputType([string])]
    param(
        [Parameter(Mandatory)][hashtable] $Artifact,
        [Parameter(Mandatory)][long] $RunId,
        [Parameter(Mandatory)][long] $RunAttempt,
        [Parameter(Mandatory)][string] $Conclusion,
        [long] $MaximumBytes = $script:MaximumCommentBytes
    )

    $mergeBaseSha = if ($Artifact.ContainsKey('merge_base_sha')) {
        [string]$Artifact.merge_base_sha
    } else {
        ''
    }
    $lines = [System.Collections.Generic.List[string]]::new()
    foreach ($line in @(Get-PublicApiCommentHeader -Repository $Artifact.repository `
            -HeadSha $Artifact.head_sha -RunId $RunId -RunAttempt $RunAttempt `
            -MergeBaseSha $mergeBaseSha)) {
        $lines.Add($line)
    }

    $changed = @($Artifact.packages | Where-Object { $_.status -eq 'changed' })
    $errors = @($Artifact.packages | Where-Object { $_.status -eq 'error' })
    if ($changed.Count -eq 0 -and $errors.Count -eq 0) {
        $lines.Add('')
        $lines.Add('No public API changes. This result covers the simplified Linux comparison.')
    } else {
        foreach ($package in $changed) {
            $text = $package.output.Trim()
            $fence = Format-PublicApiCodeFence -Text $text
            $lines.Add('')
            $lines.Add("### ``$($package.name)``")
            $lines.Add('')
            $lines.Add($fence + 'diff')
            $lines.Add($text)
            $lines.Add($fence)
        }
        if ($errors.Count -gt 0) {
            $lines.Add('')
            $lines.Add('API diff generation was incomplete for the following packages. See the workflow run for diagnostics:')
            foreach ($package in $errors) {
                $lines.Add("- ``$($package.name)``")
            }
        }
    }
    if ($Conclusion -cne 'success') {
        $lines.Add('')
        $lines.Add(
            "The producer workflow concluded with ``$Conclusion``. " +
            'This report may be incomplete and is not authoritative.')
    }

    $body = $lines -join "`n"
    if ([Text.Encoding]::UTF8.GetByteCount($body) -le $MaximumBytes) {
        return $body
    }

    # Counts avoid enumerating arbitrary package names, so this compact fallback remains small
    # regardless of how many valid package records the accepted artifact contains.
    $fallback = @(Get-PublicApiCommentHeader -Repository $Artifact.repository `
            -HeadSha $Artifact.head_sha -RunId $RunId -RunAttempt $RunAttempt `
            -MergeBaseSha $mergeBaseSha)
    $fallback += @(
        ''
        "The complete diff exceeds the GitHub comment size limit. View the workflow artifact. " +
            "Changed packages: $($changed.Count). Incomplete packages: $($errors.Count)."
    )
    if ($Conclusion -cne 'success') {
        $fallback += ''
        $fallback += "The producer workflow concluded with ``$Conclusion``; this report is not authoritative."
    }
    return $fallback -join "`n"
}

function ConvertTo-PublicApiFailureComment {
    # The trusted publisher retains a visible explanation when no valid producer artifact
    # exists. Identity here comes only from validated workflow inputs, never from a report body.
    [CmdletBinding()]
    [OutputType([string])]
    param(
        [Parameter(Mandatory)][string] $Repository,
        [Parameter(Mandatory)][long] $RunId,
        [Parameter(Mandatory)][long] $RunAttempt,
        [Parameter(Mandatory)][string] $HeadSha,
        [Parameter(Mandatory)][string] $Detail
    )

    $lines = @(Get-PublicApiCommentHeader -Repository $Repository `
            -HeadSha $HeadSha -RunId $RunId -RunAttempt $RunAttempt)
    $lines += @(
        ''
        "Public API diff generation did not complete. $Detail See the workflow run for diagnostics."
    )
    return $lines -join "`n"
}

function Invoke-PublicApiGitHubJson {
    # Runs one GitHub request with complete JSON transport. Writes are deliberately not retried:
    # callers reconcile an ambiguous outcome before deciding that it failed.
    [CmdletBinding()]
    [OutputType([object])]
    param(
        [Parameter(Mandatory)][string] $Endpoint,
        [ValidateSet('GET', 'POST', 'PATCH')][string] $Method = 'GET',
        [hashtable] $Body
    )

    if ($Method -ceq 'GET') {
        $response = Invoke-GitHubApiRead -Endpoint $Endpoint
        if ([string]::IsNullOrWhiteSpace($response.Body)) { return $null }
        return ,(ConvertFrom-Json -InputObject $response.Body -AsHashtable -NoEnumerate)
    }
    $arguments = @('api', $Endpoint, '--method', $Method)
    $inputJson = if ($null -ne $Body) {
        $Body | ConvertTo-Json -Depth 20 -Compress
    } else {
        $null
    }
    $invoke = {
        $previousNativeErrorPreference = $PSNativeCommandUseErrorActionPreference
        try {
            $PSNativeCommandUseErrorActionPreference = $false
            $output = @(if ($null -ne $inputJson) {
                    $inputJson | & gh @arguments --input - 2>&1
                } else {
                    & gh @arguments 2>&1
                })
            $exitCode = $LASTEXITCODE
        } finally {
            $PSNativeCommandUseErrorActionPreference = $previousNativeErrorPreference
        }
        if ($exitCode -ne 0) {
            $text = $output -join "`n"
            $failure = [InvalidOperationException]::new(
                "GitHub API request failed (exit $exitCode): $($arguments -join ' '): $text")
            Add-RetryAfterRequirement -Exception $failure -Text $text
            throw $failure
        }
        return ($output | Where-Object { $_ -isnot [Management.Automation.ErrorRecord] }) -join "`n"
    }
    $text = & $invoke
    if ([string]::IsNullOrWhiteSpace($text)) { return $null }
    $decoded = ConvertFrom-Json -InputObject $text -AsHashtable -NoEnumerate
    return ,$decoded
}

function Get-PublicApiGitHubCollection {
    # Reads one bounded page per request, following GitHub's Link header without parsing
    # the special delimiter stream produced by `gh --paginate --slurp`.
    [CmdletBinding()]
    [OutputType([object[]])]
    param(
        [Parameter(Mandatory)][string] $Endpoint,
        [hashtable] $Field = @{},
        [string] $ItemProperty
    )

    $items = [Collections.Generic.List[object]]::new()
    $page = 1
    while ($page -le 100) {
        $fields = @{}
        foreach ($name in $Field.Keys) { $fields[$name] = $Field[$name] }
        $fields.per_page = 100
        $fields.page = $page
        $response = Invoke-GitHubApiRead -Endpoint $Endpoint -Field $fields
        $pageValue = $response.Body | ConvertFrom-Json -AsHashtable -NoEnumerate
        $pageItems = @(
            if ([string]::IsNullOrEmpty($ItemProperty)) {
                if ($pageValue -isnot [array]) {
                    throw "GitHub collection endpoint '$Endpoint' did not return an array."
                }
                $pageValue
            } else {
                if ($pageValue -isnot [hashtable] -or
                    -not $pageValue.ContainsKey($ItemProperty) -or
                    $pageValue[$ItemProperty] -isnot [array]) {
                    throw "GitHub collection endpoint '$Endpoint' did not return array '$ItemProperty'."
                }
                $pageValue[$ItemProperty]
            }
        )
        foreach ($item in $pageItems) { $items.Add($item) }
        $hasNext = $response.Headers -match '(?i)rel="next"'
        if (-not $hasNext) { break }
        $page++
    }
    if ($page -gt 100) { throw "GitHub collection '$Endpoint' exceeded its pagination bound." }
    return $items.ToArray()
}

function Invoke-PublicApiBoundedGitHubDownload {
    # Replays only the idempotent binary GET. A failed attempt removes its partial destination
    # before the next transfer begins.
    [CmdletBinding()]
    param(
        [Parameter(Mandatory)][string] $Endpoint,
        [Parameter(Mandatory)][string] $Path,
        [Parameter(Mandatory)][long] $MaximumBytes
    )

    $request = @{
        Endpoint = $Endpoint
        Path = $Path
        MaximumBytes = $MaximumBytes
    }
    return Invoke-WithRetry -Attempt 4 -DelaySeconds 3 -BackoffMultiplier 2 `
        -MaxDelaySeconds 30 `
        -RetryOn {
            param($failure)
            $status = $failure.Exception.Data['HttpStatusCode']
            if ($null -ne $status -and
                ($status -eq 408 -or $status -eq 429 -or $status -ge 500 -or
                    ($status -eq 403 -and $failure.Exception.Data['RetryAfterRequired']))) {
                return $true
            }
            return Test-TransientException $failure.Exception
        } `
        -Action { Invoke-PublicApiBoundedGitHubDownloadOnce @request }
}

function Open-PublicApiGitHubResponse {
    # Performs the authenticated GitHub request and follows one storage redirect without
    # forwarding authorization to the redirected host.
    [CmdletBinding()]
    param(
        [Parameter(Mandatory)][string] $Endpoint,
        [string] $ApiUrl = $env:GITHUB_API_URL,
        [string] $GitHubToken = $env:GH_TOKEN
    )

    if ([string]::IsNullOrWhiteSpace($ApiUrl) -or
        [string]::IsNullOrWhiteSpace($GitHubToken)) {
        throw 'GitHub API URL and token are required for artifact download.'
    }
    $handler = [Net.Http.HttpClientHandler]::new()
    $handler.AllowAutoRedirect = $false
    $client = [Net.Http.HttpClient]::new($handler)
    $client.Timeout = $script:PublicApiTransferTimeout
    $request = $null
    $response = $null
    try {
        $request = [Net.Http.HttpRequestMessage]::new(
            [Net.Http.HttpMethod]::Get, "$($ApiUrl.TrimEnd('/'))/$Endpoint")
        $request.Headers.Authorization = [Net.Http.Headers.AuthenticationHeaderValue]::new(
            'Bearer', $GitHubToken)
        $request.Headers.Accept.ParseAdd('application/vnd.github+json')
        $request.Headers.Add('X-GitHub-Api-Version', '2022-11-28')
        $request.Headers.UserAgent.ParseAdd('folo-public-api-publisher')
        $response = $client.SendAsync(
            $request, [Net.Http.HttpCompletionOption]::ResponseHeadersRead).
            GetAwaiter().GetResult()
        if ([int]$response.StatusCode -ge 300 -and [int]$response.StatusCode -lt 400) {
            $location = $response.Headers.Location
            if ($null -eq $location) {
                throw 'GitHub artifact response omitted its redirect location.'
            }
            $response.Dispose()
            $request.Dispose()
            $location = if ($location.IsAbsoluteUri) {
                $location
            } else {
                [uri]::new([uri]"$($ApiUrl.TrimEnd('/'))/", $location)
            }
            if ($location.Scheme -notin @('https')) {
                throw 'GitHub artifact redirect must use HTTPS.'
            }
            $request = [Net.Http.HttpRequestMessage]::new([Net.Http.HttpMethod]::Get, $location)
            $request.Headers.UserAgent.ParseAdd('folo-public-api-publisher')
            $response = $client.SendAsync(
                $request, [Net.Http.HttpCompletionOption]::ResponseHeadersRead).
                GetAwaiter().GetResult()
        }
        return [pscustomobject]@{
            Client = $client
            Request = $request
            Response = $response
        }
    } catch {
        if ($null -ne $response) { $response.Dispose() }
        if ($null -ne $request) { $request.Dispose() }
        $client.Dispose()
        throw
    }
}

function Invoke-PublicApiBoundedGitHubDownloadOnce {
    # Downloads GitHub binary output without a shell redirection layer. The stream copier enforces
    # the byte cap even when response metadata is absent or inaccurate, and kills a transfer that
    # crosses the trusted publisher's input budget.
    [CmdletBinding()]
    param(
        [Parameter(Mandatory)][string] $Endpoint,
        [Parameter(Mandatory)][string] $Path,
        [Parameter(Mandatory)][long] $MaximumBytes
    )

    $written = 0L
    $completed = $false
    $opened = $null
    $cancellation = $null
    try {
        $opened = Open-PublicApiGitHubResponse -Endpoint $Endpoint
        $status = [int]$opened.Response.StatusCode
        if ($status -lt 200 -or $status -ge 300) {
            $detail = "HTTP/$($opened.Response.Version) $status $($opened.Response.ReasonPhrase)"
            if ($opened.Response.Headers.RetryAfter) {
                $retryAfter = $opened.Response.Headers.RetryAfter
                $value = if ($retryAfter.Delta) {
                    [int]$retryAfter.Delta.TotalSeconds
                } else {
                    $retryAfter.Date
                }
                $detail += "`nRetry-After: $value"
            }
            if ($opened.Response.Headers.Contains('X-RateLimit-Remaining')) {
                $remaining = @(
                    $opened.Response.Headers.GetValues('X-RateLimit-Remaining')
                ) -join ', '
                $detail += "`nX-RateLimit-Remaining: $remaining"
            }
            $failure = [InvalidOperationException]::new(
                "GitHub artifact download failed: $detail")
            $failure.Data['HttpStatusCode'] = $status
            Add-RetryAfterRequirement -Exception $failure -Text $detail
            throw $failure
        }
        $cancellation = [Threading.CancellationTokenSource]::new(
            $script:PublicApiTransferTimeout)
        $inputStream = $null
        $outputStream = $null
        try {
            $inputStream = $opened.Response.Content.ReadAsStreamAsync(
                $cancellation.Token).GetAwaiter().GetResult()
            $outputStream = [IO.File]::Open(
                $Path, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write)
            $buffer = [byte[]]::new(65536)
            while (($read = $inputStream.ReadAsync(
                        $buffer, 0, $buffer.Length, $cancellation.Token).
                    GetAwaiter().GetResult()) -gt 0) {
                $written += $read
                if ($written -gt $MaximumBytes) {
                    throw "GitHub artifact download exceeded the $MaximumBytes byte limit."
                }
                $null = $outputStream.WriteAsync(
                    $buffer, 0, $read).GetAwaiter().GetResult()
            }
        } catch [OperationCanceledException] {
            throw [TimeoutException]::new(
                "GitHub artifact response body timed out after $($script:PublicApiTransferTimeout.TotalSeconds) seconds.",
                $_.Exception)
        } finally {
            if ($null -ne $outputStream) { $outputStream.Dispose() }
            if ($null -ne $inputStream) { $inputStream.Dispose() }
        }
        $completed = $true
    } finally {
        if ($null -ne $opened) {
            $opened.Response.Dispose()
            if ($null -ne $opened.Request) { $opened.Request.Dispose() }
            if ($null -ne $opened.Client) { $opened.Client.Dispose() }
        }
        if ($null -ne $cancellation) { $cancellation.Dispose() }
        if (-not $completed) { Remove-Item -LiteralPath $Path -Force -ErrorAction SilentlyContinue }
    }
    return $written
}

function Expand-PublicApiArtifact {
    # Validates the ZIP central directory and expanded entry size before extraction. The publisher
    # never extracts arbitrary names and never accepts additional archive contents alongside its
    # expected JSON report.
    [CmdletBinding()]
    param(
        [Parameter(Mandatory)][string] $ArchivePath,
        [Parameter(Mandatory)][string] $OutputPath,
        [long] $MaximumBytes = $script:MaximumArtifactBytes
    )

    $archiveStream = [IO.File]::OpenRead($ArchivePath)
    $temporaryOutput = "$OutputPath.$([guid]::NewGuid().ToString('n')).tmp"
    $completed = $false
    try {
        $archive = [IO.Compression.ZipArchive]::new(
            $archiveStream, [IO.Compression.ZipArchiveMode]::Read, $false)
        try {
            $entries = @($archive.Entries)
            if ($entries.Count -ne 1 -or $entries[0].FullName -cne 'public-api-diff.json') {
                throw 'Public API artifact archive must contain only public-api-diff.json.'
            }
            $entry = $entries[0]
            if ($entry.Length -lt 0 -or $entry.Length -gt $MaximumBytes) {
                throw "Public API artifact entry exceeds the $MaximumBytes byte limit."
            }

            $directory = [IO.Path]::GetDirectoryName($OutputPath)
            if (-not (Test-Path -LiteralPath $directory -PathType Container)) {
                $null = New-Item -ItemType Directory -Path $directory -Force
            }
            if (Test-Path -LiteralPath $OutputPath -PathType Leaf) {
                Remove-Item -LiteralPath $OutputPath -Force
            }

            $entryStream = $entry.Open()
            $outputStream = [IO.File]::Open(
                $temporaryOutput, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write)
            try {
                $buffer = [byte[]]::new(65536)
                $written = 0L
                while (($read = $entryStream.Read($buffer, 0, $buffer.Length)) -gt 0) {
                    $written += $read
                    if ($written -gt $MaximumBytes) {
                        throw "Public API artifact expanded beyond the $MaximumBytes byte limit."
                    }
                    $outputStream.Write($buffer, 0, $read)
                }
                if ($written -ne $entry.Length) {
                    throw 'Public API artifact expanded size did not match its ZIP entry.'
                }
            } finally {
                $outputStream.Dispose()
                $entryStream.Dispose()
            }
            Move-Item -LiteralPath $temporaryOutput -Destination $OutputPath
            $completed = $true
        } finally {
            $archive.Dispose()
        }
    } finally {
        $archiveStream.Dispose()
        if (-not $completed) {
            Remove-Item -LiteralPath $temporaryOutput -Force -ErrorAction SilentlyContinue
        }
    }
}

function Get-PublicApiArtifact {
    # Resolves one exact run artifact, enforces archive metadata and byte limits, verifies the
    # publisher-supplied digest when available, and atomically stages only the expected JSON.
    [CmdletBinding()]
    [OutputType([string])]
    param(
        [Parameter(Mandatory)][string] $Repository,
        [Parameter(Mandatory)][long] $RunId,
        [Parameter(Mandatory)][long] $RunAttempt,
        [Parameter(Mandatory)][string] $ArtifactName,
        [Parameter(Mandatory)][string] $OutputPath
    )

    if ($Repository -cnotmatch '^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$' -or
        $RunId -le 0 -or $RunAttempt -le 0) {
        throw 'Public API artifact lookup has invalid workflow identity.'
    }
    if ($ArtifactName -cnotmatch '^[A-Za-z0-9_.-]+$') {
        throw 'Public API artifact name contains unsupported characters.'
    }
    $expectedArtifactName = "public-api-diff-$RunId-$RunAttempt"
    if ($ArtifactName -cne $expectedArtifactName) {
        throw "Public API artifact name must be '$expectedArtifactName'."
    }
    $directory = [IO.Path]::GetDirectoryName($OutputPath)
    if (-not (Test-Path -LiteralPath $directory -PathType Container)) {
        $null = New-Item -ItemType Directory -Path $directory -Force
    }
    Remove-Item -LiteralPath $OutputPath -Force -ErrorAction SilentlyContinue

    $artifacts = @(Get-PublicApiGitHubCollection `
            -Endpoint "repos/$Repository/actions/runs/$RunId/artifacts" `
            -ItemProperty artifacts |
        Where-Object { $_.name -is [string] -and $_.name -ceq $ArtifactName })
    if ($artifacts.Count -ne 1) {
        throw "Expected one '$ArtifactName' artifact on run $RunId; found $($artifacts.Count)."
    }
    $artifact = $artifacts[0]
    if ($artifact -isnot [hashtable] -or
        -not $artifact.ContainsKey('id') -or
        ($artifact.id -isnot [long] -and $artifact.id -isnot [int]) -or
        [long]$artifact.id -le 0) {
        throw 'Public API artifact has an invalid ID.'
    }
    if ($artifact.ContainsKey('expired') -and $artifact.expired -is [bool] -and $artifact.expired) {
        throw 'Public API artifact has expired.'
    }
    if (-not $artifact.ContainsKey('size_in_bytes') -or
        ($artifact.size_in_bytes -isnot [long] -and $artifact.size_in_bytes -isnot [int]) -or
        [long]$artifact.size_in_bytes -le 0 -or
        [long]$artifact.size_in_bytes -gt $script:MaximumArtifactArchiveBytes) {
        throw 'Public API artifact metadata exceeds the trusted archive byte budget.'
    }

    $archivePath = Join-Path $directory "public-api-artifact-$([guid]::NewGuid().ToString('n')).zip"
    try {
        $null = Invoke-PublicApiBoundedGitHubDownload `
            -Endpoint "repos/$Repository/actions/artifacts/$($artifact.id)/zip" `
            -Path $archivePath -MaximumBytes $script:MaximumArtifactArchiveBytes

        if ($artifact.ContainsKey('digest') -and $artifact.digest -is [string]) {
            $expectedDigest = $artifact.digest
            if ($expectedDigest -cnotmatch '^sha256:[0-9a-f]{64}$') {
                throw 'Public API artifact has an unsupported digest format.'
            }
            $actualDigest = 'sha256:' + (Get-FileHash $archivePath -Algorithm SHA256).Hash.ToLowerInvariant()
            if ($actualDigest -cne $expectedDigest) {
                throw 'Public API artifact digest did not match GitHub metadata.'
            }
        }
        Expand-PublicApiArtifact -ArchivePath $archivePath -OutputPath $OutputPath
    } finally {
        Remove-Item -LiteralPath $archivePath -Force -ErrorAction SilentlyContinue
    }
    return $OutputPath
}

function Resolve-PublicApiPullRequest {
    # workflow_run may omit pull_requests for fork heads. Resolve the unique open PR from
    # the event's head repository/branch and require its live head SHA, rather than trusting
    # either the branch name or report content to identify the publication sink.
    [CmdletBinding()]
    [OutputType([long])]
    param(
        [Parameter(Mandatory)][string] $Repository,
        [Parameter(Mandatory)][string] $HeadRepository,
        [Parameter(Mandatory)][string] $HeadBranch,
        [Parameter(Mandatory)][string] $HeadSha
    )

    if ($Repository -cnotmatch '^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$' -or
        $HeadRepository -cnotmatch '^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$') {
        throw 'Workflow and head repositories must be owner/name identifiers.'
    }
    if ([string]::IsNullOrWhiteSpace($HeadBranch) -or $HeadBranch -cmatch '[\x00-\x1F]') {
        throw 'Workflow head branch is missing or contains control characters.'
    }
    if ($HeadSha -cnotmatch '^[0-9a-f]{40}([0-9a-f]{24})?$') {
        throw 'Workflow head SHA must be a full Git object ID.'
    }

    $headOwner = $HeadRepository.Split('/', 2)[0]
    $pullMatches = @(
        foreach ($pull in @(Get-PublicApiGitHubCollection -Endpoint "repos/$Repository/pulls" `
            -Field @{ state = 'open'; head = "$headOwner`:$HeadBranch" })) {
            if ($pull.state -ceq 'open' -and
                $pull.head -is [hashtable] -and
                $pull.head.sha -ceq $HeadSha -and
                $pull.head.repo -is [hashtable] -and
                $pull.head.repo.full_name -ceq $HeadRepository) {
                $pull
            }
        }
    )
    if ($pullMatches.Count -ne 1) {
        throw "Expected one open pull request for $HeadRepository@$HeadSha; found $($pullMatches.Count)."
    }
    return [long]$pullMatches[0].number
}

function Assert-PublicApiLiveHead {
    # A completed run can become stale while its publisher waits. Compare the effective merge
    # base, not the base tip, so unrelated target-branch commits do not invalidate this diff.
    [CmdletBinding()]
    [OutputType([hashtable])]
    param(
        [Parameter(Mandatory)][string] $Repository,
        [Parameter(Mandatory)][long] $PullRequest,
        [Parameter(Mandatory)][string] $HeadSha,
        [Parameter(Mandatory)][AllowEmptyString()][string] $MergeBaseSha
    )

    $pull = Invoke-PublicApiGitHubJson "repos/$Repository/pulls/$PullRequest"
    if ($pull -isnot [hashtable] -or
        $pull.state -isnot [string] -or
        $pull.state -cne 'open' -or
        $pull.head -isnot [hashtable] -or
        $pull.head.sha -isnot [string] -or
        $pull.head.sha -cne $HeadSha) {
        throw "Pull request $Repository#$PullRequest is no longer open at workflow head $HeadSha."
    }
    if (-not [string]::IsNullOrWhiteSpace($MergeBaseSha)) {
        $liveBaseSha = if ($pull.base -is [hashtable]) { $pull.base.sha } else { $null }
        if ($liveBaseSha -isnot [string] -or
            $liveBaseSha -notmatch '^[0-9a-f]{40}([0-9a-f]{24})?$') {
            throw "Pull request $Repository#$PullRequest has no valid live base SHA."
        }
        $comparison = Invoke-PublicApiGitHubJson `
            "repos/$Repository/compare/$liveBaseSha...$HeadSha"
        $liveMergeBaseSha = if ($comparison -is [hashtable] -and
            $comparison.merge_base_commit -is [hashtable]) {
            $comparison.merge_base_commit.sha
        } else {
            $null
        }
        if ($liveMergeBaseSha -isnot [string] -or $liveMergeBaseSha -cne $MergeBaseSha) {
            throw "Pull request $Repository#$PullRequest has changed merge base since " +
                "workflow comparison $MergeBaseSha."
        }
    }
    return $pull
}

function Get-PublicApiCommentRunIdentity {
    # A publisher-owned hidden record identifies the completed producer run independently of
    # presentation text. Legacy comments retain link parsing until they are replaced.
    [CmdletBinding()]
    [OutputType([hashtable])]
    param([Parameter(Mandatory)][hashtable] $Comment)

    if ($Comment.body -isnot [string]) { return $null }
    $lines = @($Comment.body -split "`r?`n", 10)
    if ($lines.Count -eq 0 -or $lines[0] -cne $script:PublicApiCommentMarker) {
        return $null
    }

    $identityPattern = '^<!-- folo-public-api-diff-run:v1 run_id=(?<run>[1-9][0-9]*) ' +
        'run_attempt=(?<attempt>[1-9][0-9]*) -->$'
    $identityMatch = if ($lines.Count -gt 1) {
        [regex]::Match($lines[1], $identityPattern)
    } else {
        [regex]::Match('', $identityPattern)
    }
    if ($identityMatch.Success) {
        [long]$runId = 0
        [long]$runAttempt = 0
        if (-not [long]::TryParse($identityMatch.Groups['run'].Value, [ref]$runId) -or
            -not [long]::TryParse($identityMatch.Groups['attempt'].Value, [ref]$runAttempt)) {
            return $null
        }
        return @{ run_id = $runId; run_attempt = $runAttempt }
    }

    if ($lines.Count -lt 4 -or $lines[1] -cne '## Public API diff' -or $lines[2] -cne '' -or
        -not $lines[3].StartsWith('Generated for commit ', [StringComparison]::Ordinal)) {
        return $null
    }
    $pattern = '\[Public API diff\]\(https://github\.com/[^/]+/[^/]+/actions/runs/'
    $pattern += '(?<run>[1-9][0-9]*)(?:/attempts/(?<attempt>[1-9][0-9]*))?\)\.$'
    $match = [regex]::Match($lines[3], $pattern)
    if (-not $match.Success) { return $null }

    [long]$runId = 0
    [long]$runAttempt = 1
    if (-not [long]::TryParse($match.Groups['run'].Value, [ref]$runId) -or
        ($match.Groups['attempt'].Success -and
            -not [long]::TryParse($match.Groups['attempt'].Value, [ref]$runAttempt))) {
        return $null
    }
    return @{ run_id = $runId; run_attempt = $runAttempt }
}

function Test-PublicApiCommentIsNewer {
    # Workflow run IDs increase over time; attempts order reruns of one workflow execution.
    [CmdletBinding()]
    [OutputType([bool])]
    param(
        [Parameter(Mandatory)][hashtable] $Comment,
        [Parameter(Mandatory)][long] $RunId,
        [Parameter(Mandatory)][long] $RunAttempt
    )

    $identity = Get-PublicApiCommentRunIdentity -Comment $Comment
    return $null -ne $identity -and (
        $identity.run_id -gt $RunId -or
        ($identity.run_id -eq $RunId -and $identity.run_attempt -gt $RunAttempt)
    )
}

function Assert-PublicApiCurrentProducerRun {
    # Run attempts identify reruns of one ID, but GitHub can start distinct runs for the same
    # head after reopen or dispatch events. Resolve the latest eligible producer run as well
    # as its attempt so an older publication cannot overwrite a newer same-head report.

    [CmdletBinding()]
    [OutputType([hashtable])]
    param(
        [Parameter(Mandatory)][string] $Repository,
        [Parameter(Mandatory)][string] $HeadRepository,
        [Parameter(Mandatory)][string] $HeadBranch,
        [Parameter(Mandatory)][string] $HeadSha,
        [Parameter(Mandatory)][long] $RunId,
        [Parameter(Mandatory)][long] $RunAttempt
    )

    $runs = @(Get-PublicApiGitHubCollection `
            -Endpoint "repos/$Repository/actions/runs" `
            -ItemProperty workflow_runs `
            -Field @{
                event = 'pull_request'
                head_sha = $HeadSha
            })
    $eligible = @(
        $runs |
            Where-Object {
                $_.name -ceq 'Public API diff' -and
                $_.head_branch -ceq $HeadBranch -and
                $_.head_sha -ceq $HeadSha -and
                $_.head_repository -is [hashtable] -and
                $_.head_repository.full_name -ceq $HeadRepository
            } |
            Sort-Object @{ Expression = { [long]$_.id }; Descending = $true }
    )
    if ($eligible.Count -eq 0) {
        throw "Could not resolve a completed Public API diff run for $HeadSha."
    }
    $latest = $eligible[0]
    if ($latest.id -isnot [long] -and $latest.id -isnot [int] -or
        [long]$latest.id -ne $RunId) {
        throw "Producer run $RunId is no longer the latest eligible run for $HeadSha."
    }
    if ($latest.run_attempt -isnot [long] -and $latest.run_attempt -isnot [int] -or
        [long]$latest.run_attempt -ne $RunAttempt) {
        throw "Producer run $RunId is now at a newer attempt than $RunAttempt."
    }
    return $latest
}

function Test-PublicApiOwnedComment {
    # A marker alone can be copied by any PR participant. The trusted publisher owns only
    # comments written by GitHub Actions whose body begins with its versioned marker.
    [CmdletBinding()]
    [OutputType([bool])]
    param([Parameter(Mandatory)][hashtable] $Comment)

    return $Comment.body -is [string] -and
        $Comment.body.StartsWith($script:PublicApiCommentMarker, [StringComparison]::Ordinal) -and
        $Comment.user -is [hashtable] -and
        $Comment.user.login -ceq 'github-actions[bot]'
}

function Publish-PublicApiPullRequestComment {
    # Marker ownership makes the write idempotent without searching PR descriptions or history.
    # A duplicate marker is an ambiguous repository state, not permission to overwrite one copy.
    [CmdletBinding()]
    [OutputType([hashtable])]
    param(
        [Parameter(Mandatory)][string] $Repository,
        [Parameter(Mandatory)][long] $PullRequest,
        [Parameter(Mandatory)][string] $HeadSha,
        [Parameter(Mandatory)][AllowEmptyString()][string] $MergeBaseSha,
        [Parameter(Mandatory)][string] $HeadRepository,
        [Parameter(Mandatory)][string] $HeadBranch,
        [Parameter(Mandatory)][long] $RunId,
        [Parameter(Mandatory)][long] $RunAttempt,
        [Parameter(Mandatory)][string] $Body
    )

    # Use bytes for this stricter internal guard. UTF-8 non-ASCII content must remain below the
    # platform body's character-oriented limit instead of reaching it as unsafe UTF-8 bytes.
    if ([Text.Encoding]::UTF8.GetByteCount($Body) -gt 65536) {
        throw 'Public API comment exceeds the GitHub body limit.'
    }
    $null = Assert-PublicApiLiveHead -Repository $Repository -PullRequest $PullRequest `
        -HeadSha $HeadSha -MergeBaseSha $MergeBaseSha
    $endpoint = "repos/$Repository/issues/$PullRequest/comments"
    $comments = @(Get-PublicApiGitHubCollection $endpoint)
    $owned = @($comments | Where-Object { Test-PublicApiOwnedComment $_ })
    if ($owned.Count -gt 1) {
        throw "Pull request $Repository#$PullRequest has multiple public API diff marker comments."
    }

    $method = 'POST'
    $writeEndpoint = $endpoint
    if ($owned.Count -eq 1) {
        $existing = $owned[0]
        if (Test-PublicApiCommentIsNewer -Comment $existing -RunId $RunId -RunAttempt $RunAttempt) {
            return $existing
        }
        if ([string]::IsNullOrWhiteSpace($MergeBaseSha) -and
            $null -eq (Get-PublicApiCommentRunIdentity -Comment $existing)) {
            return $existing
        }
        if ($existing.body -ceq $Body) { return $existing }
        $method = 'PATCH'
        $writeEndpoint = "repos/$Repository/issues/comments/$($existing.id)"
    }

    # Revalidate immediately before mutation because a newer producer run can advance the PR
    # while this publisher reads the comment collection.
    $null = Assert-PublicApiLiveHead -Repository $Repository -PullRequest $PullRequest `
        -HeadSha $HeadSha -MergeBaseSha $MergeBaseSha
    $null = Assert-PublicApiCurrentProducerRun -Repository $Repository `
        -HeadRepository $HeadRepository -HeadBranch $HeadBranch -HeadSha $HeadSha `
        -RunId $RunId -RunAttempt $RunAttempt
    try {
        return Invoke-PublicApiGitHubJson -Endpoint $writeEndpoint -Method $method -Body @{ body = $Body }
    } catch {
        $writeFailure = $_
        # Reconcile a potentially committed but ambiguous request by reading the marker comment.
        try {
            $persisted = @(Get-PublicApiGitHubCollection $endpoint |
                Where-Object { Test-PublicApiOwnedComment $_ })
            if ($persisted.Count -eq 1 -and $persisted[0].body -ceq $Body) { return $persisted[0] }
        } catch {
            throw [InvalidOperationException]::new(
                "Could not reconcile public API comment write: $($_.Exception.Message)",
                $writeFailure.Exception)
        }
        throw $writeFailure
    }
}

function Publish-PublicApiComment {
    # Orchestrates artifact validation and marker-comment reconciliation. Invalid or absent
    # artifacts still produce a useful failure comment; contract violations then fail the
    # publisher job, while a producer workflow failure is already represented by that run.
    [CmdletBinding()]
    [OutputType([hashtable])]
    param(
        [Parameter(Mandatory)][string] $ArtifactPath,
        [Parameter(Mandatory)][string] $Repository,
        [Parameter(Mandatory)][string] $HeadRepository,
        [Parameter(Mandatory)][string] $HeadBranch,
        [Parameter(Mandatory)][long] $RunId,
        [Parameter(Mandatory)][long] $RunAttempt,
        [Parameter(Mandatory)][string] $HeadSha,
        [Parameter(Mandatory)][string] $Conclusion
    )

    Assert-PublicApiRunIdentity -Repository $Repository -HeadRepository $HeadRepository `
        -HeadBranch $HeadBranch -RunId $RunId -RunAttempt $RunAttempt -HeadSha $HeadSha
    $pullRequest = Resolve-PublicApiPullRequest -Repository $Repository `
        -HeadRepository $HeadRepository -HeadBranch $HeadBranch -HeadSha $HeadSha
    Assert-PublicApiEventIdentity -Repository $Repository -PullRequest $pullRequest `
        -RunId $RunId -RunAttempt $RunAttempt -HeadSha $HeadSha
    if ($Conclusion -cnotmatch '^[a-z_]+$') {
        throw 'Workflow conclusion must be a GitHub conclusion identifier.'
    }
    $contractFailure = $null
    $mergeBaseSha = ''
    if (-not (Test-Path -LiteralPath $ArtifactPath -PathType Leaf)) {
        if ($Conclusion -eq 'success') {
            $contractFailure = [InvalidOperationException]::new(
                'The successful Public API diff workflow completed, but its report is ' +
                'unavailable to the publisher.')
        }
        $body = ConvertTo-PublicApiFailureComment -Repository $Repository -RunId $RunId `
            -RunAttempt $RunAttempt -HeadSha $HeadSha `
            -Detail (
                'The publisher could not obtain the report. Check both the producer ' +
                'upload and publisher download steps.')
    } else {
        try {
            $artifact = Read-PublicApiArtifact -Path $ArtifactPath -Repository $Repository `
                -PullRequest $pullRequest -RunId $RunId -RunAttempt $RunAttempt -HeadSha $HeadSha
            $mergeBaseSha = $artifact.merge_base_sha
            $body = ConvertTo-PublicApiComment -Artifact $artifact -RunId $RunId `
                -RunAttempt $RunAttempt -Conclusion $Conclusion
        } catch {
            $mergeBaseSha = ''
            $contractFailure = $_.Exception
            $body = ConvertTo-PublicApiFailureComment -Repository $Repository -RunId $RunId `
                -RunAttempt $RunAttempt -HeadSha $HeadSha `
                -Detail 'The publisher obtained the report but rejected it during validation.'
        }
    }

    $comment = Publish-PublicApiPullRequestComment -Repository $Repository -PullRequest $pullRequest `
        -HeadSha $HeadSha -MergeBaseSha $mergeBaseSha `
        -HeadRepository $HeadRepository -HeadBranch $HeadBranch `
        -RunId $RunId -RunAttempt $RunAttempt -Body $body
    if ($null -ne $contractFailure) { throw $contractFailure }
    return $comment
}

Export-ModuleMember -Function @(
    'ConvertTo-PublicApiComment'
    'ConvertTo-PublicApiFailureComment'
    'Publish-PublicApiComment'
    'Read-PublicApiArtifact'
    'Get-PublicApiArtifact'
    'Publish-PublicApiPullRequestComment'
    'Resolve-PublicApiPullRequest'
)
