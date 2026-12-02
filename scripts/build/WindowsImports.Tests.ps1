#Requires -Version 7.6
#Requires -Modules @{ ModuleName = 'Pester'; ModuleVersion = '5.0' }

# Protects the PE-import policy used by Windows Standard validation from accepting represented
# forbidden CPU-set imports or rejecting the permitted dynamic resolver imports.
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true

BeforeAll {
    Import-Module (Join-Path $PSScriptRoot 'WindowsImports.psm1') -Force
}

Describe 'Windows PE import policy' {
    It 'rejects represented static <Name> import' -ForEach @(
        @{ Name = 'GetProcessDefaultCpuSetMasks' },
        @{ Name = 'GetThreadSelectedCpuSetMasks' },
        @{ Name = 'SetThreadSelectedCpuSetMasks' }
    ) {
        $output = @(
            'Dump of file baseline.exe',
            'File Type: EXECUTABLE IMAGE',
            'Section contains the following imports:',
            '    KERNEL32.dll',
            "        0 $Name"
        )

        { Assert-NoForbiddenWindowsImport -DumpbinOutput $output } |
            Should -Throw "*$Name*"
    }

    It 'accepts dynamically resolved CPU-set functions' {
        $output = @(
            'Dump of file fixed.exe',
            'File Type: EXECUTABLE IMAGE',
            'Section contains the following imports:',
            '    KERNEL32.dll',
            '        0 GetProcAddress',
            '        0 GetModuleHandleW'
        )

        { Assert-NoForbiddenWindowsImport -DumpbinOutput $output } |
            Should -Not -Throw
    }

    It 'fails when dumpbin output lacks import evidence' {
        { Assert-NoForbiddenWindowsImport -DumpbinOutput @('inspection incomplete') } |
            Should -Throw
    }
}
