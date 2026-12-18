# SPDX-License-Identifier: GPL-3.0-only

# Builds and runs qdwc-session from a copy of the binary, so a running session never locks the
# build output (Cargo cannot replace target\debug\qdwc-session.exe while it runs).
#
# The copy keeps one path: Windows Firewall asks to allow an executable once per path, and the
# session listens on UDP for WebRTC.
#
#   .\run.ps1 https://host.example:8090/vm/<uuid>/
#   .\run.ps1 https://host.example:8090/vm/<uuid>/ -NoCameras    (cameras kept on this machine)
#   .\run.ps1 https://host.example:8090/vm/<uuid>/ -SingleMonitor (full screen on one monitor)
#   .\run.ps1 https://host.example:8090/vm/<uuid>/ -Usb id:1050:0407 (USB devices given to the guest)
param([Parameter(Mandatory = $true)][string]$Url, [switch]$NoCameras, [switch]$SingleMonitor, [string]$Usb = "")

# Cargo and the session write their progress and their log on stderr: PowerShell 5.1 turns
# each such line into an error when stderr is redirected (`2>&1 | Select-String print`), which
# "Stop" would make fatal. Failures are told by exit codes.
$ErrorActionPreference = "Continue"
Set-Location $PSScriptRoot
cargo build -p qdwc-session
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

$dir = Join-Path $PSScriptRoot "target\run"
$copy = Join-Path $dir "qdwc-session.exe"
New-Item -ItemType Directory -Force $dir | Out-Null
try {
    Copy-Item "target\debug\qdwc-session.exe" $copy -Force -ErrorAction Stop
} catch {
    Write-Error "A session started by run.ps1 is still running: close it first ($copy is in use)."
    exit 1
}
$arguments = @()
if ($NoCameras) { $arguments += "--no-cameras" }
if ($SingleMonitor) { $arguments += "--single-monitor" }
if ($Usb) { $arguments += "--usb", $Usb }
& $copy @arguments $Url
