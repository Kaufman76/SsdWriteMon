# Builds target\installer\SsdWriteMon-<version>-x64.msi.
#
# Needs the .NET SDK. Installs the WiX Toolset (a dotnet global tool) and its
# UI and Util extensions on first use. WiX v7 also needs its OSMF EULA
# accepted once per machine: wix eula accept wix7
#
#   .\installer\build.ps1              # cargo build --release, then the MSI
#   .\installer\build.ps1 -SkipCargo   # package the existing release exe

param([switch]$SkipCargo)

$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent
Push-Location $root
try {
    $version = (Select-String -Path Cargo.toml -Pattern '^version\s*=\s*"([^"]+)"' |
        Select-Object -First 1).Matches[0].Groups[1].Value
    # MSI versions are numeric: drop any "-beta" / "+build" suffix.
    $msiVersion = ($version -split '[-+]')[0]

    if (-not $SkipCargo) {
        cargo build --release
        if ($LASTEXITCODE) { throw 'cargo build --release failed' }
    }
    $exe = Join-Path $root 'target\release\ssd-writemon.exe'
    if (-not (Test-Path $exe)) { throw "$exe not found" }

    $tools = Join-Path $env:USERPROFILE '.dotnet\tools'
    if ($env:PATH -notlike "*$tools*") { $env:PATH += ";$tools" }
    if (-not (Get-Command wix -ErrorAction SilentlyContinue)) {
        dotnet tool install --global wix
        if ($LASTEXITCODE) { throw 'installing the WiX Toolset failed' }
    }
    $wixVersion = ((wix --version) -split '\+')[0]
    $extensions = 'WixToolset.UI.wixext', 'WixToolset.Util.wixext'
    $installed = wix extension list -g
    foreach ($ext in $extensions) {
        if (-not ($installed -match [regex]::Escape("$ext $wixVersion"))) {
            wix extension add -g "$ext/$wixVersion"
            if ($LASTEXITCODE) { throw "adding $ext failed" }
        }
    }

    $outDir = Join-Path $root 'target\installer'
    New-Item -ItemType Directory -Force $outDir | Out-Null
    $msi = Join-Path $outDir "SsdWriteMon-$version-x64.msi"
    $extArgs = $extensions | ForEach-Object { '-ext', $_ }
    wix build (Join-Path $PSScriptRoot 'SsdWriteMon.wxs') -arch x64 @extArgs `
        -d "Version=$msiVersion" -d "ExePath=$exe" `
        -intermediatefolder (Join-Path $outDir 'obj') -o $msi
    if ($LASTEXITCODE) { throw 'wix build failed' }

    # Windows Installer consistency checks (ICE). Suppressed, as known false
    # alarms for this package:
    #  ICE43, ICE57: the Start-menu shortcut lives in an all-users component.
    #    The checks assume ProgramMenuFolder may be per-user; with
    #    Scope="perMachine" (ALLUSERS=1) it is the all-users Start menu.
    #  ICE61: same-version upgrades are allowed on purpose (rebuilds replace
    #    the installed package).
    wix msi validate -sice ICE43 -sice ICE57 -sice ICE61 $msi
    if ($LASTEXITCODE) { throw 'MSI validation failed' }
    Write-Host "Built $msi"
}
finally {
    Pop-Location
}
