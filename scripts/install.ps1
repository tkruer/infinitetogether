<#
  Installs InfiniteTogether into BioShock Infinite. Adds files only; never modifies game files.
  - Copies dinput8.dll (+ .pdb) into <GameDir>\Binaries\Win32: from the script's own folder
    (release zip), else from target\i686-pc-windows-msvc\release (dev checkout).
  - Finds the game in any Steam library unless -GameDir is given.
  - If a dinput8.dll already exists there that is not ours (e.g. ReShade/ASI loader), it is
    moved to dinput8_chain.dll (our proxy forwards to it) and backed up as
    dinput8.dll.infinitetogether.bak.
  - Writes InfiniteTogether.install.json so uninstall.ps1 can undo exactly what was done.
#>
param(
  [string]$GameDir = '',
  [string]$BuildDir = ''
)
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'common.ps1')

if (-not $BuildDir) {
  $BuildDir = if (Test-Path (Join-Path $PSScriptRoot 'dinput8.dll')) { $PSScriptRoot }
              else { Join-Path $PSScriptRoot '..\target\i686-pc-windows-msvc\release' }
}
$GameDir = Find-GameDir $GameDir

$bin = Join-Path $GameDir 'Binaries\Win32'
$exe = Join-Path $bin 'BioShockInfinite.exe'
if (-not (Test-Path $exe)) { throw "BioShockInfinite.exe not found in $bin" }
$src = Join-Path $BuildDir 'dinput8.dll'
if (-not (Test-Path $src)) { throw "Build output not found: $src (run 'cargo build --release' first)" }
Assert-GameClosed
# Files from a downloaded zip carry the internet "Mark of the Web"; clear it on what we copy.
Get-ChildItem $BuildDir -Filter 'dinput8.*' | Unblock-File -ErrorAction SilentlyContinue

$manifestPath = Join-Path $bin 'InfiniteTogether.install.json'
$target = Join-Path $bin 'dinput8.dll'
$manifest = if (Test-Path $manifestPath) { Get-Content $manifestPath -Raw | ConvertFrom-Json } else { $null }

$chainPath = Join-Path $bin 'dinput8_chain.dll'
$bakPath = "$target.infinitetogether.bak"
$files = @('dinput8.dll', 'dinput8.pdb', 'InfiniteTogether.log', 'InfiniteTogether.ini',
           'NameDump.txt', 'ObjectDump.txt', 'ClassDump.txt')
function Write-Manifest([bool]$chained) {
  @{
    installedUtc = (Get-Date).ToUniversalTime().ToString('o')
    chained      = $chained
    files        = $files
  } | ConvertTo-Json | Set-Content $manifestPath -Encoding utf8
}
function Test-IsOurDll($path) {  # any InfiniteTogether build carries its name as a string
  [Text.Encoding]::ASCII.GetString([IO.File]::ReadAllBytes($path)).Contains('InfiniteTogether')
}
function Test-SameFile($a, $b) {
  (Get-FileHash $a -Algorithm SHA256).Hash -eq (Get-FileHash $b -Algorithm SHA256).Hash
}

$chained = $false
if ($manifest) {
  $chained = [bool]$manifest.chained
} elseif ((Test-Path $chainPath) -or (Test-Path $bakPath)) {
  # No manifest, but leftovers of an earlier chained install that was interrupted before
  # the manifest was written: the original DLL is already in dinput8_chain.dll / .bak.
  if ((Test-Path $target) -and -not (Test-IsOurDll $target) -and
      -not ((Test-Path $bakPath) -and (Test-SameFile $target $bakPath))) {
    throw "dinput8.dll, dinput8_chain.dll and/or $bakPath all exist and dinput8.dll is not " +
          'InfiniteTogether. Sort this out by hand (keep the original dinput8.dll) and retry.'
  }
  if ((Test-Path $bakPath) -and -not (Test-Path $chainPath)) { Copy-Item $bakPath $chainPath }
  $chained = $true
  Write-Host 'Resuming an earlier interrupted install (original dinput8.dll kept as dinput8_chain.dll)'
} elseif (Test-Path $target) {
  # A foreign dinput8.dll (e.g. ReShade / ASI loader): keep it working by chain-loading it,
  # and keep a pristine backup. The manifest is written FIRST, so an interruption after this
  # point still lets uninstall.ps1 restore the original.
  Write-Manifest $true
  Copy-Item $target $bakPath
  Move-Item $target $chainPath
  $chained = $true
  Write-Host 'Existing dinput8.dll moved to dinput8_chain.dll (backup: dinput8.dll.infinitetogether.bak)'
}

Copy-Item $src $target -Force
$pdb = Join-Path $BuildDir 'dinput8.pdb'
if (Test-Path $pdb) { Copy-Item $pdb (Join-Path $bin 'dinput8.pdb') -Force }

Write-Manifest $chained

Write-Host "Installed to $bin"
Write-Host "Log will be written to $(Join-Path $bin 'InfiniteTogether.log')"
