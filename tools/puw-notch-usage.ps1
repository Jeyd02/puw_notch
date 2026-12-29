# Status line for Claude Code: keeps the plan limits it is given (rate_limits) where PUW Notch reads them,
# %APPDATA%\PuwNotch\claude-limits.json, and shows them as "5h 34% . 7d 12%". Input without limits, or that is
# not JSON, leaves the file as it is and prints nothing, so the terminal never shows an error. Do not name a
# variable $input here: PowerShell then takes the standard input for itself and the JSON never arrives.
$utf8 = New-Object System.Text.UTF8Encoding($false)

function Save-Limits($limits) {
    $dir = Join-Path $env:APPDATA 'PuwNotch'
    $dest = Join-Path $dir 'claude-limits.json'
    $tmp = "$dest.tmp"
    try {
        [void][System.IO.Directory]::CreateDirectory($dir)
        $json = @{ rate_limits = $limits } | ConvertTo-Json -Depth 10 -Compress
        [System.IO.File]::WriteAllText($tmp, $json, $utf8)
        if ([System.IO.File]::Exists($dest)) {
            [System.IO.File]::Replace($tmp, $dest, [NullString]::Value)
        } else {
            [System.IO.File]::Move($tmp, $dest)
        }
    } catch {
        Remove-Item -LiteralPath $tmp -Force -ErrorAction SilentlyContinue
    }
}

function Format-Limits($limits) {
    $parts = @()
    foreach ($window in @(@('5h', $limits.five_hour), @('7d', $limits.seven_day))) {
        if ($null -ne $window[1].used_percentage) {
            $parts += '{0} {1}%' -f $window[0], [math]::Round([double]$window[1].used_percentage)
        }
    }
    $parts -join " $([char]0xB7) "
}

try {
    $stdin = New-Object System.IO.StreamReader([Console]::OpenStandardInput(), $utf8)
    $payload = $stdin.ReadToEnd() | ConvertFrom-Json
    if ($payload.rate_limits) {
        Save-Limits $payload.rate_limits
        $line = $utf8.GetBytes((Format-Limits $payload.rate_limits))
        $stdout = [Console]::OpenStandardOutput()
        $stdout.Write($line, 0, $line.Length)
        $stdout.Flush()
    }
} catch { }
exit 0
