<#
.SYNOPSIS
Builds the single statically linked ironrdp-mstsc.exe and checks what it links.

.DESCRIPTION
Builds the release executable and fails if it imports anything but Windows system libraries, delay-loads a library, or lacks the common controls manifest.
#>
[CmdletBinding()]
param(
    [string] $TargetDirectory = (Join-Path $PSScriptRoot 'target')
)

$ErrorActionPreference = 'Stop'

Push-Location $PSScriptRoot
try {
    cargo build --release --locked -p ironrdp-mstsc --target-dir $TargetDirectory
    if ($LASTEXITCODE) { throw "cargo build failed with exit code $LASTEXITCODE." }
} finally {
    Pop-Location
}
$executable = Join-Path $TargetDirectory 'release\ironrdp-mstsc.exe'

$vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
$dumpbin = & $vswhere -latest -products * -find 'VC\Tools\MSVC\**\bin\Hostx64\x64\dumpbin.exe' | Sort-Object | Select-Object -Last 1
if (-not $dumpbin) { throw 'dumpbin.exe was not found; install the MSVC build tools.' }

$imports = & $dumpbin /nologo /dependents $executable |
    ForEach-Object { $_.Trim().ToLowerInvariant() } |
    Where-Object { $_ -like '*.dll' } |
    Sort-Object -Unique
$crt = '^(vcruntime|msvcp|concrt|ucrtbase|api-ms-win-crt)'
# API sets are resolved by the loader and have no file to look up.
$foreign = $imports | Where-Object {
    $_ -match $crt -or ($_ -notlike 'api-ms-win-*' -and -not (Test-Path (Join-Path $env:SystemRoot "System32\$_")))
}
if ($foreign) { throw "The executable imports libraries that are not part of Windows: $($foreign -join ', ')" }

$headers = (& $dumpbin /nologo /headers $executable) -join "`n"
if ($headers -notmatch '(?m)^\s+0 \[\s+0\] RVA \[size\] of Delay Import Directory') {
    throw 'The executable delay-loads libraries.'
}
if ([Text.Encoding]::ASCII.GetString([IO.File]::ReadAllBytes($executable)) -notmatch 'name="Microsoft\.Windows\.Common-Controls"\s+version="6\.') {
    throw 'The executable does not embed the common controls version 6 manifest.'
}

$file = Get-Item $executable
"{0}`n{1:N0} bytes`nSHA256 {2}`n{3} imports, all Windows system libraries, none delay-loaded" -f `
    $file.FullName, $file.Length, (Get-FileHash $file -Algorithm SHA256).Hash, $imports.Count
