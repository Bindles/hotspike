<#
.SYNOPSIS
    Supervise the hotspike host process on Windows.

.DESCRIPTION
    Starts hotspike/target/debug/host.exe, streams its stdout/stderr to both the
    console and a log, and restarts it after an unexpected exit with bounded
    exponential backoff.

    This supervisor is for failures the in-process loader cannot recover from:
    a foreign worker panic that aborts the host, a framework/host change that
    requires a process restart, or the drain bound (exit code 75: a generation
    stayed pinned past HOTSPIKE_DRAIN_KILL_MS). It is NOT a replacement for hot
    reload. Every restart loses in-memory host state and rebinds the listener.

.PARAMETER Once
    Run the host exactly once and return its exit code. Intended for smoke
    tests and CI; no restart loop is entered.

.PARAMETER Address
    Value for HOTSPIKE_ADDR. Defaults to the current HOTSPIKE_ADDR, or
    127.0.0.1:3111 when unset.

.EXAMPLE
    powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\host-supervisor.ps1

.EXAMPLE
    powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\host-supervisor.ps1 -Once

.NOTES
    Ctrl+C is treated as an intentional stop: no restart is attempted. The
    script never elevates, never kills processes by name, and only runs the
    host executable under this repository's target/debug directory.
#>
[CmdletBinding()]
param(
    [switch]$Once,
    [string]$Address = $(if ($env:HOTSPIKE_ADDR) { $env:HOTSPIKE_ADDR } else { '127.0.0.1:3111' })
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$scriptRoot = $PSScriptRoot
if (-not $scriptRoot) {
    $scriptRoot = Split-Path -Parent $MyInvocation.MyCommand.Path
}
$repoRoot = Split-Path -Parent $scriptRoot
$hostExe = Join-Path $repoRoot 'target\debug\host.exe'
$logPath = Join-Path $scriptRoot 'host-supervisor.log'
$script:stopRequested = $false

function Write-SupervisorLog {
    param([string]$Message)
    $line = '{0} {1}' -f (Get-Date).ToString('yyyy-MM-dd HH:mm:ss.fff'), $Message
    Add-Content -LiteralPath $logPath -Value $line -Encoding UTF8
    Write-Host $line
}

if (-not (Test-Path -LiteralPath $hostExe -PathType Leaf)) {
    Write-SupervisorLog "host.exe is missing; building it with cargo"
    Push-Location $repoRoot
    try {
        & cargo build -p host
        if ($LASTEXITCODE -ne 0) {
            throw "cargo build -p host failed with exit code $LASTEXITCODE"
        }
    }
    finally {
        Pop-Location
    }
}

if (-not (Test-Path -LiteralPath $hostExe -PathType Leaf)) {
    throw "host executable still missing after build: $hostExe"
}

# A console Ctrl+C is an intentional stop, not a crash. The child shares this
# console, so the console also delivers the interrupt to it. This handler is a
# best-effort marker for the loop; the OS still handles the actual interrupt.
$cancelHandler = {
    param($sender, $eventArgs)
    $script:stopRequested = $true
    Write-Host 'Stop requested (Ctrl+C); no restart will be attempted.'
}
try {
    [Console]::add_CancelKeyPress($cancelHandler)
}
catch {
    # Some non-interactive hosts do not expose a console event; Ctrl+C still
    # stops the script, and the finally block is still the cleanup path.
}

$previousAddress = $env:HOTSPIKE_ADDR
$env:HOTSPIKE_ADDR = $Address
$backoffMs = 250
$nextExitCode = 0

try {
    Write-SupervisorLog "supervising $hostExe on $Address; log: $logPath"
    while (-not $script:stopRequested) {
        $started = Get-Date
        $exitCode = 0

        $previousErrorAction = $ErrorActionPreference
        # A native program writing to stderr is not a PowerShell error. With
        # Stop, the host's own drain warning aborts the pipeline and its exit 75
        # is misreported as a crash (code 1), so the supervisor never takes the
        # restart-request branch. Keep the stream live but non-terminating.
        $ErrorActionPreference = 'Continue'
        try {
            # Direct invocation keeps the child in this console so stdout and
            # stderr stay live. Write each line to the log as UTF-8: Tee-Object
            # writes UTF-16LE on Windows PowerShell, which makes the log look
            # like binary to ordinary tools.
            & $hostExe 2>&1 | ForEach-Object {
                $line = $_.ToString()
                Write-Host $line
                Add-Content -LiteralPath $logPath -Value $line -Encoding UTF8
            }
            $exitCode = $LASTEXITCODE
        }
        catch {
            $exitCode = 1
            Write-SupervisorLog "host invocation failed: $($_.Exception.Message)"
        }
        finally {
            $ErrorActionPreference = $previousErrorAction
        }

        $elapsed = (Get-Date) - $started
        $seconds = [Math]::Round($elapsed.TotalSeconds, 2)
        Write-SupervisorLog "host exited with code $exitCode after ${seconds}s"
        if ($exitCode -eq 75) {
            Write-SupervisorLog 'host requested a restart (drain bound reached)'
        }

        if ($Once -or $script:stopRequested) {
            $nextExitCode = $exitCode
            break
        }

        if ($elapsed.TotalSeconds -ge 10) {
            $backoffMs = 250
        }

        Write-SupervisorLog "restarting in ${backoffMs}ms"
        try {
            Start-Sleep -Milliseconds $backoffMs
        }
        catch {
            # A Ctrl+C during the sleep is an intentional stop.
            $script:stopRequested = $true
            break
        }
        $backoffMs = [Math]::Min($backoffMs * 2, 5000)
    }
}
finally {
    try {
        [Console]::remove_CancelKeyPress($cancelHandler)
    }
    catch {
        # Ignore hosts without a console event.
    }
    if ($null -eq $previousAddress) {
        Remove-Item Env:HOTSPIKE_ADDR -ErrorAction SilentlyContinue
    }
    else {
        $env:HOTSPIKE_ADDR = $previousAddress
    }
    Write-SupervisorLog 'supervisor stopped'
}

exit $nextExitCode
