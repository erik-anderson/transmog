$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
$repositoryRoot = Split-Path -Parent $PSScriptRoot
$denyRoot = Join-Path $repositoryRoot '.tools\cargo-deny\0.22.3'
New-Item -ItemType Directory -Force -Path $denyRoot | Out-Null
$denyArchive = Join-Path $denyRoot 'cargo-deny.tar.gz'
Invoke-WebRequest -Uri 'https://github.com/EmbarkStudios/cargo-deny/releases/download/0.22.3/cargo-deny-0.22.3-x86_64-pc-windows-msvc.tar.gz' -OutFile $denyArchive
if ((Get-FileHash -LiteralPath $denyArchive -Algorithm SHA256).Hash -ne '244CE1116E926A0C16DEC32FFFCAAC92F6580C14768C8609C3BE6861291D724C') { throw 'cargo-deny checksum mismatch.' }
& tar -xzf $denyArchive -C $denyRoot
if ($LASTEXITCODE -ne 0) { throw 'cargo-deny extraction failed.' }
$denyBinary = @(Get-ChildItem -LiteralPath $denyRoot -Filter 'cargo-deny.exe' -File -Recurse)
if ($denyBinary.Count -ne 1) { throw 'Expected one cargo-deny binary.' }
$env:PATH = $denyBinary[0].DirectoryName + ';' + $env:PATH
if ($env:GITHUB_PATH) { $denyBinary[0].DirectoryName | Add-Content -LiteralPath $env:GITHUB_PATH -Encoding utf8NoBOM }
Write-Host 'Verified cargo-deny 0.22.3 for the release policy gate.'
