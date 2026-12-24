param(
    [int]$Port = 9222,
    [string]$ProfileDir = (Join-Path $env:LOCALAPPDATA "gemini-web-acp\chrome-profile"),
    [string]$ChromePath = "",
    [string]$Url = "https://gemini.google.com/app",
    [switch]$Background
)

$ErrorActionPreference = "Stop"

if ([string]::IsNullOrWhiteSpace($ChromePath)) {
    $candidates = @(
        (Join-Path $env:ProgramFiles "Google\Chrome\Application\chrome.exe"),
        (Join-Path ${env:ProgramFiles(x86)} "Google\Chrome\Application\chrome.exe"),
        (Join-Path $env:LOCALAPPDATA "Google\Chrome\Application\chrome.exe"),
        (Join-Path $env:ProgramFiles "Microsoft\Edge\Application\msedge.exe"),
        (Join-Path ${env:ProgramFiles(x86)} "Microsoft\Edge\Application\msedge.exe")
    ) | Where-Object { $_ -and (Test-Path $_) }

    if ($candidates.Count -eq 0) {
        throw "Could not find Chrome or Edge automatically. Please pass -ChromePath '<path-to-chrome.exe>'."
    }
    $ChromePath = $candidates[0]
}

if (-not (Test-Path $ChromePath)) {
    throw "Chrome executable not found: $ChromePath"
}

New-Item -ItemType Directory -Force -Path $ProfileDir | Out-Null

# Persist active CDP URL to %LOCALAPPDATA%\gemini-web-acp\config.json so Orca picks it up automatically
$dataDir = Split-Path -Parent $ProfileDir
if ([string]::IsNullOrWhiteSpace($dataDir)) {
    $dataDir = Join-Path $env:LOCALAPPDATA "gemini-web-acp"
}
New-Item -ItemType Directory -Force -Path $dataDir | Out-Null
$configPath = Join-Path $dataDir "config.json"
$cdpUrl = "http://127.0.0.1:$Port"
$cfgObj = @{}
if (Test-Path $configPath) {
    try {
        $existing = Get-Content -Raw $configPath | ConvertFrom-Json
        foreach ($p in $existing.PSObject.Properties) {
            $cfgObj[$p.Name] = $p.Value
        }
    } catch {
        $cfgObj = @{}
    }
}
$cfgObj["cdp_url"] = $cdpUrl
$cfgObj | ConvertTo-Json -Depth 5 | Set-Content -Path $configPath -Encoding UTF8

$quotedProfile = if ($ProfileDir -match '\s') { "`"$ProfileDir`"" } else { $ProfileDir }
$chromeArgs = @(
    "--remote-debugging-port=$Port",
    "--user-data-dir=$quotedProfile",
    "--no-first-run",
    "--no-default-browser-check",
    "--disable-backgrounding-occluded-windows",
    "--disable-renderer-backgrounding",
    "--disable-background-timer-throttling",
    "--disable-features=CalculateNativeWinOcclusion",
    $Url
)

Write-Host "Launching Chrome for gemini-web-acp..." -ForegroundColor Cyan
Write-Host "  Executable : $ChromePath"
Write-Host "  ProfileDir : $ProfileDir"
Write-Host "  CDP URL    : $cdpUrl"
Write-Host "  Config     : $configPath"
Write-Host "  Start URL  : $Url"
if ($Background) {
    Write-Host "  Mode       : Background (off-taskbar once CDP is ready)"
}

Start-Process -FilePath $ChromePath -ArgumentList $chromeArgs | Out-Null

# Wait briefly for Chrome CDP endpoint to start listening
$ready = $false
$browserName = ""
for ($i = 0; $i -lt 20; $i++) {
    Start-Sleep -Milliseconds 500
    try {
        $resp = Invoke-WebRequest -Uri "http://127.0.0.1:$Port/json/version" -UseBasicParsing -TimeoutSec 2
        if ($resp.StatusCode -eq 200) {
            $meta = $resp.Content | ConvertFrom-Json
            $browserName = $meta.Browser
            $ready = $true
            break
        }
    } catch {
        # Keep polling until Chrome binds the port
    }
}

Write-Host ""
if ($ready) {
    Write-Host "CDP is READY ($browserName) at $cdpUrl" -ForegroundColor Green
    if ($Background) {
        $binPath = Join-Path (Split-Path -Parent $PSScriptRoot) "target\release\gemini-web-acp.exe"
        if (Test-Path $binPath) {
            Start-Sleep -Milliseconds 500
            & $binPath hide-chrome --cdp-url $cdpUrl --data-dir $dataDir
        } else {
            Write-Host "Warning: binary not found at $binPath; build release or run 'gemini-web-acp hide-chrome' manually." -ForegroundColor Yellow
        }
    }
} else {
    Write-Host "Warning: Chrome was launched, but $cdpUrl/json/version did not respond within 10s." -ForegroundColor Yellow
    Write-Host "Check whether port $Port is already in use by another process or try a different -Port value." -ForegroundColor Yellow
}

Write-Host "Sign in to Gemini Web in the opened Chrome window (only needed once), then run:" -ForegroundColor Green
if ($Port -ne 9222) {
    Write-Host "  .\target\release\gemini-web-acp.exe doctor --cdp-url $cdpUrl"
} else {
    Write-Host "  .\target\release\gemini-web-acp.exe doctor"
}
