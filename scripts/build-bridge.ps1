# Builds the bridge and the session reader and installs them in .local\bin.
# A running bridge is stopped for the copy and started again afterwards.
$ErrorActionPreference = 'Stop'
$projectRoot = Split-Path -Parent $PSScriptRoot
$native = Join-Path $projectRoot 'native'
cargo build --release --manifest-path (Join-Path $native 'Cargo.toml')
if ($LASTEXITCODE -ne 0) { throw 'cargo build failed.' }

$bin = Join-Path $projectRoot '.local\bin'
New-Item -ItemType Directory -Force -Path $bin | Out-Null
$bridgePath = Join-Path $bin 'wired-bridge.exe'
$running = Get-CimInstance Win32_Process -Filter "Name = 'wired-bridge.exe'" | Where-Object { $_.ExecutablePath -eq $bridgePath }
if ($running) {
  & (Join-Path $PSScriptRoot 'stop-bridge.ps1') -Disable
  foreach ($i in 1..20) {
    if (-not (Get-Process -Id $running.ProcessId -ErrorAction SilentlyContinue)) { break }
    Start-Sleep -Milliseconds 250
  }
}
foreach ($name in 'wired-bridge.exe', 'wired-reader.exe') {
  Copy-Item (Join-Path $native "target\release\$name") $bin -Force
}
Write-Output "Installed the bridge in $bin."
if ($running) { & (Join-Path $PSScriptRoot 'start-bridge.ps1') }
