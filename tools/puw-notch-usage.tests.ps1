param([string]$HookPath = (Join-Path $PSScriptRoot 'puw-notch-usage.ps1'))
$ErrorActionPreference = 'Stop'
$tokens = $null
$parseErrors = $null
[void][System.Management.Automation.Language.Parser]::ParseFile($HookPath, [ref]$tokens, [ref]$parseErrors)
if ($parseErrors.Count) { throw ($parseErrors | Out-String) }
$utf8 = New-Object System.Text.UTF8Encoding($false)
$script:checks = 0
function Assert-Equal($actual, $expected, $label) {
    if ($actual -cne $expected) { throw "$label expected [$expected], got [$actual]" }
    $script:checks++
}

$sandbox = Join-Path ([System.IO.Path]::GetTempPath()) "puw-notch-usage-$([guid]::NewGuid().ToString('N'))"
$limits = Join-Path $sandbox 'PuwNotch\claude-limits.json'

function Start-Hook([string]$payload) {
    $start = New-Object System.Diagnostics.ProcessStartInfo
    $start.FileName = 'powershell.exe'
    $start.Arguments = "-NoProfile -ExecutionPolicy Bypass -File `"$HookPath`""
    $start.UseShellExecute = $false
    $start.CreateNoWindow = $true
    $start.RedirectStandardInput = $true
    $start.RedirectStandardOutput = $true
    $start.RedirectStandardError = $true
    $start.StandardOutputEncoding = $utf8
    $start.EnvironmentVariables['APPDATA'] = $sandbox
    $process = [System.Diagnostics.Process]::Start($start)
    $bytes = $utf8.GetBytes($payload)
    $process.StandardInput.BaseStream.Write($bytes, 0, $bytes.Length)
    $process.StandardInput.Close()
    $process
}

function Complete-Hook($process) {
    $out = $process.StandardOutput.ReadToEnd()
    $problem = $process.StandardError.ReadToEnd()
    $process.WaitForExit()
    @{ Code = $process.ExitCode; Out = $out; Error = $problem }
}

function Invoke-Hook([string]$payload) {
    Complete-Hook (Start-Hook $payload)
}

function Assert-Quiet($run, $label) {
    Assert-Equal $run.Code 0 "$label exit code"
    Assert-Equal $run.Out '' "$label output"
    Assert-Equal $run.Error '' "$label errors"
}

$dot = " $([char]0xB7) "
$accented = [string][char]0x1EBF
try {
    [void](New-Item -ItemType Directory -Path $sandbox)

    Assert-Quiet (Invoke-Hook '{"model":{"id":"opus"}}') 'A payload without limits'
    Assert-Equal (Test-Path -LiteralPath $limits) $false 'No file without limits'

    $first = Invoke-Hook ('{"cwd":"C:\\Hu' + $accented + '","rate_limits":{"five_hour":{"used_percentage":33.6,"resets_at":1793000000},"seven_day":{"used_percentage":12,"resets_at":1793500000}}}')
    Assert-Equal $first.Code 0 'Limits exit code'
    Assert-Equal $first.Out "5h 34%${dot}7d 12%" 'Both limits are shown'
    $bytes = [System.IO.File]::ReadAllBytes($limits)
    Assert-Equal $bytes[0] ([byte][char]'{') 'The file has no byte order mark'
    $saved = $utf8.GetString($bytes) | ConvertFrom-Json
    Assert-Equal (@($saved.PSObject.Properties.Name) -join ',') 'rate_limits' 'Only the limits are kept'
    Assert-Equal $saved.rate_limits.five_hour.used_percentage 33.6 'Five hour use'
    Assert-Equal $saved.rate_limits.five_hour.resets_at 1793000000 'Five hour reset'
    Assert-Equal $saved.rate_limits.seven_day.used_percentage 12 'Seven day use'
    Assert-Equal $saved.rate_limits.seven_day.resets_at 1793500000 'Seven day reset'

    (Get-Item -LiteralPath $limits).LastWriteTimeUtc = [datetime]'2020-01-01'
    $second = Invoke-Hook '{"rate_limits":{"five_hour":{"used_percentage":0,"resets_at":"2026-12-29T11:07:39Z"}}}'
    Assert-Equal $second.Out '5h 0%' 'One window alone'
    $saved = [System.IO.File]::ReadAllText($limits) | ConvertFrom-Json
    Assert-Equal $saved.rate_limits.five_hour.used_percentage 0 'The file is replaced'
    Assert-Equal ((Get-Item -LiteralPath $limits).LastWriteTimeUtc.Year -gt 2020) $true 'The file time moves on, the notch compares it'
    Assert-Equal (@(Get-ChildItem -LiteralPath (Split-Path $limits)).Count) 1 'No temporary file is left'

    $kept = [System.IO.File]::ReadAllText($limits)
    $bad = '', 'not json', '{"rate_limits":', '[]', '{"rate_limits":null}'
    $running = @($bad | ForEach-Object { Start-Hook $_ })
    for ($i = 0; $i -lt $bad.Count; $i++) {
        Assert-Quiet (Complete-Hook $running[$i]) "Input [$($bad[$i])]"
    }
    Assert-Equal ([System.IO.File]::ReadAllText($limits)) $kept 'The last limits stay after bad input'
    Assert-Equal (@(Get-ChildItem -LiteralPath (Split-Path $limits)).Count) 1 'Bad input leaves no file behind'
} finally {
    Remove-Item -LiteralPath $sandbox -Recurse -Force -ErrorAction SilentlyContinue
}

Write-Output "PASS: $script:checks usage status line checks; hook syntax valid."
