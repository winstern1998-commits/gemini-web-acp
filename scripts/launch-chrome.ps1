param(
    [int]$Port = 9222,
    [string]$ProfileDir = (Join-Path $env:LOCALAPPDATA "gemini-web-acp\chrome-profile"),
    [string]$ChromePath = "",
    [string]$Url = "https://gemini.google.com/app"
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
    $Url
)

Write-Host "Launching Chrome for gemini-web-acp..." -ForegroundColor Cyan
Write-Host "  Executable : $ChromePath"
Write-Host "  ProfileDir : $ProfileDir"
Write-Host "  CDP URL    : $cdpUrl"
Write-Host "  Config     : $configPath"
Write-Host "  Start URL  : $Url"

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
    Write-Host "CDP is READY ($browserName) at http://127.0.0.1:$Port" -ForegroundColor Green
} else {
    Write-Host "Warning: Chrome was launched, but http://127.0.0.1:$Port/json/version did not respond within 10s." -ForegroundColor Yellow
    Write-Host "Check whether port $Port is already in use by another process or try a different -Port value." -ForegroundColor Yellow
}

Write-Host "Sign in to Gemini Web in the opened Chrome window (only needed once), then run:" -ForegroundColor Green
if ($Port -ne 9222) {
    Write-Host "  .\target\release\gemini-web-acp.exe doctor --cdp-url http://127.0.0.1:$Port"
} else {
    Write-Host "  .\target\release\gemini-web-acp.exe doctor"
}
