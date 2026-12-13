<#
  Runs `cargo build --release` and makes dist\InfiniteTogether-<version>.zip for the other player's PC:
  the DLL + PDB, the install / uninstall / firewall scripts, double-click .cmd wrappers and
  README.txt. Prints the SHA-256 of the DLL and the zip so both PCs can be compared.
#>
param([string]$Cargo = 'cargo')
$ErrorActionPreference = 'Stop'
$root = Resolve-Path (Join-Path $PSScriptRoot '..')

Push-Location $root
try { & $Cargo build --release } finally { Pop-Location }
if ($LASTEXITCODE -ne 0) { throw 'Build failed' }

# The mod version is the workspace version in Cargo.toml (src/version.rs reads it).
$ver = [regex]::Match((Get-Content (Join-Path $root 'Cargo.toml') -Raw),
                      '(?m)^version = "([0-9.]+)"').Groups[1].Value
if (-not $ver) { throw 'version not found in Cargo.toml' }

$dist = Join-Path $root 'dist'
$stage = Join-Path $dist "InfiniteTogether-$ver"
$zip = "$stage.zip"
if (Test-Path $stage) { Remove-Item $stage -Recurse -Force }
if (Test-Path $zip) { Remove-Item $zip -Force }
New-Item -ItemType Directory -Force $stage | Out-Null

$rel = Join-Path $root 'target\i686-pc-windows-msvc\release'
Copy-Item (Join-Path $rel 'dinput8.dll'), (Join-Path $rel 'dinput8.pdb') $stage
foreach ($f in 'common.ps1', 'install.ps1', 'uninstall.ps1', 'firewall.ps1', 'Install.cmd', 'Uninstall.cmd', 'Firewall.cmd') {
  Copy-Item (Join-Path $PSScriptRoot $f) $stage
}
(Get-Content (Join-Path $PSScriptRoot 'README-package.txt') -Raw).Replace('{VERSION}', $ver) |
  Set-Content (Join-Path $stage 'README.txt') -Encoding utf8

Compress-Archive -Path (Join-Path $stage '*') -DestinationPath $zip
$dllHash = (Get-FileHash (Join-Path $stage 'dinput8.dll') -Algorithm SHA256).Hash
$zipHash = (Get-FileHash $zip -Algorithm SHA256).Hash
Write-Host "Package: $zip"
Write-Host "  dinput8.dll SHA-256: $dllHash"
Write-Host "  zip         SHA-256: $zipHash"
