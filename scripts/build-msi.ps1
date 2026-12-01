# Builds the Windows installer, mbr-windows-<arch>.msi, from windows/mbr.wxs
# and a release mbr.exe. Run by release.yml's build-windows job and ci.yml's
# windows job (both architectures), from the repository root:
#
#   pwsh scripts/build-msi.ps1 -Arch x86_64 -Version 0.7.5
#
# WiX: the v6 command-line tool (a .NET global tool; runs natively on x64 and
# ARM64, needs no .NET Framework 3.5 or Visual Studio component, and builds
# x64 and arm64 packages alike). Pinned below; installed if `wix` is not on
# PATH or is another version. WiX 7 needs its maintenance-fee EULA accepted,
# so stay on 6 unless that is settled. cargo-wix drives WiX 3 only.
#
# Extensions: WixToolset.UI.wixext (the installer dialogs) and
# WixToolset.Util.wixext (the finish page's "Launch mbr"), pinned to the same
# version as the tool and added to the global extension cache
# (%USERPROFILE%\.wix\extensions) only when that exact version is not there,
# so a rerun needs no network.

param(
    [Parameter(Mandatory = $true)]
    [ValidateSet('x86_64', 'aarch64')]
    [string] $Arch,

    # The release version (workspace.package.version). Windows Installer
    # versions are numeric, so a prerelease suffix (`-rc1`) is dropped.
    [Parameter(Mandatory = $true)]
    [string] $Version,

    [string] $Exe = 'target/release/mbr.exe',

    [string] $Output = "mbr-windows-$Arch.msi"
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$WixVersion = '6.0.2'

$msiVersion = ($Version -split '-', 2)[0]
if ($msiVersion -notmatch '^\d+\.\d+\.\d+$') {
    throw "Not a usable MSI version: '$Version' (expected x.y.z, optionally with a -suffix)"
}

$wixArch = @{ 'x86_64' = 'x64'; 'aarch64' = 'arm64' }[$Arch]

function Get-WixVersion {
    $wix = Get-Command wix -ErrorAction SilentlyContinue
    if (-not $wix) { return $null }
    # `wix --version` prints e.g. 6.0.2+<commit>.
    return ((& wix --version) -split '\+', 2)[0].Trim()
}

if ((Get-WixVersion) -ne $WixVersion) {
    Write-Host "Installing WiX $WixVersion..."
    & dotnet tool update --global wix --version $WixVersion
    if ($LASTEXITCODE -ne 0) { throw "dotnet tool update wix failed ($LASTEXITCODE)" }
    $tools = Join-Path $env:USERPROFILE '.dotnet\tools'
    if (-not (($env:PATH -split ';') -contains $tools)) {
        $env:PATH = "$tools;$env:PATH"
    }
    $installed = Get-WixVersion
    if ($installed -ne $WixVersion) {
        throw "Expected WiX $WixVersion, found '$installed'"
    }
}

$extensions = @('WixToolset.UI.wixext', 'WixToolset.Util.wixext') |
    ForEach-Object { "$_/$WixVersion" }

foreach ($ext in $extensions) {
    # `wix extension list -g <id>/<version>` prints "<id> <version>" when it
    # is cached, with " (damaged)" when its files are missing; anything else
    # (nothing, damaged, unparsable) just adds it again.
    $id, $version = $ext -split '/', 2
    $listed = (& wix extension list -g $ext | Out-String)
    $present = ($listed -split "`r?`n") | Where-Object { $_.Trim() -eq "$id $version" }
    if (-not $present) {
        Write-Host "Adding WiX extension $ext..."
        & wix extension add -g $ext
        if ($LASTEXITCODE -ne 0) { throw "wix extension add $ext failed ($LASTEXITCODE)" }
    }
}

$root = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$exePath = (Resolve-Path $Exe).Path

Write-Host "Building $Output (version $msiVersion, $wixArch) from $exePath"
& wix build (Join-Path $root 'windows\mbr.wxs') `
    -arch $wixArch `
    -ext $extensions[0] `
    -ext $extensions[1] `
    -d "Version=$msiVersion" `
    -d "ExePath=$exePath" `
    -d "IconPath=$(Join-Path $root 'windows\mbr.ico')" `
    -d "LicensePath=$(Join-Path $root 'LICENSE')" `
    -o $Output
if ($LASTEXITCODE -ne 0) { throw "wix build failed ($LASTEXITCODE)" }

Get-Item $Output | Format-Table Name, Length
