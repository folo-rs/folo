#Requires -Version 7.6

# The read-only PR workflow uses this module to select affected libraries and build the
# publisher's report. PowerShell can still report tool failures without compiling a helper.
# Ref: ../../.github/workflows/implementation.md#public-api-diff-publication.
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true

function Get-PublicApiDeltaConfig {
    # Delta's snapshots do not set its Git comparison ref; both inputs must use the same
    # merge base or an inherited trip wire can select the wrong packages for a stacked PR.
    [CmdletBinding()]
    param(
        [Parameter(Mandatory)][string] $Config,
        [Parameter(Mandatory)][string] $MergeBaseSha
    )

    if ($MergeBaseSha -cnotmatch '^[0-9a-f]{40}([0-9a-f]{24})?$') {
        throw 'Expected a full merge-base commit ID.'
    }
    $pattern = '(?m)^remote_branch\s*=\s*"[^"\r\n]*"\s*$'
    if ([regex]::Matches($Config, $pattern).Count -ne 1) {
        throw 'Delta configuration must contain exactly one remote_branch setting.'
    }
    return [regex]::Replace($Config, $pattern, "remote_branch = `"$MergeBaseSha`"")
}

function Get-PublicApiLibraryName {
    # Only published workspace libraries can appear in the report, regardless of target presence.
    [CmdletBinding()]
    [OutputType([string[]])]
    param(
        [Parameter(Mandatory)][hashtable] $Metadata
    )

    foreach ($package in @(Get-PublicApiWorkspaceLibraryPackage -Metadata $Metadata)) {
        if ($null -eq $package.publish -or $package.publish.Count -gt 0) {
            $package.name
        }
    }
}

function Get-PublicApiWorkspaceLibraryPackage {
    # Target presence is independent of publish policy so a visibility-policy change cannot
    # turn an existing library into a false one-sided API addition or removal.
    [CmdletBinding()]
    [OutputType([object[]])]
    param(
        [Parameter(Mandatory)][hashtable] $Metadata
    )

    $members = [Collections.Generic.HashSet[string]]::new([StringComparer]::Ordinal)
    foreach ($id in $Metadata.workspace_members) { $null = $members.Add($id) }
    foreach ($package in $Metadata.packages) {
        if ($members.Contains($package.id) -and
            @($package.targets | Where-Object {
                @($_.kind | Where-Object { $_ -in @('lib', 'rlib', 'dylib', 'cdylib', 'staticlib', 'proc-macro') }).Count -gt 0
            }).Count -gt 0) {
            $package
        }
    }
}

function Select-PublicApiPackage {
    # Public API scope includes publishable libraries on either side of the merge-base comparison.
    [CmdletBinding()]
    [OutputType([string[]])]
    param(
        [Parameter(Mandatory)][AllowEmptyCollection()][string[]] $Affected,
        [Parameter(Mandatory)][hashtable] $Metadata,
        [Parameter(Mandatory)][hashtable] $BaselineMetadata
    )

    $eligible = [Collections.Generic.HashSet[string]]::new([StringComparer]::Ordinal)
    foreach ($name in @(Get-PublicApiLibraryName -Metadata $Metadata) +
            @(Get-PublicApiLibraryName -Metadata $BaselineMetadata)) {
        $null = $eligible.Add($name)
    }

    $selected = [Collections.Generic.HashSet[string]]::new([StringComparer]::Ordinal)
    foreach ($name in $Affected) {
        if ($eligible.Contains($name) -and $selected.Add($name)) { $name }
    }
    $headLibraries = [Collections.Generic.HashSet[string]]::new(
        [string[]] @(
            Get-PublicApiWorkspaceLibraryPackage -Metadata $Metadata |
                ForEach-Object { $_.name }
        ), [StringComparer]::Ordinal)
    # cargo-delta can omit a deleted package before its removed-package wrapper sees the result.
    # A baseline publishable library missing from the head library set is itself proof that its
    # API changed, so include it even when delta did not report its name.
    foreach ($name in @(Get-PublicApiLibraryName -Metadata $BaselineMetadata)) {
        if (-not $headLibraries.Contains($name) -and $selected.Add($name)) { $name }
    }
}

function ConvertTo-PublicApiOneSidedDiff {
    # A library target present at only one revision is compared with an empty API on the other side.
    [CmdletBinding()]
    [OutputType([string])]
    param(
        [Parameter(Mandatory)][AllowEmptyString()][string] $ApiOutput,
        [Parameter(Mandatory)][ValidateSet('Added', 'Removed')][string] $Direction
    )

    $items = @($ApiOutput -split '\r?\n' | Where-Object { -not [string]::IsNullOrWhiteSpace($_) })
    if ($items.Count -eq 0) { $items = @('(none)') }
    else {
        $prefix = if ($Direction -eq 'Added') { '+' } else { '-' }
        $items = @($items | ForEach-Object { "$prefix$_" })
    }
    $addedItems = if ($Direction -eq 'Added') { $items } else { @('(none)') }
    $removedItems = if ($Direction -eq 'Removed') { $items } else { @('(none)') }
    return @(
        'Removed items from the public API'
        '================================='
        $removedItems
        ''
        'Changed items in the public API'
        '==============================='
        '(none)'
        ''
        'Added items to the public API'
        '============================='
        $addedItems
    ) -join "`n"
}

function ConvertTo-PublicApiPackageReport {
    # The pinned tool prints headings even for an empty diff. Require its complete empty
    # representation before declaring no change; unrecognized output is a visible failure.
    [CmdletBinding()]
    param(
        [Parameter(Mandatory)][string] $Name,
        [Parameter(Mandatory)][AllowEmptyString()][string] $Output,
        [Parameter(Mandatory)][int] $ExitCode,
        [AllowEmptyString()][string] $ErrorOutput = ''
    )

    $empty = '(?s)\A\s*Removed items from the public API\s*=+\s*\(none\)\s*' +
        'Changed items in the public API\s*=+\s*\(none\)\s*' +
        'Added items to the public API\s*=+\s*\(none\)\s*\z'
    $status = if ($ExitCode -ne 0) {
        'error'
    } elseif ($Output -match $empty) {
        'unchanged'
    } elseif ($Output -match '(?m)^[+-]') {
        'changed'
    } else {
        'error'
    }
    $text = if ($status -eq 'error') { "$Output`n$ErrorOutput".Trim() } else { $Output }
    # The trusted publisher rejects unsafe controls and enforces a per-package byte limit.
    if ($text -cmatch '[\x00-\x08\x0B\x0C\x0E-\x1F]') {
        $status = 'error'
        $text = 'Output contains unsupported control characters.'
    } elseif ([Text.Encoding]::UTF8.GetByteCount($text) -gt 2MB) {
        $status = 'error'
        $text = 'Output exceeds the 2 MiB per-package artifact limit.'
    }
    if ($status -eq 'error' -and [string]::IsNullOrWhiteSpace($text)) {
        $text = 'Public API diff generation failed or produced unrecognized output.'
    }
    return @{ name = $Name; status = $status; output = $text }
}

function Get-PublicApiReport {
    # The callback boundary keeps selection, classification and artifact shaping testable
    # without invoking Cargo or Git; all package failures are represented before failing the job.
    [CmdletBinding()]
    param(
        [Parameter(Mandatory)][string] $Repository,
        [Parameter(Mandatory)][long] $PullRequest,
        [Parameter(Mandatory)][string] $HeadSha,
        [Parameter(Mandatory)][string] $BaseSha,
        [Parameter(Mandatory)][string] $MergeBaseSha,
        [Parameter(Mandatory)][long] $RunId,
        [Parameter(Mandatory)][long] $RunAttempt,
        [Parameter(Mandatory)][AllowEmptyCollection()][string[]] $Package,
        [Parameter(Mandatory)][scriptblock] $Generate
    )

    $packages = @(
        foreach ($name in $Package) {
            try {
                $result = & $Generate $name
                ConvertTo-PublicApiPackageReport -Name $name -Output $result.Output `
                    -ExitCode $result.ExitCode -ErrorOutput $result.ErrorOutput
            } catch {
                ConvertTo-PublicApiPackageReport -Name $name -Output '' -ExitCode 1 `
                    -ErrorOutput $_.Exception.Message
            }
        }
    )
    return @{
        schema_version = 1
        repository = $Repository
        pull_request = $PullRequest
        head_sha = $HeadSha
        base_sha = $BaseSha
        merge_base_sha = $MergeBaseSha
        run_id = $RunId
        run_attempt = $RunAttempt
        packages = $packages
    }
}

function Compress-PublicApiReport {
    # The publisher accepts bounded JSON, but several individually valid package outputs can still
    # exceed the aggregate budget after serialization. Replace the largest outputs with explicit
    # package errors until the complete artifact fits, retaining every package name and status.
    [CmdletBinding()]
    [OutputType([hashtable])]
    param(
        [Parameter(Mandatory)][hashtable] $Report,
        [long] $MaximumBytes = 8MB
    )

    $json = $Report | ConvertTo-Json -Depth 20
    while ([Text.Encoding]::UTF8.GetByteCount($json) -gt $MaximumBytes) {
        $diagnostic = 'Output omitted because the aggregate public API report exceeds 8 MiB.'
        $candidate = @($Report.packages |
            Where-Object {
                [Text.Encoding]::UTF8.GetByteCount([string]$_.output) -gt
                    [Text.Encoding]::UTF8.GetByteCount($diagnostic)
            } |
            Sort-Object @{
                Expression = { [Text.Encoding]::UTF8.GetByteCount([string]$_.output) }
                Descending = $true
            } |
            Select-Object -First 1)
        if ($candidate.Count -eq 0) {
            throw "Public API report exceeds the $MaximumBytes byte publisher artifact limit."
        }
        $candidate[0].status = 'error'
        $candidate[0].output = $diagnostic
        $json = $Report | ConvertTo-Json -Depth 20
    }
    return $Report
}

Export-ModuleMember -Function Get-PublicApiDeltaConfig, Select-PublicApiPackage, `
    Get-PublicApiLibraryName, Get-PublicApiWorkspaceLibraryPackage, `
    ConvertTo-PublicApiOneSidedDiff, `
    ConvertTo-PublicApiPackageReport, Get-PublicApiReport, Compress-PublicApiReport
