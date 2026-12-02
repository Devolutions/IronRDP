# Downloads a patched CEF release from cef-distro, verifies it, and prepares a
# CEF_PATH directory for this crate's pinned cef-rs.
#
# A cef-distro release publishes, per target, CEF's standard minimal binary
# distribution (cef_binary_<version>_<platform>_minimal.tar.bz2), its manifest
# and SBOM, and a SHA256SUMS. This script checks the archive against both the
# manifest and SHA256SUMS, then imports it with the export-cef-dir tool of the
# cef-rs revision server/cef/Cargo.toml pins, so cef-rs accepts the directory
# instead of silently falling back to stock CEF. v156.0.31 instead publishes a
# ready CEF_PATH (cef-156.0.31-<target>.tar.gz), which is extracted as is.
#
# A stock CEF distribution has the same file name as a patched one, so the
# result is cached by release, target and checksum, never by file name.
#
# Prints the CEF_PATH directory; on GitHub Actions it also sets CEF_PATH for
# later steps.
param(
    # The cef-distro release tag (default: server/cef/cef-distro.json).
    [string]$Release,
    # linux-x64, linux-arm64, windows-x64, windows-arm64, macos-x64 or
    # macos-arm64 (default: this host).
    [string]$Target,
    # Where releases are cached (default: server/cef/dependencies/cef).
    [string]$Directory,
    # A directory holding the release's files instead of downloading them,
    # such as a release dry run's assets.
    [string]$Source
)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$crate = $PSScriptRoot
$config = Get-Content -Raw -LiteralPath (Join-Path $crate 'cef-distro.json') | ConvertFrom-Json
if (-not $Release) { $Release = $config.release }
if (-not $Directory) { $Directory = Join-Path $crate 'dependencies' 'cef' }
if (-not $Target) {
    $os = if ($IsWindows) { 'windows' } elseif ($IsMacOS) { 'macos' } else { 'linux' }
    $arch = switch ([Runtime.InteropServices.RuntimeInformation]::OSArchitecture) {
        'X64' { 'x64' } 'Arm64' { 'arm64' } default { throw "Unsupported host architecture: $_" }
    }
    $Target = "$os-$arch"
}
$rustTargets = @{
    'linux-x64' = 'x86_64-unknown-linux-gnu'; 'linux-arm64' = 'aarch64-unknown-linux-gnu'
    'windows-x64' = 'x86_64-pc-windows-msvc'; 'windows-arm64' = 'aarch64-pc-windows-msvc'
    'macos-x64' = 'x86_64-apple-darwin'; 'macos-arm64' = 'aarch64-apple-darwin'
}
if (-not $rustTargets.ContainsKey($Target)) { throw "Unsupported target: $Target" }
if ($Release -cnotmatch '^v[0-9][0-9A-Za-z.+-]*$') { throw "Not a cef-distro release tag: $Release" }

New-Item -ItemType Directory -Force -Path $Directory | Out-Null
$Directory = (Resolve-Path -LiteralPath $Directory).ProviderPath
$work = Join-Path $Directory "download-$([guid]::NewGuid())"
New-Item -ItemType Directory -Path $work | Out-Null

function Get-ReleaseFile([string]$Name) {
    $path = Join-Path $work $Name
    if ($Source) {
        Copy-Item -LiteralPath (Join-Path $Source $Name) -Destination $path
    } else {
        $url = "https://github.com/$($config.repository)/releases/download/$Release/$([uri]::EscapeDataString($Name))"
        Invoke-WebRequest -Uri $url -OutFile $path -TimeoutSec 1800 -MaximumRetryCount 3 -RetryIntervalSec 10
    }
    return $path
}

function Get-Sha256([string]$Path) { (Get-FileHash -Algorithm SHA256 -LiteralPath $Path).Hash.ToLowerInvariant() }

try {
    $sums = @{}
    foreach ($line in Get-Content -LiteralPath (Get-ReleaseFile 'SHA256SUMS')) {
        if ($line -cmatch '^([0-9a-f]{64})  (.+)$') { $sums[$Matches[2]] = $Matches[1] }
    }
    $manifestPath = Get-ReleaseFile "manifest-$Target.json"
    $manifest = Get-Content -Raw -LiteralPath $manifestPath | ConvertFrom-Json
    if ($sums.ContainsKey("manifest-$Target.json") -and $sums["manifest-$Target.json"] -cne (Get-Sha256 $manifestPath)) {
        throw "manifest-$Target.json does not match SHA256SUMS"
    }
    # v156.0.31 publishes a cef-rs CEF_PATH package; later releases publish CEF's distribution.
    $exported = $manifest.package -and $manifest.package.name -clike '*.tar.gz'
    $file, $sha256 = if ($exported) { $manifest.package.name, $manifest.package.sha256 } else { $manifest.archive, $manifest.sha256 }
    if ($file -cnotmatch '^[A-Za-z0-9._+-]+$' -or $sha256 -cnotmatch '^[0-9a-f]{64}$') { throw "Invalid manifest-$Target.json" }
    if ($sums[$file] -cne $sha256) { throw "$file in manifest-$Target.json does not match SHA256SUMS" }

    $destination = Join-Path $Directory $Release "$Target-$($sha256.Substring(0, 16))"
    $cefPath = Join-Path $destination 'cef'
    if (Test-Path -LiteralPath (Join-Path $destination 'complete')) {
        Write-Host "Using cached $file from $Release"
    } else {
        Write-Host "Downloading $file from $Release"
        $archive = Get-ReleaseFile $file
        if ((Get-Sha256 $archive) -cne $sha256) { throw "$file does not match its manifest" }
        if (Test-Path -LiteralPath $destination) { Remove-Item -LiteralPath $destination -Recurse -Force }
        $staging = Join-Path $work 'staging'
        New-Item -ItemType Directory -Path $staging | Out-Null
        if ($exported) {
            & tar -xzf $archive -C $staging | Out-Host
            if ($LASTEXITCODE -ne 0) { throw "Cannot extract $file" }
            $root = $file.Substring(0, $file.Length - '.tar.gz'.Length)
            Move-Item -LiteralPath (Join-Path $staging $root) -Destination (Join-Path $staging 'cef')
        } else {
            # export-cef-dir from the cef-rs revision the crate builds with.
            $cargoToml = Get-Content -Raw -LiteralPath (Join-Path $crate 'Cargo.toml')
            $pin = [regex]::Match($cargoToml, 'git = "(https://github\.com/tauri-apps/cef-rs)", rev = "([0-9a-f]{40})"')
            if (-not $pin.Success) { throw 'server/cef/Cargo.toml does not pin cef-rs by revision' }
            $tools = Join-Path $Directory 'tools' "export-cef-dir-$($pin.Groups[2].Value)"
            $exporter = Join-Path $tools 'bin' ($IsWindows ? 'export-cef-dir.exe' : 'export-cef-dir')
            if (-not (Test-Path -LiteralPath $exporter)) {
                & cargo install --locked --git $pin.Groups[1].Value --rev $pin.Groups[2].Value --root $tools export-cef-dir | Out-Host
                if ($LASTEXITCODE -ne 0) { throw 'Installing export-cef-dir failed' }
            }
            & $exporter --target $rustTargets[$Target] --archive $archive (Join-Path $staging 'cef') | Out-Host
            if ($LASTEXITCODE -ne 0) { throw "export-cef-dir failed for $file" }
        }
        New-Item -ItemType Directory -Force -Path (Split-Path $destination) | Out-Null
        Move-Item -LiteralPath $staging -Destination $destination
        Copy-Item -LiteralPath $manifestPath -Destination (Join-Path $destination 'manifest.json')
        Set-Content -LiteralPath (Join-Path $destination 'complete') -Value "$sha256  $file"
    }
} finally {
    Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
}

if ($env:GITHUB_ENV) { Add-Content -LiteralPath $env:GITHUB_ENV -Value "CEF_PATH=$cefPath" }
$cefPath
