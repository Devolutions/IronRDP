<#
.SYNOPSIS
Builds release DLLs for win-x86, win-x64 and win-arm64 with the workspace lockfile.

.DESCRIPTION
Install CMake, the Windows SDK, MSVC build tools and Rust targets for the selected architectures.
The x86 and x64 builds also require NASM.
The default output is target\ironrdp-activex\runtimes\<RID>\native\ironrdpax.dll.

.EXAMPLE
.\crates\ironrdp-activex\build-runtimes.ps1

.EXAMPLE
.\crates\ironrdp-activex\build-runtimes.ps1 -RuntimeIdentifier win-x86,win-x64 -OutputDirectory .\package
#>
[CmdletBinding()]
param(
    [ValidateSet('win-x86', 'win-x64', 'win-arm64')]
    [string[]] $RuntimeIdentifier = @('win-x86', 'win-x64', 'win-arm64'),
    [string] $OutputDirectory = (Join-Path $PSScriptRoot '..\..\target\ironrdp-activex')
)

$ErrorActionPreference = 'Stop'
$targets = @{
    'win-x86'   = 'i686-pc-windows-msvc'
    'win-x64'   = 'x86_64-pc-windows-msvc'
    'win-arm64' = 'aarch64-pc-windows-msvc'
}
$outputRoot = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($OutputDirectory)
$targetDir = 'target\ax-rid-build'

$originalPath = $env:PATH
$originalTracking = $env:TrackFileAccess
Push-Location (Join-Path $PSScriptRoot '..\..')
try {
    # The NASM installer does not add its default install directory to PATH.
    $env:PATH += ";$env:ProgramFiles\NASM;$env:LOCALAPPDATA\bin\NASM"
    # MSBuild's file tracker fails when the Opus CMake probe's log paths exceed MAX_PATH.
    $env:TrackFileAccess = 'false'

    foreach ($rid in $RuntimeIdentifier) {
        $target = $targets[$rid]
        cargo build --locked --release -p ironrdp-activex --lib --target $target --target-dir $targetDir
        if ($LASTEXITCODE) { throw "cargo build for $rid failed with exit code $LASTEXITCODE." }

        $native = Join-Path $outputRoot "runtimes\$($rid.ToLowerInvariant())\native"
        [void][IO.Directory]::CreateDirectory($native)
        Copy-Item -LiteralPath "$targetDir\$target\release\ironrdpax.dll" -Destination $native -Force -PassThru
    }
} finally {
    $env:TrackFileAccess = $originalTracking
    $env:PATH = $originalPath
    Pop-Location
}
