[CmdletBinding()]
param([switch]$VerifyDownloadsOnly)

$ErrorActionPreference = 'Stop'
$repositoryRoot = Split-Path -Parent $PSScriptRoot
$downloadsRoot = Join-Path $repositoryRoot '.tools/downloads'
$installation = Join-Path $repositoryRoot '.tools/msvc-18.13.1'
$version = '14.52.37025'
$bootstrapper = Join-Path $downloadsRoot 'vs_BuildTools-18.13.1.exe'
$expectedHash = '28426B5F52CC45337C18ABF02DC712AD6A95FF2DD409B885AE82988267954E78'
# Fixed-version bootstrapper from Microsoft's Visual Studio release history.
# Its catalog, rather than the runner image's rolling Latest component, selects
# the headers, CRT libraries and native linker for both architectures.
$url = 'https://download.visualstudio.microsoft.com/download/pr/18746c57-ad0d-4e09-afa4-bf2531c3244f/28426b5f52cc45337c18abf02dc712ad6a95ff2dd409b885ae82988267954e78/vs_BuildTools.exe'
New-Item -ItemType Directory -Force -Path $downloadsRoot | Out-Null
if (-not (Test-Path -LiteralPath $bootstrapper)) {
    Invoke-WebRequest -Uri $url -OutFile $bootstrapper
}
if ((Get-FileHash -LiteralPath $bootstrapper -Algorithm SHA256).Hash -cne $expectedHash) {
    throw 'Fixed MSVC bootstrapper SHA-256 mismatch.'
}
$signature = Get-AuthenticodeSignature -LiteralPath $bootstrapper
if ($signature.Status -ne 'Valid' -or $signature.SignerCertificate.Subject -notmatch '(^|, )O=Microsoft Corporation(,|$)') {
    throw 'Fixed MSVC bootstrapper must have a valid Microsoft signature.'
}
if ($VerifyDownloadsOnly) { return }

$toolset = Join-Path $installation "VC/Tools/MSVC/$version"
if (-not (Test-Path -LiteralPath $toolset)) {
    # Both target libraries are needed on x64 producers; ARM64 hosts use native
    # tools from the same fixed catalog. Install privately, without updating the
    # image's Visual Studio installation or following its moving channel.
    $arguments = @('--quiet', '--wait', '--norestart', '--nocache',
        '--installPath', ('"' + $installation + '"'),
        # These Latest components belong to the fixed 18.13.1 catalog, not the
        # rolling runner catalog, and include the generic vcvarsall entry point.
        '--add', 'Microsoft.VisualStudio.Component.VC.Tools.x86.x64',
        '--add', 'Microsoft.VisualStudio.Component.VC.Tools.ARM64')
    $process = Start-Process -FilePath $bootstrapper -ArgumentList $arguments -WindowStyle Hidden -Wait -PassThru
    if ($process.ExitCode -notin @(0, 3010)) {
        throw "Fixed MSVC installation failed: $($process.ExitCode)"
    }
}
$installedToolsets = @(Get-ChildItem -LiteralPath (Join-Path $installation 'VC/Tools/MSVC') -Directory)
if ($installedToolsets.Count -ne 1 -or $installedToolsets[0].Name -cne $version) {
    throw 'Fixed MSVC installation contains an unexpected toolset; GN selects the newest directory.'
}
$defaultVersionFile = Join-Path $installation 'VC/Auxiliary/Build/Microsoft.VCToolsVersion.default.txt'
if ((Get-Content -LiteralPath $defaultVersionFile -Raw).Trim() -cne $version -or
        -not (Test-Path -LiteralPath (Join-Path $installation 'VC/Auxiliary/Build/vcvarsall.bat') -PathType Leaf)) {
    throw 'Fixed MSVC default toolset or vcvarsall entry point differs.'
}
foreach ($relative in @('include/vcruntime.h', 'include/yvals_core.h',
        'lib/x64/libcmt.lib', 'lib/x64/msvcrt.lib', 'lib/x64/vcruntime.lib',
        'lib/arm64/libcmt.lib', 'lib/arm64/msvcrt.lib', 'lib/arm64/vcruntime.lib')) {
    if (-not (Test-Path -LiteralPath (Join-Path $toolset $relative) -PathType Leaf)) {
        throw "Fixed MSVC profile is incomplete: $relative"
    }
}
$hostTools = if ([Runtime.InteropServices.RuntimeInformation]::OSArchitecture -eq [Runtime.InteropServices.Architecture]::Arm64) { 'Hostarm64/arm64' } else { 'Hostx64/x64' }
if (-not (Test-Path -LiteralPath (Join-Path $toolset "bin/$hostTools/link.exe") -PathType Leaf)) {
    throw 'Fixed MSVC native linker is missing.'
}
Write-Host "Verified fixed MSVC $version from Visual Studio Build Tools 18.13.1."
$files = @{}
foreach ($file in @(Get-ChildItem -LiteralPath (Join-Path $toolset 'include') -File | Where-Object Name -In @('vcruntime.h', 'yvals_core.h')) +
        @(Get-Item -LiteralPath (Join-Path $toolset "bin/$hostTools/link.exe"))) {
    $files[[IO.Path]::GetRelativePath($toolset, $file.FullName)] = (Get-FileHash -LiteralPath $file.FullName -Algorithm SHA256).Hash.ToLowerInvariant()
}
$report = Join-Path $repositoryRoot 'artifacts/windows-msvc.json'
New-Item -ItemType Directory -Force -Path (Split-Path -Parent $report) | Out-Null
@{ Version = $version; Distribution = '18.13.1'; BootstrapperSha256 = $expectedHash.ToLowerInvariant();
    Installation = $installation; HostTools = $hostTools; Files = $files } |
    ConvertTo-Json -Depth 5 | Set-Content -LiteralPath $report -Encoding utf8
