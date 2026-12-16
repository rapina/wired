param([switch]$Direct)
$ErrorActionPreference = 'Stop'
$projectRoot = Split-Path -Parent $PSScriptRoot
$localFolder = Join-Path $projectRoot '.local'
New-Item -ItemType Directory -Force -Path $localFolder | Out-Null
$bridgePath = Join-Path $localFolder 'bin\wired-bridge.exe'
function Get-Bridge { Get-CimInstance Win32_Process -Filter "Name = 'wired-bridge.exe'" | Where-Object { $_.ExecutablePath -eq $bridgePath } }
$running = Get-Bridge
if ($running) { Write-Output "Wired bridge is already running (PID $($running.ProcessId))."; exit 0 }
if (-not (Test-Path $bridgePath)) { throw 'The bridge is not built yet. Run scripts\build-bridge.ps1 first.' }

# Earlier versions ran the bridge under Node, which keeps the port busy.
$oldBridge = Join-Path $projectRoot 'bridge\server.mjs'
Get-CimInstance Win32_Process -Filter "Name = 'node.exe'" | Where-Object { $_.CommandLine -like "*$oldBridge*" } | ForEach-Object { Stop-Process -Id $_.ProcessId }

# When the scheduled task is installed, start through it so the bridge does not
# belong to this terminal and keeps running after the terminal closes.
$task = Get-ScheduledTask -TaskName 'Wired Bridge' -ErrorAction SilentlyContinue
if (-not $Direct -and $task) {
  if ($task.State -eq 'Disabled') { Enable-ScheduledTask -TaskName 'Wired Bridge' | Out-Null }
  Start-ScheduledTask -TaskName 'Wired Bridge'
  foreach ($i in 1..20) {
    Start-Sleep -Milliseconds 500
    $running = Get-Bridge
    if ($running) { Write-Output "Wired bridge started by the scheduled task (PID $($running.ProcessId))."; exit 0 }
  }
  throw 'The scheduled task did not start the bridge. See .local/bridge-error.log.'
}

$process = Start-Process -FilePath $bridgePath -ArgumentList '--config', ('"' + $localFolder + '"') -WorkingDirectory $projectRoot -WindowStyle Hidden -RedirectStandardOutput (Join-Path $localFolder 'bridge.log') -RedirectStandardError (Join-Path $localFolder 'bridge-error.log') -PassThru
$process.Id | Set-Content (Join-Path $localFolder 'bridge.pid')
Write-Output "Wired bridge started (PID $($process.Id))."
