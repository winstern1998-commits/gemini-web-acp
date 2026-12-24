param(
    [string]$CdpUrl = "",
    [string]$BinaryPath = (Join-Path (Split-Path -Parent $PSScriptRoot) "target\release\gemini-web-acp.exe")
)

$ErrorActionPreference = "Stop"
if (-not (Test-Path $BinaryPath)) {
    throw "Binary not found at '$BinaryPath'. Run 'cargo build --release' first."
}

$argsList = @("hide-chrome")
if (-not [string]::IsNullOrWhiteSpace($CdpUrl)) {
    $argsList += @("--cdp-url", $CdpUrl)
}
& $BinaryPath @argsList
exit $LASTEXITCODE
