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

$chromeArgs = @(
    "--remote-debugging-port=$Port",
    "--user-data-dir=$ProfileDir",
    "--no-first-run",
    "--no-default-browser-check",
    $Url
)

Write-Host "Launching Chrome for gemini-web-acp..." -ForegroundColor Cyan
Write-Host "  Executable : $ChromePath"
Write-Host "  ProfileDir : $ProfileDir"
Write-Host "  CDP URL    : http://127.0.0.1:$Port"
Write-Host "  Start URL  : $Url"

Start-Process -FilePath $ChromePath -ArgumentList $chromeArgs | Out-Null

Write-Host ""
Write-Host "Done! Sign in to Gemini Web in the opened Chrome window (only needed once), then run:" -ForegroundColor Green
Write-Host "  .\target\release\gemini-web-acp.exe doctor"
