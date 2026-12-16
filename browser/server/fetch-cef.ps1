# Downloads a patched CEF release from cef-distro, verifies it, and prepares a
# CEF_PATH directory for this crate's pinned cef-rs.
#
# A cef-distro release publishes, per target, CEF's standard minimal binary
# distribution, its manifest and SBOMs, and a SHA256SUMS. This script checks
# the archive against both the manifest and SHA256SUMS, then imports it with
# the export-cef-dir tool of the cef-rs revision browser/server/Cargo.toml pins, so
# cef-rs accepts the directory instead of silently falling back to stock CEF.
# export-cef-dir reads only a .tar.bz2 under CEF's name
# (cef_binary_<version>_<platform>_minimal.tar.bz2), as releases up to
# v156.0.32 publish it; later releases publish cef-<version>-<target>.tar.gz
# (v156.0.33 and v158.0.6) or .tar.xz with CEF's name in the manifest's
# distrib_archive, so that archive is recompressed under CEF's name first. v156.0.31 instead publishes a ready
# CEF_PATH (cef-156.0.31-<target>.tar.gz, the manifest's package), which is
# extracted as is.
#
# With -RunId, it imports instead the candidate a cef-distro build run uploaded
# for the target (candidate-<target>), such as a build of a branch whose
# patches are not released yet, which needs the GitHub CLI. A candidate carries
# CEF's distribution under CEF's name with its own manifest.json and
# SHA256SUMS, and has not been through the release's native checks.
#
# A stock CEF distribution has the same name as a patched one, so the result is
# cached by release (or run), target and checksum, never by file name.
#
# Prints the CEF_PATH directory; on GitHub Actions it also sets CEF_PATH for
# later steps.
param(
    # The cef-distro release tag (default: browser/server/cef-distro.json).
    [string]$Release,
    # linux-x64, linux-arm64, windows-x64, windows-arm64, macos-x64 or
    # macos-arm64 (default: this host).
    [string]$Target,
    # Where releases are cached (default: browser/server/dependencies/cef).
    [string]$Directory,
    # A directory holding the release's files instead of downloading them,
    # such as a release dry run's assets.
    [string]$Source,
    # A cef-distro build run whose candidate to import instead of a release.
    [string]$RunId
)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$crate = $PSScriptRoot
$config = Get-Content -Raw -LiteralPath (Join-Path $crate 'cef-distro.json') | ConvertFrom-Json
if ($RunId) {
    if ($Release -or $Source) { throw '-RunId cannot be combined with -Release or -Source' }
    if ($RunId -cnotmatch '^[0-9]{1,20}$') { throw "Not a build run ID: $RunId" }
}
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
if ($RunId) {
    # The cache directory names the run in place of a release.
    $Release = "run-$RunId"
} elseif ($Release -cnotmatch '^v[0-9][0-9A-Za-z.+-]*$') {
    throw "Not a cef-distro release tag: $Release"
}

New-Item -ItemType Directory -Force -Path $Directory | Out-Null
$Directory = (Resolve-Path -LiteralPath $Directory).ProviderPath

# A run's candidate never changes, so one imported before is used without
# downloading it again.
if ($RunId) {
    $imported = @(Get-ChildItem -LiteralPath (Join-Path $Directory $Release) -Directory -Filter "$Target-*" -ErrorAction SilentlyContinue |
        Where-Object { Test-Path -LiteralPath (Join-Path $_.FullName 'complete') })
    if ($imported.Count -eq 1) {
        Write-Host "Using the candidate imported from run $RunId"
        $cefPath = Join-Path $imported[0].FullName 'cef'
        if ($env:GITHUB_ENV) { Add-Content -LiteralPath $env:GITHUB_ENV -Value "CEF_PATH=$cefPath" }
        return $cefPath
    }
}
$work = Join-Path $Directory "download-$([guid]::NewGuid())"
New-Item -ItemType Directory -Path $work | Out-Null

function Get-ReleaseFile([string]$Name) {
    $path = Join-Path $work $Name
    if ($RunId) {
        $candidate = Join-Path $work 'candidate'
        if (-not (Test-Path -LiteralPath $candidate)) {
            Write-Host "Downloading candidate-$Target from run $RunId"
            & gh run download $RunId -R $config.repository -n "candidate-$Target" -D $candidate | Out-Host
            if ($LASTEXITCODE -ne 0) { throw "Cannot download candidate-$Target from run $RunId" }
        }
        # A candidate's manifest is the one for its own target.
        $file = if ($Name -ceq "manifest-$Target.json") { 'manifest.json' } else { $Name }
        Move-Item -LiteralPath (Join-Path $candidate $file) -Destination $path
    } elseif ($Source) {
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
    if ($RunId -and "$($manifest.platform)-$($manifest.architecture)" -cne $Target) {
        throw "The candidate of run $RunId is for $($manifest.platform)-$($manifest.architecture), not $Target"
    }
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
        Write-Host ($RunId ? "Importing $file from run $RunId" : "Downloading $file from $Release")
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
            # A candidate's archive already has CEF's name, but gzip.
            $distrib = if ($manifest.distrib_archive) { $manifest.distrib_archive } elseif ($RunId) { $file }
            if ($distrib) {
                # export-cef-dir reads only bzip2 and takes the extracted
                # directory's name, and the CEF version cef-rs checks, from the
                # archive's name: recompress the archive under CEF's name.
                if ($distrib -cnotmatch '^cef_binary_[A-Za-z0-9._+-]+_minimal\.tar\.gz$') { throw "Invalid distrib_archive in manifest-$Target.json" }
                $root = $distrib.Substring(0, $distrib.Length - '.tar.gz'.Length)
                # tar detects gzip or xz itself.
                $entries = @(& tar -tf $archive)
                if ($LASTEXITCODE -ne 0) { throw "Cannot list $file" }
                foreach ($entry in $entries) {
                    $parts = $entry.Split('/')
                    if ($parts[0] -cne $root -or $parts -contains '..' -or $entry.Contains('\')) { throw "Unexpected path in ${file}: $entry" }
                }
                $unpacked = Join-Path $work 'unpacked'
                New-Item -ItemType Directory -Path $unpacked | Out-Null
                Write-Host "Recompressing $file as $root.tar.bz2"
                & tar -xf $archive -C $unpacked | Out-Host
                if ($LASTEXITCODE -ne 0) { throw "Cannot extract $file" }
                Remove-Item -LiteralPath $archive
                $archive = Join-Path $work "$root.tar.bz2"
                & tar -cjf $archive -C $unpacked $root | Out-Host
                if ($LASTEXITCODE -ne 0) { throw "Cannot recompress $file" }
                Remove-Item -LiteralPath $unpacked -Recurse -Force
            }
            # export-cef-dir from the cef-rs revision the crate builds with.
            $cargoToml = Get-Content -Raw -LiteralPath (Join-Path $crate 'Cargo.toml')
            $pin = [regex]::Match($cargoToml, 'git = "(https://github\.com/tauri-apps/cef-rs)", rev = "([0-9a-f]{40})"')
            if (-not $pin.Success) { throw 'browser/server/Cargo.toml does not pin cef-rs by revision' }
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
