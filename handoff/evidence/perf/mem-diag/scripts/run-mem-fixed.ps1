# Runs the headless harness in both modes, sequentially, sampling process
# memory externally every second. No window, no input, loopback only.
$ErrorActionPreference = 'Stop'
$qa = "$env:TEMP\m43-rc2-perf-a6d2546"
$md = "$qa\mem-diag"
$exe = "$md\src-fixed\target\release\examples\mem_harness.exe"
"harness sha256 " + (Get-FileHash $exe).Hash.ToLower() | Out-File -Encoding utf8 "$md\evidence\runner-fixed.log"
foreach ($mode in 'browse') {
    $ev = "$md\evidence\$mode-fixed"
    New-Item -ItemType Directory -Force $ev | Out-Null
    $proj = "$md\run-$mode-fixed.wbproj"
    Copy-Item "$qa\fixture\pristine\history-100k.wbproj" $proj -Force
    $p = Start-Process -FilePath $exe -ArgumentList @($proj, $mode, '3', '120', '40', '100', "$ev\gauges.csv") -PassThru -WindowStyle Hidden -RedirectStandardError "$ev\harness-stderr.log" -RedirectStandardOutput "$ev\harness-stdout.log"
    $sw = [Diagnostics.Stopwatch]::StartNew()
    "t_s,working_set_mb,private_mb,handles,threads,cpu_s" | Out-File -Encoding ascii "$ev\process.csv"
    while (-not $p.HasExited) {
        try {
            $p.Refresh()
            [string]::Format([Globalization.CultureInfo]::InvariantCulture, "{0:F1},{1:F1},{2:F1},{3},{4},{5:F2}", $sw.Elapsed.TotalSeconds, ($p.WorkingSet64 / 1MB), ($p.PrivateMemorySize64 / 1MB), $p.HandleCount, $p.Threads.Count, $p.TotalProcessorTime.TotalSeconds) | Out-File -Append -Encoding ascii "$ev\process.csv"
        } catch {}
        Start-Sleep -Milliseconds 1000
    }
    "$mode exit=$($p.ExitCode) wall_s=$([int]$sw.Elapsed.TotalSeconds)" | Out-File -Append -Encoding utf8 "$md\evidence\runner-fixed.log"
    Remove-Item -Force "$proj*" -ErrorAction SilentlyContinue
}
"done" | Out-File -Append -Encoding utf8 "$md\evidence\runner-fixed.log"
