#Requires -Version 7.6
#Requires -Modules @{ ModuleName = 'Pester'; ModuleVersion = '5.0' }

# Protects the producer/consumer workflow contract. Structural assertions catch a broken
# artifact handoff or trust boundary.
# Ref: ../../.github/workflows/implementation.md#public-api-diff-publication.
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true

BeforeAll {
    $root = Split-Path (Split-Path $PSScriptRoot -Parent) -Parent
    $script:producer = Get-Content -LiteralPath (Join-Path $root '.github/workflows/public-api-diff.yml') -Raw
    $script:publisher = Get-Content -LiteralPath (Join-Path $root '.github/workflows/public-api-diff-publish.yml') -Raw

    function Get-WorkflowStep {
        param(
            [Parameter(Mandatory)][string] $Workflow,
            [Parameter(Mandatory)][string] $Name
        )

        $match = [regex]::Match(
            $Workflow,
            "(?ms)^      - name: $([regex]::Escape($Name))\r?$\r?\n(?:(?!^      - name: ).)*")
        if (-not $match.Success) { throw "Workflow step '$Name' was not found." }
        return $match.Value
    }

    function Get-WorkflowRootBlock {
        param(
            [Parameter(Mandatory)][string] $Workflow,
            [Parameter(Mandatory)][string] $Name
        )

        $match = [regex]::Match(
            $Workflow,
            "(?ms)^$([regex]::Escape($Name)):\r?$\r?\n(?:(?!^[A-Za-z]).)*")
        if (-not $match.Success) { throw "Workflow root block '$Name' was not found." }
        return $match.Value
    }
}

Describe 'Public API workflow contract' {
    It 'connects the read-only producer name to the trusted publisher' {
        $name = [regex]::Match($producer, '(?m)^name: (?<name>[^\r\n]+)').Groups['name'].Value
        $name | Should -BeExactly 'Public API diff'
        $trigger = Get-WorkflowRootBlock -Workflow $producer -Name 'on'
        $permissions = Get-WorkflowRootBlock -Workflow $producer -Name 'permissions'
        $publisherTrigger = Get-WorkflowRootBlock -Workflow $publisher -Name 'on'
        $publisherTrigger | Should -Match ([regex]::Escape("- $name"))
        $trigger | Should -Match '(?m)^  pull_request:\r?$'
        $trigger | Should -Match '(?m)^    types: \[opened, synchronize, reopened, ready_for_review\]\r?$'
        $permissions | Should -Match '(?m)^  contents: read\r?$'
        $permissions | Should -Not -Match '(?m)^\s+[a-z-]+: write\r?$'
    }

    It 'checks out the frozen head with complete history and no persisted credentials' {
        $checkout = Get-WorkflowStep -Workflow $producer -Name 'Checkout frozen PR head'
        $checkout | Should -Match 'ref: \$\{\{ github\.event\.pull_request\.head\.sha \}\}'
        $checkout | Should -Match '(?m)^\s+fetch-depth: 0\r?$'
        $checkout | Should -Match '(?m)^\s+persist-credentials: false\r?$'
        $generate = Get-WorkflowStep -Workflow $producer -Name 'Generate public API report'
        $generate | Should -Match 'BASE_SHA: \$\{\{ github\.event\.pull_request\.base\.sha \}\}'
        $generate | Should -Match 'HEAD_SHA: \$\{\{ github\.event\.pull_request\.head\.sha \}\}'
    }

    It 'attempts to upload the exact report path after every producer outcome' {
        $artifact = 'public-api-diff-\$\{\{ github\.run_id \}\}-\$\{\{ github\.run_attempt \}\}'
        $generate = Get-WorkflowStep -Workflow $producer -Name 'Generate public API report'
        $upload = Get-WorkflowStep -Workflow $producer -Name 'Upload public API report'
        $download = Get-WorkflowStep -Workflow $publisher -Name 'Download producer artifact'
        $publish = Get-WorkflowStep -Workflow $publisher -Name 'Reconcile rolling PR comment'
        $upload | Should -Match "name: $artifact"
        $upload | Should -Match '(?m)^\s+if: always\(\)\r?$'
        $upload | Should -Match 'path: \$\{\{ runner\.temp \}\}/public-api-diff/public-api-diff\.json'
        $generate | Should -Match 'ARTIFACT_PATH: \$\{\{ runner\.temp \}\}/public-api-diff/public-api-diff\.json'
        $download |
            Should -Match "-ArtifactName 'public-api-diff-\$\{\{ github\.event\.workflow_run\.id \}\}-\$\{\{ github\.event\.workflow_run\.run_attempt \}\}'"
        $publish | Should -Match 'ArtifactPath "\$\{\{ runner\.temp \}\}/public-api-diff/public-api-diff\.json"'
    }
}
