# installed by atum
# managed by atum; reinstalling or updating the integration overwrites this file.
# add custom hooks beside this file instead of editing it.
# ATUM_INTEGRATION_ID=codex
# ATUM_INTEGRATION_VERSION=11

param([string]$Action = "")

if ($Action -ne "session") { exit 0 }
if ($env:ATUM_ENV -ne "1") { exit 0 }
if ([string]::IsNullOrWhiteSpace($env:ATUM_PANE_ID)) { exit 0 }

# Read hook input as raw bytes so UTF-8 payloads decode correctly even when the
# console input code page is not UTF-8 (for example CP949 on Korean Windows).
$stdinReader = New-Object System.IO.StreamReader([Console]::OpenStandardInput(), [System.Text.Encoding]::UTF8)
$inputText = $stdinReader.ReadToEnd()
try {
    $payload = if ([string]::IsNullOrWhiteSpace($inputText)) { $null } else { $inputText | ConvertFrom-Json }
} catch {
    exit 0
}

if ($payload.hook_event_name -and $payload.hook_event_name -ne "SessionStart") { exit 0 }

$sessionId = $payload.session_id
if ([string]::IsNullOrWhiteSpace($sessionId)) { exit 0 }
if ([string]::IsNullOrWhiteSpace($payload.transcript_path)) { exit 0 }
if (-not [string]::IsNullOrWhiteSpace($env:CODEX_THREAD_ID) -and $env:CODEX_THREAD_ID -ne $sessionId) { exit 0 }

# A shared app-server can retain the pane environment of its first client.
# Only a hook running beneath this pane's foreground TUI can vouch for a file.
function Test-PaneCodexAncestor([string]$AtumBin) {
    try {
        $reply = & $AtumBin pane process-info --pane $env:ATUM_PANE_ID 2>$null | ConvertFrom-Json
        $foreground = @($reply.result.process_info.foreground_processes | ForEach-Object { $_.pid })
        $parent = $PID
        for ($depth = 0; $parent -gt 0 -and $depth -lt 16; $depth++) {
            $entry = Get-CimInstance Win32_Process -Filter "ProcessId=$parent" -Property ProcessId,ParentProcessId,Name,CommandLine -ErrorAction Stop
            if ($null -eq $entry) { return $false }
            if ($entry.Name -match '^codex(?:\.exe)?$') {
                if ($entry.CommandLine -match '(?:^|\s)app-server(?:\s|$)') { return $false }
                if ($foreground -contains $entry.ProcessId) { return $true }
            }
            $parent = $entry.ParentProcessId
        }
    } catch {}
    return $false
}

$seq = [DateTimeOffset]::UtcNow.Ticks
$atum = if ([string]::IsNullOrWhiteSpace($env:ATUM_BIN_PATH)) { "atum" } else { $env:ATUM_BIN_PATH }
try {
    $args = @(
        "pane",
        "report-agent-session",
        $env:ATUM_PANE_ID,
        "--source",
        "atum:codex",
        "--agent",
        "codex",
        "--seq",
        "$seq",
        "--agent-session-id",
        "$sessionId"
    )
    if (Test-PaneCodexAncestor $atum) {
        $args += @("--agent-session-path", "$($payload.transcript_path)")
    }
    if ($payload.hook_event_name -eq "SessionStart" -and $payload.source -is [string] -and -not [string]::IsNullOrWhiteSpace($payload.source)) {
        $args += @("--session-start-source", "$($payload.source)")
    }
    & $atum @args 2>$null | Out-Null
} catch {
}
