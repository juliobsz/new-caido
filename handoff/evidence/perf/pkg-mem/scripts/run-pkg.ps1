# Packaged-app process memory under repeated load/idle, on an isolated desktop.
# The app and its UIA helper run on desktop WinSta0\wbqa; this script only
# launches them there, drives loopback load, and samples the process passively.
param([string[]]$Tags = @('old', 'fixed'))
$ErrorActionPreference = 'Stop'
$qa = "$env:TEMP\m43-rc2-perf-a6d2546"
$P = "$qa\pkg-mem"
$exes = @{
    old   = (Get-ChildItem -Recurse "$qa\install" -Filter workbench-desktop.exe).FullName
    fixed = (Get-ChildItem -Recurse "$P\install-fixed" -Filter workbench-desktop.exe).FullName
}
Add-Type -Path "$P\scripts\Iso.cs"
$desk = [Iso]::EnsureDesktop('wbqa')
$env:APPDATA = "$P\profile\appdata"; $env:LOCALAPPDATA = "$P\profile\localappdata"; $env:TEMP = "$P\profile\temp"; $env:TMP = "$P\profile\temp"
$inv = [Globalization.CultureInfo]::InvariantCulture

foreach ($tag in $Tags) {
    $ev = "$P\evidence\$tag"
    New-Item -ItemType Directory -Force $ev | Out-Null
    $exe = $exes[$tag]
    $proj = "$P\runs\$tag.wbproj"
    New-Item -ItemType Directory -Force "$P\runs" | Out-Null
    Copy-Item "$qa\fixture\pristine\history-100k.wbproj" $proj -Force
    $log = "$ev\runner.log"
    function Note($s) { "{0:o} {1}" -f (Get-Date), $s | Out-File -Append -Encoding utf8 $log }
    Note ("tag=$tag exe=$exe sha256=" + (Get-FileHash $exe).Hash.ToLower() + " free_gb=" + [string]::Format($inv, "{0:F1}", (Get-PSDrive C).Free / 1GB))
    foreach ($port in 8080, 18767) { if (Get-NetTCPConnection -LocalPort $port -State Listen -ErrorAction SilentlyContinue) { throw "port $port busy" } }

    $script:app = 0
    $script:phase = 'launch'
    $script:sw = [Diagnostics.Stopwatch]::StartNew()
    $csv = "$ev\process.csv"
    "t_s,phase,working_set_mb,private_mb,cpu_s,handles,threads" | Out-File -Encoding ascii $csv
    function Sample() {
        $p = Get-Process -Id $script:app -ErrorAction SilentlyContinue
        if ($p) {
            [string]::Format($inv, "{0:F1},{1},{2:F1},{3:F1},{4:F2},{5},{6}", $script:sw.Elapsed.TotalSeconds, $script:phase, $p.WorkingSet64 / 1MB, $p.PrivateMemorySize64 / 1MB, $p.TotalProcessorTime.TotalSeconds, $p.HandleCount, $p.Threads.Count) | Out-File -Append -Encoding ascii $csv
        }
    }
    function Hold($seconds) { $end = $script:sw.Elapsed.TotalSeconds + $seconds; while ($script:sw.Elapsed.TotalSeconds -lt $end) { Sample; Start-Sleep -Milliseconds 1000 } }
    function Boundary($name) {
        $fg = [Iso]::Foreground()
        $fgPid = [int]($fg -replace '.*pid=', '')
        Note ("phase=$name input_desktop=" + [Iso]::InputDesktop() + " foreground_pid=$fgPid foreground_is_test=" + ($fgPid -eq $script:app))
        $script:phase = $name
    }
    function Helper($action) {
        $hp = [Iso]::Launch($desk, "powershell.exe -NoProfile -ExecutionPolicy Bypass -File `"$P\scripts\helper.ps1`" -Action $action -AppPid $($script:app) -Log `"$ev\helper.log`"", $P, "$ev\helper.out", "$ev\helper.err")
        $s = [Diagnostics.Stopwatch]::StartNew()
        while ((Get-Process -Id $hp -ErrorAction SilentlyContinue) -and $s.ElapsedMilliseconds -lt 120000) { Sample; Start-Sleep -Milliseconds 500 }
        Note "helper $action pid=$hp took_ms=$($s.ElapsedMilliseconds)"
    }

    # --- session 1: open, baseline, 3 x (load + idle), stop, idle, close -------
    $script:app = [Iso]::Launch($desk, "`"$exe`" --open `"$proj`"", $P, "$ev\app.out", "$ev\app.err")
    Note "app pid=$($script:app) on $desk"
    Boundary 'baseline'; Hold 60
    Boundary 'start-capture'; Helper 'start'
    $origin = Start-Process python -ArgumentList @('-I', "$qa\scripts\origin.py", '18767') -PassThru -WindowStyle Hidden
    for ($c = 1; $c -le 3; $c++) {
        Boundary "load$c"
        $load = Start-Process python -ArgumentList @('-I', "$qa\scripts\load.py", '127.0.0.1:8080', '127.0.0.1:18767', '100', '120', "$ev\load$c.json") -PassThru -WindowStyle Hidden -RedirectStandardOutput "$ev\load$c-summary.json" -RedirectStandardError "$ev\load$c-stderr.log"
        while (-not $load.HasExited) { Sample; Start-Sleep -Milliseconds 1000 }
        Boundary "idle$c"; Hold 40
    }
    Boundary 'stop-capture'; Helper 'stop'
    Get-CimInstance Win32_Process -Filter "Name='python.exe'" | Where-Object { $_.CommandLine -match 'm43-rc2-perf-a6d2546\\scripts\\origin.py' } | ForEach-Object { Stop-Process -Id $_.ProcessId -Confirm:$false -ErrorAction SilentlyContinue }
    Boundary 'idle-after-stop'; Hold 60
    Boundary 'close'; Helper 'close'
    $s = [Diagnostics.Stopwatch]::StartNew(); while ((Get-Process -Id $script:app -ErrorAction SilentlyContinue) -and $s.ElapsedMilliseconds -lt 60000) { Start-Sleep -Milliseconds 200 }
    Note ("session1 app exited=" + (-not (Get-Process -Id $script:app -ErrorAction SilentlyContinue)) + " close_wait_ms=$($s.ElapsedMilliseconds)")
    foreach ($port in 8080, 18767) { Note ("port $port listening after close: " + [bool](Get-NetTCPConnection -LocalPort $port -State Listen -ErrorAction SilentlyContinue)) }

    # --- session 2: fresh process reopening the grown project ------------------
    $script:app = [Iso]::Launch($desk, "`"$exe`" --open `"$proj`"", $P, "$ev\reopen.out", "$ev\reopen.err")
    Note "reopen pid=$($script:app)"
    Boundary 'reopen-idle'; Hold 30
    Helper 'rows'
    Boundary 'reopen-close'; Helper 'close'
    $s = [Diagnostics.Stopwatch]::StartNew(); while ((Get-Process -Id $script:app -ErrorAction SilentlyContinue) -and $s.ElapsedMilliseconds -lt 60000) { Start-Sleep -Milliseconds 200 }
    Note ("session2 app exited=" + (-not (Get-Process -Id $script:app -ErrorAction SilentlyContinue)))
    Remove-Item -Force "$proj*" -ErrorAction SilentlyContinue
    Note "done"
}
