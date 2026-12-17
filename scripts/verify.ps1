# One-command acceptance for the hot-reload core.
#
#   powershell -NoProfile -ExecutionPolicy Bypass -File scripts/verify.ps1
#   $env:HOTSPIKE_RELOADS = 100; ... verify.ps1      # 100-reload soak
#   $env:HOTSPIKE_WATCH = 'poll'; ... verify.ps1     # polling soak
#
# Extra arguments are passed to the harness.
[CmdletBinding()]
param([Parameter(ValueFromRemainingArguments = $true)][string[]]$HarnessArgs)
$ErrorActionPreference = 'Stop'
Set-Location (Split-Path -Parent $PSScriptRoot)

cargo test -p host
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
cargo build -p host -p measure
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

$measure = Join-Path (Get-Location) 'target\debug\measure.exe'
& $measure @HarnessArgs
exit $LASTEXITCODE
