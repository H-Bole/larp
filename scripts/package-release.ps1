#requires -Version 5.1
<#
.SYNOPSIS
    Builds and packages a self-contained Larp + GUI Launcher release archive.

.DESCRIPTION
    Copyright (C) 2026 Larp contributors (GPL-3.0-or-later).
    Packaging layout and Microsoft D3D12 Agility SDK download + Authenticode
    verification flow inspired by Foxhound (`readmet3xt-lab/foxhound`,
    `scripts/build-launcher.ps1` and `scripts/get-d3d12.ps1`, GPL-3.0-or-later).

    Microsoft.Direct3D.D3D12 binaries are fetched from nuget.org and verified
    to carry a valid Microsoft signature; they are never committed to Git.
#>
[CmdletBinding()]
param(
    [switch]$SkipBuild,
    [string]$OutDir = '',
    [string]$ZipPath = '',
    [string]$AgilityVersion = '1.620.2'
)

$ErrorActionPreference = 'Stop'
$repo = Split-Path $PSScriptRoot -Parent
if (-not $OutDir) { $OutDir = Join-Path $repo 'target\dist-package' }
if (-not $ZipPath) { $ZipPath = Join-Path $repo 'target\larp-win64-complete.zip' }

function Find-Dxc {
    if ($env:DXC -and (Test-Path -LiteralPath $env:DXC -PathType Leaf)) {
        return $env:DXC
    }
    $kitRoots = [System.Collections.Generic.List[string]]::new()
    if (${env:ProgramFiles(x86)}) {
        $kitRoots.Add((Join-Path ${env:ProgramFiles(x86)} 'Windows Kits\10\bin'))
    }
    foreach ($drive in @('C:', 'D:', 'E:')) {
        $kitRoots.Add((Join-Path $drive 'Windows Kits\10\bin'))
    }
    foreach ($root in ($kitRoots | Select-Object -Unique)) {
        if (Test-Path -LiteralPath $root -PathType Container) {
            $found = Get-ChildItem -LiteralPath $root -Directory |
                Sort-Object Name -Descending |
                ForEach-Object { Join-Path $_.FullName 'x64\dxc.exe' } |
                Where-Object { Test-Path -LiteralPath $_ -PathType Leaf } |
                Select-Object -First 1
            if ($found) { return $found }
        }
    }
    $cmd = Get-Command dxc.exe -ErrorAction SilentlyContinue
    if ($cmd) { return $cmd.Source }
    return $null
}

if (-not $SkipBuild) {
    $dxc = Find-Dxc
    if ($dxc) {
        $env:DXC = $dxc
        Write-Host "Using dxc: $dxc"
    }
    Push-Location $repo
    try {
        cargo build --release -p larp -p larp-launcher
        if ($LASTEXITCODE -ne 0) {
            throw "cargo build failed with exit code $LASTEXITCODE"
        }
    }
    finally {
        Pop-Location
    }
}

$larpExe = Join-Path $repo 'target\release\larp.exe'
$launcherExe = Join-Path $repo 'target\release\larp-launcher.exe'
$shaderDir = Join-Path $repo 'target\shader-replace'
foreach ($req in @($larpExe, $launcherExe, $shaderDir)) {
    if (-not (Test-Path -LiteralPath $req)) {
        throw "Required build artifact missing: $req"
    }
}

# Fetch and verify Microsoft DirectX 12 Agility SDK from nuget.org
$cacheRoot = Join-Path $repo 'target\agility-cache'
$d3d12CacheDir = Join-Path $cacheRoot "D3D12-$AgilityVersion"
$coreCached = Join-Path $d3d12CacheDir 'D3D12Core.dll'
$layersCached = Join-Path $d3d12CacheDir 'd3d12SDKLayers.dll'

function Test-MicrosoftSignature([string]$FilePath) {
    if (-not (Test-Path -LiteralPath $FilePath -PathType Leaf)) { return $false }
    $sig = Get-AuthenticodeSignature -LiteralPath $FilePath
    return ($sig.Status -eq 'Valid') -and ($sig.SignerCertificate.Subject -match 'Microsoft')
}

if (-not ((Test-MicrosoftSignature $coreCached) -and (Test-MicrosoftSignature $layersCached))) {
    $nupkgUrl = "https://api.nuget.org/v3-flatcontainer/microsoft.direct3d.d3d12/$AgilityVersion/microsoft.direct3d.d3d12.$AgilityVersion.nupkg"
    New-Item -ItemType Directory -Force -Path $cacheRoot | Out-Null
    $nupkg = Join-Path $cacheRoot "microsoft.direct3d.d3d12.$AgilityVersion.nupkg"
    $stageDir = Join-Path $cacheRoot "stage-$AgilityVersion"
    if (Test-Path -LiteralPath $stageDir) { Remove-Item -LiteralPath $stageDir -Recurse -Force }
    New-Item -ItemType Directory -Force -Path $stageDir | Out-Null

    Write-Host "Downloading Microsoft.Direct3D.D3D12 $AgilityVersion from nuget.org..."
    $downloaded = $false
    $curl = Get-Command curl.exe -ErrorAction SilentlyContinue
    if ($curl) {
        & $curl.Source --noproxy '*' -fSL $nupkgUrl -o $nupkg
        if ($LASTEXITCODE -eq 0 -and (Test-Path -LiteralPath $nupkg -PathType Leaf)) {
            $downloaded = $true
        }
        else {
            & $curl.Source -fSL $nupkgUrl -o $nupkg
            if ($LASTEXITCODE -eq 0 -and (Test-Path -LiteralPath $nupkg -PathType Leaf)) {
                $downloaded = $true
            }
        }
    }
    if (-not $downloaded) {
        Invoke-WebRequest -Uri $nupkgUrl -OutFile $nupkg -UseBasicParsing
    }

    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $zip = [System.IO.Compression.ZipFile]::OpenRead($nupkg)
    try {
        foreach ($dllName in @('D3D12Core.dll', 'd3d12SDKLayers.dll')) {
            $entry = $zip.Entries | Where-Object {
                $_.FullName.Replace('\', '/') -ieq "build/native/bin/x64/$dllName"
            } | Select-Object -First 1
            if (-not $entry) {
                throw "NuGet package is missing build/native/bin/x64/$dllName"
            }
            $dst = Join-Path $stageDir $dllName
            [System.IO.Compression.ZipFileExtensions]::ExtractToFile($entry, $dst, $true)
            if (-not (Test-MicrosoftSignature $dst)) {
                throw "Authenticode Microsoft signature check failed for $dllName"
            }
        }
    }
    finally {
        $zip.Dispose()
    }

    if (Test-Path -LiteralPath $d3d12CacheDir) { Remove-Item -LiteralPath $d3d12CacheDir -Recurse -Force }
    New-Item -ItemType Directory -Force -Path $d3d12CacheDir | Out-Null
    Copy-Item -LiteralPath (Join-Path $stageDir 'D3D12Core.dll') -Destination $coreCached -Force
    Copy-Item -LiteralPath (Join-Path $stageDir 'd3d12SDKLayers.dll') -Destination $layersCached -Force
    Remove-Item -LiteralPath $stageDir -Recurse -Force
    Remove-Item -LiteralPath $nupkg -Force -ErrorAction SilentlyContinue
}

if (Test-Path -LiteralPath $OutDir) {
    Remove-Item -LiteralPath $OutDir -Recurse -Force
}
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null

Copy-Item -LiteralPath $launcherExe -Destination (Join-Path $OutDir 'larp-launcher.exe') -Force
Copy-Item -LiteralPath $larpExe -Destination (Join-Path $OutDir 'larp.exe') -Force
Copy-Item -LiteralPath (Join-Path $repo 'LICENSE') -Destination (Join-Path $OutDir 'LICENSE') -Force
Copy-Item -LiteralPath (Join-Path $repo 'README.md') -Destination (Join-Path $OutDir 'README.md') -Force
Copy-Item -LiteralPath $shaderDir -Destination (Join-Path $OutDir 'shader-replace') -Recurse -Force

$d3d12Out = Join-Path $OutDir 'D3D12'
New-Item -ItemType Directory -Force -Path $d3d12Out | Out-Null
Copy-Item -LiteralPath $coreCached -Destination (Join-Path $d3d12Out 'D3D12Core.dll') -Force
Copy-Item -LiteralPath $layersCached -Destination (Join-Path $d3d12Out 'd3d12SDKLayers.dll') -Force

$zipParent = Split-Path $ZipPath -Parent
if ($zipParent -and -not (Test-Path -LiteralPath $zipParent)) {
    New-Item -ItemType Directory -Force -Path $zipParent | Out-Null
}
if (Test-Path -LiteralPath $ZipPath) {
    Remove-Item -LiteralPath $ZipPath -Force
}

Add-Type -AssemblyName System.IO.Compression.FileSystem
[System.IO.Compression.ZipFile]::CreateFromDirectory($OutDir, $ZipPath)

Write-Host "`nPackaged complete archive:"
Get-Item -LiteralPath $launcherExe, $larpExe, $ZipPath | ForEach-Object {
    $hash = (Get-FileHash -LiteralPath $_.FullName -Algorithm SHA256).Hash
    '{0,12:N0}  {1}  {2}' -f $_.Length, $hash, $_.Name
}
