# Builds the CEF browser server bundle, the agent and the test fixtures
# against $env:CEF_PATH (see browser/server/fetch-cef.ps1), and runs the browser
# suites, which exercise what the patched CEF adds at runtime: e2e, clipboard,
# downloads, uploads, devices, prompts, RDPDR policy, media variants and shutdown.
#
# Run from the repository root:
#   $env:CEF_PATH = ./browser/server/fetch-cef.ps1
#   ./browser/server/testing/run-suites.ps1 -Artifacts browser/server/artifacts/suites
param(
    [Parameter(Mandatory)][string]$Artifacts,
    # Run only these suites (names as listed below).
    [string[]]$Suites,
    # How many times a suite may run before it fails.
    [ValidateRange(1, 5)][int]$Attempts = 2
)

$ErrorActionPreference = 'Stop'
if (-not $env:CEF_PATH -or -not (Test-Path -LiteralPath $env:CEF_PATH)) {
    throw 'Set CEF_PATH to a patched CEF directory first (browser/server/fetch-cef.ps1)'
}
# pwsh -File passes "a,b" as one string.
$Suites = @($Suites | ForEach-Object { $_ -split ',' } | ForEach-Object Trim | Where-Object { $_ })
if ($IsWindows -and -not (Get-Command cl.exe -ErrorAction SilentlyContinue)) {
    # cef-dll-sys builds CEF's C++ wrapper with CMake and MSVC.
    $arch = if ([Runtime.InteropServices.RuntimeInformation]::OSArchitecture -eq 'Arm64') { 'arm64' } else { 'x64' }
    $vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
    $vs = & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
    if (-not $vs) { throw 'Visual Studio with the C++ tools is required' }
    Import-Module (Join-Path $vs 'Common7\Tools\Microsoft.VisualStudio.DevShell.dll')
    Enter-VsDevShell -VsInstallPath $vs -SkipAutomaticLocation -DevCmdArguments "-arch=$arch -host_arch=$arch" | Out-Null
}
New-Item -ItemType Directory -Force -Path $Artifacts | Out-Null
$Artifacts = (Resolve-Path -LiteralPath $Artifacts).ProviderPath
$root = Split-Path (Split-Path (Split-Path $PSScriptRoot -Parent) -Parent) -Parent

function Invoke-Logged([string]$Name, [string]$Executable, [string[]]$Arguments) {
    $log = Join-Path $Artifacts "$Name.log"
    $watch = [Diagnostics.Stopwatch]::StartNew()
    & $Executable @Arguments *> $log
    $code = $LASTEXITCODE
    Write-Host ('{0}: exit {1} in {2:n0}s' -f $Name, $code, $watch.Elapsed.TotalSeconds)
    if ($code -ne 0) { Get-Content -LiteralPath $log -Tail 40 | Write-Host }
    return $code
}

Push-Location $root
try {
    $builds = [ordered]@{
        'build-bundle' = @('run', '--locked', '--manifest-path', 'browser/server/Cargo.toml', '--features', 'bundle', '--bin', 'package-cef')
        'build-agent' = @('build', '--locked', '-p', 'ironrdp-agent')
        'build-media-fixture' = @('build', '--locked', '--manifest-path', 'browser/server/Cargo.toml', '--features', 'media-fixture', '--bin', 'rdp-media-fixture')
        'build-rdpdr-fixture' = @('build', '--locked', '--manifest-path', 'browser/server/Cargo.toml', '--features', 'runtime', '--bin', 'rdpdr-policy-fixture')
    }
    foreach ($name in $builds.Keys) {
        if ((Invoke-Logged $name 'cargo' $builds[$name]) -ne 0) { throw "$name failed" }
    }
    $exe = if ($IsWindows) { '.exe' } else { '' }
    $bundle = 'browser/server/artifacts/bundle'
    $server, $library, $patched = if ($IsWindows) {
        "$bundle/devolutions-browser-server.exe", "$bundle/libcef.dll", (Join-Path $env:CEF_PATH 'libcef.dll')
    } elseif ($IsMacOS) {
        $framework = 'Contents/Frameworks/Chromium Embedded Framework.framework/Chromium Embedded Framework'
        "$bundle/devolutions-browser-server.app/Contents/MacOS/devolutions-browser-server",
        "$bundle/devolutions-browser-server.app/$framework",
        (Join-Path $env:CEF_PATH 'Chromium Embedded Framework.framework' 'Chromium Embedded Framework')
    } else {
        "$bundle/devolutions-browser-server", "$bundle/libcef.so", (Join-Path $env:CEF_PATH 'libcef.so')
    }
    # cef-rs falls back to downloading stock CEF when it rejects CEF_PATH; the
    # server would then reject stock CEF at startup, but fail early and clearly.
    if ((Get-FileHash -LiteralPath $library).Hash -ne (Get-FileHash -LiteralPath $patched).Hash) {
        throw "The bundle's CEF library is not the one in CEF_PATH ($env:CEF_PATH)"
    }
    $agent = "target/debug/ironrdp-agent$exe"
    $media = "browser/server/target/debug/rdp-media-fixture$exe"
    $policy = "browser/server/target/debug/rdpdr-policy-fixture$exe"
    $all = [ordered]@{
        'e2e' = @('e2e.py', '--server-bin', $server, '--agent', $agent)
        'idle' = @('idle.py', '--server-bin', $server, '--agent', $agent)
        'clipboard' = @('clipboard.py', '--server-bin', $server, '--agent', $agent, '--with-downloads')
        'downloads' = @('downloads.py', '--server-bin', $server, '--agent', $agent)
        'uploads' = @('uploads.py', '--server-bin', $server, '--agent', $agent)
        'devices-permission' = @('devices.py', '--server-bin', $server, '--agent', $agent, '--permission-only')
        'prompts' = @('prompts.py', '--server-bin', $server, '--agent', $agent)
        'rdpdr-policy' = @('rdpdr_policy.py', '--server-bin', $policy, '--agent', $agent)
        'media' = @('rdp_media.py', '--server-bin', $server, '--client-bin', $media)
        'media-restart' = @('rdp_media.py', '--server-bin', $server, '--client-bin', $media, '--restart')
        'media-reconnect' = @('rdp_media.py', '--server-bin', $server, '--client-bin', $media, '--reconnect')
        'media-hotplug' = @('rdp_media.py', '--server-bin', $server, '--client-bin', $media, '--hotplug')
        'media-nodevices' = @('rdp_media.py', '--server-bin', $server, '--client-bin', $media, '--without-devices')
        'media-nv12' = @('rdp_media.py', '--server-bin', $server, '--client-bin', $media, '--camera-format', 'nv12')
        'shutdown' = @('shutdown.py', '--server-bin', $server, '--iterations', '10')
    }
    $unknown = @($Suites | Where-Object { $_ -notin $all.Keys })
    if ($unknown) { throw "Unknown suites: $($unknown -join ', ') (known: $($all.Keys -join ', '))" }
    $python = if (Get-Command python3 -ErrorAction SilentlyContinue) { 'python3' } else { 'python' }
    # Some suites have timing races on slow CI runners, so a suite may run again;
    # every attempt's log and report are kept.
    $failed = @()
    $retried = @()
    $ran = 0
    foreach ($name in $all.Keys) {
        if ($Suites -and $name -notin $Suites) { continue }
        $ran++
        $passed = $false
        for ($attempt = 1; $attempt -le $Attempts; $attempt++) {
            $label = if ($attempt -eq 1) { $name } else { "$name-attempt$attempt" }
            $arguments = @("browser/server/testing/$($all[$name][0])") + $all[$name][1..($all[$name].Count - 1)] +
                @('--artifacts', (Join-Path $Artifacts $label))
            if ((Invoke-Logged "suite-$label" $python $arguments) -eq 0) { $passed = $true; break }
        }
        if (-not $passed) { $failed += $name } elseif ($attempt -gt 1) { $retried += $name }
    }
    if ($retried) { Write-Host "Passed after a retry: $($retried -join ', ')" }
    if ($failed) { throw "Browser suites failed: $($failed -join ', ')" }
    if ($ran -eq 0) { throw 'No browser suite ran' }
    Write-Host "All $ran browser suites passed against $env:CEF_PATH."
} finally {
    Pop-Location
}
