[CmdletBinding()]
param([switch]$VerifyDownloadsOnly)

$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
$repositoryRoot = Split-Path -Parent $PSScriptRoot
$toolsRoot = Join-Path $repositoryRoot '.tools'
$downloadsRoot = Join-Path $toolsRoot 'downloads'

# Official release distributions, matched to the supported Windows build profile.
# GitHub release asset digests were checked when these pins were introduced.
# NASM's digest was calculated from its official HTTPS release distribution.
$nativeTools = @(
    @{
        Name = 'LLVM'; Version = '23.1.7'; Kind = 'tar'; Destination = 'llvm-23.1.7'
        File = 'clang+llvm-23.1.7-x86_64-pc-windows-msvc.tar.xz'
        Url = 'https://github.com/llvm/llvm-project/releases/download/llvmorg-23.1.7/clang%2Bllvm-23.1.7-x86_64-pc-windows-msvc.tar.xz'
        Sha256 = '3E54D03209F260E806A303304766CE1C8451B931F846FBFB94938416C632EAC0'
    },
    @{
        Name = 'CMake'; Version = '4.5.1'; Kind = 'zip'; Destination = 'cmake'
        File = 'cmake-4.5.1-windows-x86_64.zip'
        Url = 'https://github.com/Kitware/CMake/releases/download/v4.5.1/cmake-4.5.1-windows-x86_64.zip'
        Sha256 = 'BFE6EADB245DC8213E0D3FEEA316B520CB2AAE92F5667FFD76059BA6B05C430C'
    },
    @{
        Name = 'Ninja'; Version = '1.13.2'; Kind = 'zip'; Destination = 'ninja'
        File = 'ninja-win.zip'
        Url = 'https://github.com/ninja-build/ninja/releases/download/v1.13.2/ninja-win.zip'
        Sha256 = '07FC8261B42B20E71D1720B39068C2E14FFCEE6396B76FB7A795FB460B78DC65'
    },
    @{
        Name = 'NASM'; Version = '3.02'; Kind = 'zip'; Destination = 'nasm'
        File = 'nasm-3.02-win64.zip'
        Url = 'https://www.nasm.us/pub/nasm/releasebuilds/3.02/win64/nasm-3.02-win64.zip'
        Sha256 = '161D0BFAFF53C2F9E9F3E69FD0672323EBABAFD1268976A5CEC11BE92A19AEE7'
    }
)
$arm64Host = [Runtime.InteropServices.RuntimeInformation]::OSArchitecture -eq [Runtime.InteropServices.Architecture]::Arm64
if ($arm64Host) {
    # bindgen loads libclang into the Rust build process, so LLVM must be native.
    $nativeTools[0].File = 'clang+llvm-23.1.7-aarch64-pc-windows-msvc.tar.xz'
    $nativeTools[0].Url = 'https://github.com/llvm/llvm-project/releases/download/llvmorg-23.1.7/clang%2Bllvm-23.1.7-aarch64-pc-windows-msvc.tar.xz'
    $nativeTools[0].Sha256 = '68C706884A3F12F1946AFFCB70F1B35563324A35C0A1C4B8DAF1D50F2CB8FD9C'
    # Emulated x64 CMake makes BoringSSL select NASM x64 objects for ARM64.
    $nativeTools[1].File = 'cmake-4.5.1-windows-arm64.zip'
    $nativeTools[1].Url = 'https://github.com/Kitware/CMake/releases/download/v4.5.1/cmake-4.5.1-windows-arm64.zip'
    $nativeTools[1].Sha256 = '6782F11382941BB85C406EB3BD32A702222D8956535AE9CEC5EE77395BE2CC78'
    $nativeTools[2].File = 'ninja-winarm64.zip'
    $nativeTools[2].Url = 'https://github.com/ninja-build/ninja/releases/download/v1.13.2/ninja-winarm64.zip'
    $nativeTools[2].Sha256 = 'E52F0BDEF9DFB1003229DBD6508A508C4073FD017247002ADC66E5E806CB0391'
}

New-Item -ItemType Directory -Force -Path $downloadsRoot | Out-Null
foreach ($tool in $nativeTools) {
    $archive = Join-Path $downloadsRoot $tool.File
    if (-not (Test-Path -LiteralPath $archive)) {
        Write-Host "Downloading $($tool.Name) $($tool.Version)."
        Invoke-WebRequest -Uri $tool.Url -OutFile $archive
    }
    $actualHash = (Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash
    if ($actualHash -ne $tool.Sha256) {
        throw "$($tool.Name) archive SHA-256 mismatch: $actualHash"
    }
    Write-Host "Verified $($tool.Name) $($tool.Version): $actualHash"
    if ($VerifyDownloadsOnly) { continue }

    $destination = Join-Path $toolsRoot $tool.Destination
    New-Item -ItemType Directory -Force -Path $destination | Out-Null
    if ($tool.Kind -eq 'tar') {
        & tar -xf $archive -C $destination --strip-components=1
        if ($LASTEXITCODE -ne 0) { throw "LLVM extraction failed: $LASTEXITCODE" }
    } else {
        Expand-Archive -LiteralPath $archive -DestinationPath $destination -Force
    }
}

& (Join-Path $PSScriptRoot 'setup-windows-msvc.ps1') -VerifyDownloadsOnly:$VerifyDownloadsOnly
if ($VerifyDownloadsOnly) { return }

$windowsSdk = 'C:\Program Files (x86)\Windows Kits\10\Include\10.0.26100.0'
if (-not (Test-Path -LiteralPath $windowsSdk)) {
    throw 'The hosted runner must provide the Windows 11 SDK 10.0.26100 and Visual Studio C++ tools.'
}
. (Join-Path $PSScriptRoot 'dev-env.ps1') -Check
. (Join-Path $PSScriptRoot 'windows-release-target.ps1')
$nativeTarget = if ($arm64Host) { 'aarch64-pc-windows-msvc' } else { 'x86_64-pc-windows-msvc' }
foreach ($tool in @('clang', 'cmake', 'ninja')) {
    Assert-WindowsBinaryTarget -Path (Get-Command $tool).Source -Target $nativeTarget
}

$toolVersions = @(
    @{ Command = 'clang'; Arguments = @('--version'); Expected = '23.1.7' },
    @{ Command = 'cmake'; Arguments = @('--version'); Expected = '4.5.1' },
    @{ Command = 'ninja'; Arguments = @('--version'); Expected = '1.13.2' },
    @{ Command = 'nasm'; Arguments = @('-v'); Expected = '3.02' }
)
foreach ($toolVersion in $toolVersions) {
    $commandOutput = (& $toolVersion.Command @($toolVersion.Arguments) | Out-String).Trim()
    if ($commandOutput -notmatch ('\b' + [regex]::Escape($toolVersion.Expected) + '\b')) {
        throw "Unexpected $($toolVersion.Command) version: $commandOutput"
    }
    Write-Host ($commandOutput -split "`n" | Select-Object -First 1)
}
