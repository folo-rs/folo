#Requires -Version 7.6

# The trusted public-API publisher workflow uses this module to validate an artifact produced
# by untrusted PR code and reconcile one marker-owned GitHub comment. PowerShell is appropriate
# at this boundary because the workflow must remain able to report a failed Rust/tool setup.
# Ref: ../../.github/workflows/design.md#public-api-diff-publication.
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true

$script:PublicApiCommentMarker = '<!-- folo-public-api-diff:v1 -->'
# These are internal input budgets, not limits advertised by cargo-public-api. The total cap
# permits several substantial package reports in one artifact while bounding downloaded JSON.
# The smaller per-package cap prevents one package from consuming the complete input budget.
$script:MaximumArtifactBytes = 8MB
$script:MaximumPackageOutputBytes = 2MB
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
    if ((Get-PublicApiJsonProperty $artifact 'repository') -cne $Repository) {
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
        [Parameter(Mandatory)][long] $RunAttempt
    )

    $commitUrl = "https://github.com/$Repository/commit/$HeadSha"
    $runUrl = "https://github.com/$Repository/actions/runs/$RunId"
    if ($RunAttempt -gt 1) {
        $runUrl += "/attempts/$RunAttempt"
    }
    return @(
        $script:PublicApiCommentMarker
        '## Public API diff'
        ''
        "Generated for commit [``$($HeadSha.Substring(0, 12))``]($commitUrl) " +
            "by [Public API diff]($runUrl)."
    )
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

    $lines = [System.Collections.Generic.List[string]]::new()
    foreach ($line in @(Get-PublicApiCommentHeader -Repository $Artifact.repository `
            -HeadSha $Artifact.head_sha -RunId $RunId -RunAttempt $RunAttempt)) {
        $lines.Add($line)
    }

    $changed = @($Artifact.packages | Where-Object { $_.status -eq 'changed' })
    $errors = @($Artifact.packages | Where-Object { $_.status -eq 'error' })
    if ($changed.Count -eq 0 -and $errors.Count -eq 0) {
        $lines.Add('')
        $lines.Add('No public API changes.')
    } else {
        foreach ($package in $changed) {
            $text = $package.output.Trim()
            $fence = Format-PublicApiCodeFence -Text $text
            $lines.Add('')
            $lines.Add("### ``$($package.name)``")
            $lines.Add('')
            $lines.Add($fence + 'text')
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
            -HeadSha $Artifact.head_sha -RunId $RunId -RunAttempt $RunAttempt)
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

    $arguments = @('api', $Endpoint, '--method', $Method)
    $inputJson = if ($null -ne $Body) {
        $Body | ConvertTo-Json -Depth 20 -Compress
    } else {
        $null
    }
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
        throw "GitHub API request failed (exit $exitCode): $($arguments -join ' '): $($output -join "`n")"
    }
    $text = ($output | Where-Object { $_ -isnot [Management.Automation.ErrorRecord] }) -join "`n"
    if ([string]::IsNullOrWhiteSpace($text)) { return $null }
    return ,($text | ConvertFrom-Json -AsHashtable -NoEnumerate)
}

function Get-PublicApiGitHubCollection {
    # gh owns pagination. `--slurp` preserves page boundaries, allowing this module to flatten
    # complete collections without a potentially non-progressing page loop.
    [CmdletBinding()]
    [OutputType([object[]])]
    param(
        [Parameter(Mandatory)][string] $Endpoint,
        [hashtable] $Field = @{}
    )

    $separator = if ($Endpoint.Contains('?')) { '&' } else { '?' }
    $arguments = @(
        'api'
        "$Endpoint${separator}per_page=100"
        '--method'
        'GET'
        '--paginate'
        '--slurp'
    )
    foreach ($name in @($Field.Keys | Sort-Object)) {
        $arguments += @('-f', "$name=$($Field[$name])")
    }
    $previousNativeErrorPreference = $PSNativeCommandUseErrorActionPreference
    try {
        $PSNativeCommandUseErrorActionPreference = $false
        $output = @(& gh @arguments 2>&1)
        $exitCode = $LASTEXITCODE
    } finally {
        $PSNativeCommandUseErrorActionPreference = $previousNativeErrorPreference
    }
    if ($exitCode -ne 0) {
        throw "GitHub collection read failed (exit $exitCode): $($output -join "`n")"
    }
    $text = ($output | Where-Object { $_ -isnot [Management.Automation.ErrorRecord] }) -join "`n"
    $pages = @($text | ConvertFrom-Json -AsHashtable -NoEnumerate)
    return @(
        foreach ($page in $pages) {
            if ($page -isnot [array]) {
                throw "GitHub collection endpoint '$Endpoint' returned a non-array page."
            }
            foreach ($item in $page) { $item }
        }
    )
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
    # The generated header precedes every artifact-controlled line, so its run link identifies
    # the trusted publisher execution even when the report body contains arbitrary tool output.
    [CmdletBinding()]
    [OutputType([hashtable])]
    param([Parameter(Mandatory)][hashtable] $Comment)

    if ($Comment.body -isnot [string]) { return $null }
    $lines = @($Comment.body -split "`r?`n", 5)
    if ($lines.Count -lt 4 -or
        $lines[0] -cne $script:PublicApiCommentMarker -or
        $lines[1] -cne '## Public API diff' -or
        $lines[2] -cne '') {
        return $null
    }

    if (-not $lines[3].StartsWith('Generated for commit ', [StringComparison]::Ordinal)) {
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
        -HeadSha $HeadSha -MergeBaseSha $mergeBaseSha -RunId $RunId -RunAttempt $RunAttempt -Body $body
    if ($null -ne $contractFailure) { throw $contractFailure }
    return $comment
}

Export-ModuleMember -Function @(
    'ConvertTo-PublicApiComment'
    'ConvertTo-PublicApiFailureComment'
    'Publish-PublicApiComment'
    'Read-PublicApiArtifact'
    'Publish-PublicApiPullRequestComment'
    'Resolve-PublicApiPullRequest'
)
