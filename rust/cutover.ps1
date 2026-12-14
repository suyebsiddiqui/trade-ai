# Switch the scheduled bot and dashboard from Python to Rust, or back. Paper only: the five live locks are not touched.
#
#   powershell -ExecutionPolicy Bypass -File rust\cutover.ps1 -Check      read-only: the Rust dashboard on a spare port
#                                                                          answers every /api/*, `tb tick --list` runs
#   powershell -ExecutionPolicy Bypass -File rust\cutover.ps1 -Switch     the checks, then Python tasks off, Rust tasks on
#   powershell -ExecutionPolicy Bypass -File rust\cutover.ps1 -Rollback   Rust tasks off, Python tasks back on
#     (the Python bots were removed after the switch: first `git checkout a4c3e5d -- src dashboard tests`)
#
# -Switch refuses during market hours (09:00-22:00 NL on a weekday) unless -Force (the user's explicit call). Python code and tasks are kept (disabled), so the
# rollback is one step. The Rust tasks copy the triggers and settings of the Python ones:
#   "Trading-new bot tick (Rust)"   rust\target\release\tbw.exe tick       every 15 min (no window, like pythonw)
#   "Trading-new dashboard (Rust)"  rust\target\release\tbdashw.exe 8766   at logon + every minute (kept alive)
param([switch]$Check, [switch]$Switch, [switch]$Rollback, [switch]$Force)
$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
$rel = Join-Path $root "rust\target\release"
$pyTick, $pyDash = "Trading-new bot tick", "Trading-new dashboard"
$rsTick, $rsDash = "Trading-new bot tick (Rust)", "Trading-new dashboard (Rust)"

function Test-Dashboard([int]$port) {
    foreach ($p in "/", "/api/status", "/api/live", "/api/strategies", "/api/chart?t=CNDX") {
        $r = Invoke-WebRequest -UseBasicParsing -TimeoutSec 60 "http://127.0.0.1:$port$p"
        if ($r.StatusCode -ne 200) { throw "dashboard $p answered $($r.StatusCode)" }
        "  ok  $p ($($r.RawContentLength) bytes)"
    }
}

function Invoke-Checks {
    foreach ($f in "tb.exe", "tbw.exe", "tbdash.exe", "tbdashw.exe") {
        if (-not (Test-Path (Join-Path $rel $f))) { throw "missing ${f}: build with cd rust; cargo build --release" }
    }
    "tb tick --list:"
    & (Join-Path $rel "tb.exe") tick --list
    if ($LASTEXITCODE -ne 0) { throw "tb tick --list failed ($LASTEXITCODE)" }
    "Rust dashboard on the spare port 8767:"
    $d = Start-Process -FilePath (Join-Path $rel "tbdash.exe") -ArgumentList "8767" -WorkingDirectory $root -PassThru -WindowStyle Hidden
    try {
        Start-Sleep -Seconds 2
        Test-Dashboard 8767
    } finally {
        Stop-Process -Id $d.Id -Force -ErrorAction SilentlyContinue
    }
}

function Stop-Matching([string]$pattern) {
    Get-CimInstance Win32_Process | Where-Object { $_.CommandLine -and $_.CommandLine -match $pattern } |
        ForEach-Object { "  stopping pid $($_.ProcessId): $($_.CommandLine)"; Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }
}

function Copy-Task([string]$from, [string]$to, [string]$exe, [string]$cmdArgs) {
    $t = Get-ScheduledTask -TaskName $from
    $a = New-ScheduledTaskAction -Execute (Join-Path $rel $exe) -Argument $cmdArgs -WorkingDirectory $root
    if (Get-ScheduledTask -TaskName $to -ErrorAction SilentlyContinue) { Unregister-ScheduledTask -TaskName $to -Confirm:$false }
    Register-ScheduledTask -TaskName $to -Action $a -Trigger $t.Triggers -Settings $t.Settings -Principal $t.Principal | Out-Null
    "  registered '$to': $exe $cmdArgs"
}

if ($Check) { Invoke-Checks; "checks passed"; exit 0 }

if ($Switch) {
    $now = Get-Date
    $hm = $now.ToString("HH:mm")
    if (-not $Force -and $now.DayOfWeek -notin "Saturday", "Sunday" -and $hm -ge "09:00" -and $hm -lt "22:00") {
        throw "market hours ($hm on a weekday): switch after 22:00 or before 09:00"
    }
    Invoke-Checks
    "Python tasks off:"
    Disable-ScheduledTask -TaskName $pyTick | Out-Null
    Disable-ScheduledTask -TaskName $pyDash | Out-Null
    Stop-ScheduledTask -TaskName $pyDash -ErrorAction SilentlyContinue
    Stop-Matching "dashboard\\app\.py|-m src\.bots\.live|-m src\.tick"
    "Rust tasks on:"
    Copy-Task $pyTick $rsTick "tbw.exe" "tick"
    Copy-Task $pyDash $rsDash "tbdashw.exe" "8766"
    Enable-ScheduledTask -TaskName $rsTick | Out-Null
    Enable-ScheduledTask -TaskName $rsDash | Out-Null
    Start-ScheduledTask -TaskName $rsDash
    Start-Sleep -Seconds 3
    Test-Dashboard 8766
    "switched to Rust (rollback: rust\cutover.ps1 -Rollback)"
    exit 0
}

if ($Rollback) {
    # The Python bots and dashboard were removed after the cut-over (2026-12-14); a4c3e5d is the last commit that has them.
    if (-not (Test-Path (Join-Path $root "src\tick.py")) -or -not (Test-Path (Join-Path $root "dashboard\app.py"))) {
        throw "the Python bots were removed after the cut-over. Restore them first: git checkout a4c3e5d -- src dashboard tests, then run -Rollback again"
    }
    "Rust tasks off:"
    foreach ($n in $rsTick, $rsDash) {
        if (Get-ScheduledTask -TaskName $n -ErrorAction SilentlyContinue) {
            Disable-ScheduledTask -TaskName $n | Out-Null
            Stop-ScheduledTask -TaskName $n -ErrorAction SilentlyContinue
        }
    }
    Stop-Matching "\\(tbw|tbdashw|tbdash)\.exe"
    "Python tasks on:"
    Enable-ScheduledTask -TaskName $pyTick | Out-Null
    Enable-ScheduledTask -TaskName $pyDash | Out-Null
    Start-ScheduledTask -TaskName $pyDash
    "rolled back to Python"
    exit 0
}

"usage: cutover.ps1 -Check | -Switch | -Rollback"
