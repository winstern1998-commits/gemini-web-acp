param(
    [string]$BinaryPath = (Join-Path (Split-Path -Parent $PSScriptRoot) "target\release\gemini-web-acp.exe")
)

$ErrorActionPreference = "Stop"

if (-not (Test-Path $BinaryPath)) {
    throw "Binary not found at '$BinaryPath'. Run 'cargo build --release' first."
}

Write-Host "1. Checking --version..." -ForegroundColor Cyan
$ver = & $BinaryPath --version
Write-Host "   Output: $ver"
if ($ver -notmatch '^0\.68\.0') {
    throw "Unexpected --version output: $ver"
}

Write-Host "2. Running ACP v1 stdio smoke test (--mock)..." -ForegroundColor Cyan
$tempDir = Join-Path $env:TEMP ("gemini-web-acp-smoke-" + [guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Force -Path $tempDir | Out-Null

$proc = $null
$stderrTask = $null
try {
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $BinaryPath
    $psi.Arguments = "--acp --approval-mode default --mock --data-dir `"$tempDir`""
    $psi.UseShellExecute = $false
    $psi.RedirectStandardInput = $true
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $psi.CreateNoWindow = $true
    $psi.EnvironmentVariables["GEMINI_WEB_ACP_MOCK_DELAY_MS"] = "15"

    $proc = [System.Diagnostics.Process]::Start($psi)
    # Drain stderr asynchronously so the Windows pipe buffer can never fill and deadlock
    $stderrTask = $proc.StandardError.ReadToEndAsync()

    function Send-Rpc($obj) {
        $json = $obj | ConvertTo-Json -Depth 10 -Compress
        $proc.StandardInput.WriteLine($json)
        $proc.StandardInput.Flush()
    }

    function Read-UntilId([int]$targetId) {
        $notifs = @()
        while ($true) {
            $line = $proc.StandardOutput.ReadLine()
            if ($null -eq $line) {
                throw "Unexpected EOF while waiting for id=$targetId"
            }
            $msg = $line | ConvertFrom-Json
            if ($null -ne $msg.id -and [int]$msg.id -eq $targetId) {
                return @{ Notifications = $notifs; Response = $msg }
            }
            $notifs += $msg
        }
    }

    Send-Rpc @{ jsonrpc = "2.0"; id = 1; method = "initialize"; params = @{ protocolVersion = 1 } }
    $init = Read-UntilId 1
    Write-Host "   initialize OK (protocolVersion=$($init.Response.result.protocolVersion))"

    Send-Rpc @{ jsonrpc = "2.0"; id = 2; method = "session/new"; params = @{ cwd = (Get-Location).Path; mcpServers = @() } }
    $newSess = Read-UntilId 2
    $sid = $newSess.Response.result.sessionId
    Write-Host "   session/new OK (sessionId=$sid, defaultModel=$($newSess.Response.result.configOptions[0].currentValue))"

    Send-Rpc @{ jsonrpc = "2.0"; id = 3; method = "session/set_config_option"; params = @{ sessionId = $sid; configId = "model"; value = "carbon" } }
    $setCfg = Read-UntilId 3
    Write-Host "   session/set_config_option OK (currentValue=$($setCfg.Response.result.configOptions[0].currentValue))"

    Send-Rpc @{
        jsonrpc = "2.0"
        id = 4
        method = "session/prompt"
        params = @{
            sessionId = $sid
            prompt = @(
                @{ type = "text"; text = "Smoke test prompt from PowerShell" }
            )
        }
    }
    $promptRes = Read-UntilId 4
    $thoughtCount = ($promptRes.Notifications | Where-Object { $_.params.update.sessionUpdate -eq "agent_thought_chunk" }).Count
    $msgCount = ($promptRes.Notifications | Where-Object { $_.params.update.sessionUpdate -eq "agent_message_chunk" }).Count
    Write-Host "   session/prompt OK (stopReason=$($promptRes.Response.result.stopReason), thoughts=$thoughtCount, messageChunks=$msgCount)"

    Send-Rpc @{ jsonrpc = "2.0"; id = 5; method = "session/load"; params = @{ sessionId = $sid } }
    $loadRes = Read-UntilId 5
    Write-Host "   session/load OK (replayed=$($loadRes.Notifications.Count) notifications, model=$($loadRes.Response.result.configOptions[0].currentValue))"

    $proc.StandardInput.Close()
    if (-not $proc.WaitForExit(5000)) {
        throw "Process (PID=$($proc.Id)) did not exit within 5000ms after closing stdin!"
    }
    if ($proc.ExitCode -ne 0) {
        $stderrText = if ($null -ne $stderrTask) { $stderrTask.GetAwaiter().GetResult() } else { "" }
        throw "Process exited with non-zero code $($proc.ExitCode). Stderr:`n$stderrText"
    }

    Write-Host "   stdin EOF clean exit OK (exitCode=$($proc.ExitCode))"
    Write-Host ""
    Write-Host "ACP v1 mock smoke test PASSED!" -ForegroundColor Green
}
finally {
    if ($null -ne $proc) {
        try {
            if (-not $proc.HasExited) {
                $proc.Kill()
                $proc.WaitForExit(3000) | Out-Null
            }
        }
        catch {
            # Best-effort cleanup so no zombie process can linger
        }
        finally {
            $proc.Dispose()
        }
    }
    Remove-Item -Recurse -Force -ErrorAction SilentlyContinue $tempDir
}
