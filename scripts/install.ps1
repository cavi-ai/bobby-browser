$ErrorActionPreference = "Stop"

$repo = if ($env:BOBBY_REPO) { $env:BOBBY_REPO } else { "cavi-ai/bobby-browser" }
$installDir = if ($env:INSTALL_DIR) { $env:INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA "Programs\bobby-browser\bin" }
$shareDir = if ($env:BOBBY_SHARE_DIR) { $env:BOBBY_SHARE_DIR } else { Join-Path (Split-Path $installDir -Parent) "share\bobby-browser" }

if ($env:PROCESSOR_ARCHITECTURE -ne "AMD64" -and $env:PROCESSOR_ARCHITEW6432 -ne "AMD64") {
    throw "install.ps1: unsupported architecture; Windows releases require x64"
}

$tempRoot = Join-Path ([System.IO.Path]::GetTempPath()) ("bobby-install-" + [guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Path $tempRoot | Out-Null
$components = [System.Collections.Generic.List[object]]::new()
$complete = $false

function Stage-Component([string]$source, [string]$destination, [switch]$tree) {
    New-Item -ItemType Directory -Force -Path (Split-Path $destination -Parent) | Out-Null
    $kind = if ($tree) { "Container" } else { "Leaf" }
    if ((Test-Path -LiteralPath $destination) -and
        -not (Test-Path -LiteralPath $destination -PathType $kind)) {
        throw "install.ps1: unexpected destination type: $destination"
    }
    $slot = "$destination.install.$([guid]::NewGuid().ToString('N'))"
    New-Item -ItemType Directory -Path $slot | Out-Null
    $pending = Join-Path $slot "pending"
    $components.Add([pscustomobject]@{
        Destination = $destination
        Slot = $slot
        Pending = $pending
        Previous = Join-Path $slot "previous"
        Tree = $tree.IsPresent
        Promoting = $false
    })
    Copy-Item -LiteralPath $source -Destination $pending -Recurse:$tree
}

function Publish-Component($component) {
    $component.Promoting = $true
    if (Test-Path -LiteralPath $component.Destination) {
        if (-not $component.Tree) {
            [System.IO.File]::Replace($component.Pending, $component.Destination, $component.Previous)
            return
        }
        Move-Item -LiteralPath $component.Destination -Destination $component.Previous
    }
    Move-Item -LiteralPath $component.Pending -Destination $component.Destination
}

function Restore-Component($component) {
    $failed = Join-Path $component.Slot "failed"
    if (Test-Path -LiteralPath $component.Previous) {
        if (Test-Path -LiteralPath $component.Destination) {
            Move-Item -LiteralPath $component.Destination -Destination $failed
        }
        Move-Item -LiteralPath $component.Previous -Destination $component.Destination
    } elseif ($component.Promoting -and -not (Test-Path -LiteralPath $component.Pending) -and
              (Test-Path -LiteralPath $component.Destination)) {
        Move-Item -LiteralPath $component.Destination -Destination $failed
    }
}

try {
    if ($env:BOBBY_VERSION) {
        $version = $env:BOBBY_VERSION.TrimStart("v")
        $tag = "v$version"
    } elseif ($env:BOBBY_ARCHIVE) {
        throw "install.ps1: BOBBY_VERSION is required with BOBBY_ARCHIVE"
    } else {
        $release = Invoke-RestMethod -Uri "https://api.github.com/repos/$repo/releases/latest"
        $tag = $release.tag_name
        $version = $tag.TrimStart("v")
    }

    $asset = "bobby-browser-$version-windows-x64.zip"
    if ($env:BOBBY_ARCHIVE) {
        $archive = (Resolve-Path -LiteralPath $env:BOBBY_ARCHIVE).Path
    } else {
        $archive = Join-Path $tempRoot $asset
        $url = "https://github.com/$repo/releases/download/$tag/$asset"
        Write-Output "install.ps1: fetching $url"
        Invoke-WebRequest -Uri $url -OutFile $archive
    }

    Expand-Archive -LiteralPath $archive -DestinationPath $tempRoot
    $stage = Join-Path $tempRoot "bobby-browser-$version-windows-x64"
    foreach ($binary in @("bobby.exe", "mcp-gateway.exe", "acp-gateway.exe")) {
        $source = Join-Path $stage $binary
        if (-not (Test-Path -LiteralPath $source -PathType Leaf)) {
            throw "install.ps1: archive missing $binary"
        }
        Stage-Component $source (Join-Path $installDir $binary)
    }

    $visionSource = Join-Path $stage "scripts\vision-mlx"
    $companionSource = Join-Path $stage "firefox-companion"
    if (-not (Test-Path -LiteralPath $visionSource -PathType Container)) {
        throw "install.ps1: archive missing scripts/vision-mlx"
    }
    if (-not (Test-Path -LiteralPath $companionSource -PathType Container)) {
        throw "install.ps1: archive missing firefox-companion"
    }
    Stage-Component $visionSource (Join-Path $shareDir "scripts\vision-mlx") -Tree
    Stage-Component $companionSource (Join-Path $shareDir "firefox-companion") -Tree
    foreach ($component in $components) {
        Publish-Component $component
    }
    $complete = $true
    foreach ($component in $components) {
        Write-Output "install.ps1: installed $($component.Destination)"
    }
    Write-Output "install.ps1: next: bobby doctor"
} finally {
    for ($index = $components.Count - 1; $index -ge 0; $index--) {
        $component = $components[$index]
        if (-not $complete) {
            try {
                Restore-Component $component
            } catch {
                Write-Warning "install.ps1: could not roll back $($component.Destination); retained $($component.Slot)"
                continue
            }
        }
        Remove-Item -LiteralPath $component.Slot -Recurse -Force -ErrorAction SilentlyContinue
    }
    Remove-Item -LiteralPath $tempRoot -Recurse -Force -ErrorAction SilentlyContinue
}
