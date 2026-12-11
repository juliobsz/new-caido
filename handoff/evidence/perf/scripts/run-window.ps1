# Installed-window performance run for M4.3 release check 2.
# Targets only the test window (UIA + messages posted to its hwnd).
$ErrorActionPreference = 'Stop'
$qa = "$env:TEMP\m43-rc2-perf-a6d2546"
$exe = "$qa\install\workbench-desktop-0.0.0-574b32d-x86_64-pc-windows-msvc\workbench-desktop.exe"
$proj = "$qa\runs\window\window.wbproj"
$ev = "$qa\evidence\window"
New-Item -ItemType Directory -Force $ev | Out-Null
function Note($s) { $line = "{0:o} {1}" -f (Get-Date), $s; $line | Out-File -Append -Encoding utf8 "$ev\runner.log"; Write-Output $line }

Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes, WindowsBase
Add-Type -Path "$qa\scripts\Probe.cs" -ReferencedAssemblies UIAutomationClient, UIAutomationTypes, WindowsBase
Add-Type @'
using System; using System.Runtime.InteropServices;
public static class Wnd { public delegate bool EnumProc(IntPtr h, IntPtr l); [DllImport("user32.dll")] static extern bool EnumWindows(EnumProc f, IntPtr l); [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid); [DllImport("user32.dll", CharSet=CharSet.Unicode)] static extern int GetClassName(IntPtr h, System.Text.StringBuilder s, int n); public static IntPtr AppWindow(uint pid){ IntPtr f=IntPtr.Zero; EnumWindows((h,l)=>{ uint p; GetWindowThreadProcessId(h,out p); var c=new System.Text.StringBuilder(64); GetClassName(h,c,64); if(p==pid && c.ToString()=="Zed::Window"){ f=h; return false; } return true; },IntPtr.Zero); return f; } [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr h, int c); [DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr h, IntPtr a, int x, int y, int cx, int cy, uint f); [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr h, uint m, IntPtr w, IntPtr l); }
'@
$A = [System.Windows.Automation.AutomationElement]

foreach ($port in 8080, 18767) { if (Get-NetTCPConnection -LocalPort $port -State Listen -ErrorAction SilentlyContinue) { throw "port $port busy" } }
Note ("free disk GB {0:N1}" -f ((Get-PSDrive C).Free / 1GB))

# --- cold open --------------------------------------------------------------
$env:APPDATA = "$qa\profile\appdata"; $env:LOCALAPPDATA = "$qa\profile\localappdata"; $env:TEMP = "$qa\profile\temp"; $env:TMP = "$qa\profile\temp"
$sw = [Diagnostics.Stopwatch]::StartNew()
$p = Start-Process -FilePath $exe -ArgumentList @('--open', $proj) -RedirectStandardError "$ev\app-stderr.log" -RedirectStandardOutput "$ev\app-stdout.log" -PassThru -WindowStyle Minimized
$h = [IntPtr]::Zero
while ($sw.ElapsedMilliseconds -lt 60000) { $h = [Wnd]::AppWindow([uint32]$p.Id); if ($h -ne [IntPtr]::Zero) { break }; Start-Sleep -Milliseconds 5 }; if ($h -eq [IntPtr]::Zero) { throw "no app window" }
$tWindow = $sw.Elapsed.TotalMilliseconds
[void][Wnd]::ShowWindow($h, 4)                                     # SW_SHOWNOACTIVATE
[void][Wnd]::SetWindowPos($h, [IntPtr]::Zero, -3000, 50, 1400, 1000, 0x0014)  # off-screen, no activate, no z-order
$root = $A::FromHandle($h)
$listCond = New-Object System.Windows.Automation.PropertyCondition($A::NameProperty, 'Exchange history')
$itemCond = New-Object System.Windows.Automation.PropertyCondition($A::ControlTypeProperty, [System.Windows.Automation.ControlType]::ListItem)
$tRows = -1
while ($sw.ElapsedMilliseconds -lt 120000) { $l = $root.FindFirst([System.Windows.Automation.TreeScope]::Descendants, $listCond); if ($l -and $l.FindFirst([System.Windows.Automation.TreeScope]::Children, $itemCond)) { $tRows = $sw.Elapsed.TotalMilliseconds; break }; Start-Sleep -Milliseconds 5 }
$first = $root.FindFirst([System.Windows.Automation.TreeScope]::Descendants, $listCond).FindFirst([System.Windows.Automation.TreeScope]::Children, $itemCond).Current.Name
Note ("cold_open pid={0} hwnd={1} window_handle_ms={2:N1} first_row_visible_ms={3:N1} first_row='{4}'" -f $p.Id, $h, $tWindow, $tRows, $first)

[Probe]::Init($h, "$ev\probe.jsonl")
$cts = New-Object System.Threading.CancellationTokenSource
[Probe]::StartSampler($p.Id, "$ev\resources.csv", 2000, $cts.Token)
[Probe]::Log('phase', 'idle-baseline-start', 0, $true, '')
Start-Sleep -Seconds 60

# --- load ---------------------------------------------------------------------
$origin = Start-Process python -ArgumentList @('-I', "$qa\scripts\origin.py", '18767') -PassThru -WindowStyle Hidden
$start = $root.FindAll([System.Windows.Automation.TreeScope]::Descendants, [System.Windows.Automation.Condition]::TrueCondition) | Where-Object { $_.Current.Name -like 'Start HTTP/1.1 loopback capture*' } | Select-Object -First 1
$start.GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern).Invoke()
Start-Sleep -Seconds 2
Note "capture started; origin pid $($origin.Id)"
[Probe]::Log('phase', 'load-start', 0, $true, '')
$load = Start-Process python -ArgumentList @('-I', "$qa\scripts\load.py", '127.0.0.1:8080', '127.0.0.1:18767', '100', '600', "$ev\load.json") -PassThru -WindowStyle Hidden -RedirectStandardOutput "$ev\load-summary.json" -RedirectStandardError "$ev\load-stderr.log"

$cycle = 0
while (-not $load.HasExited) {
    $cycle++
    try {
        [void][Probe]::Filter('status = 404', [Func[string, bool]] { param($r) $r -match 'status 404' })
        foreach ($i in 0, 3, 7) { [void][Probe]::Select($i) }
        [void][Probe]::View('Hex'); [void][Probe]::View('Text'); [void][Probe]::View('Request body'); [void][Probe]::View('Response body')
        foreach ($k in 1..3) { [void][Probe]::ScrollStep(0x22, 'pagedown') }
        [void][Probe]::ScrollStep(0x24, 'home')
        [void][Probe]::Filter('host = api.fixture.test', [Func[string, bool]] { param($r) $r -match 'api\.fixture\.test' })
        foreach ($i in 0, 5) { [void][Probe]::Select($i) }
        foreach ($k in 1..3) { [void][Probe]::ScrollStep(0x28, 'down') }
        if ($cycle % 3 -eq 1) {
            [void][Probe]::Filter('host = cdn.fixture.test and status = 200', [Func[string, bool]] { param($r) $r -match 'cdn\.fixture\.test' })
            [void][Probe]::ScrollStep(0x23, 'end')
            if ([Probe]::SeekRow(0x26, 'firmware-image.bin', 120) -ge 0) { [void][Probe]::View('Text'); [void][Probe]::View('Hex'); [void][Probe]::View('Request body'); [void][Probe]::View('Response body') }
            [void][Probe]::Filter('host = docs.fixture.test and status = 200', [Func[string, bool]] { param($r) $r -match 'docs\.fixture\.test' })
            [void][Probe]::ScrollStep(0x23, 'end')
            if ([Probe]::SeekRow(0x26, 'export-single-line.txt', 120) -ge 0) { [void][Probe]::View('Text'); [void][Probe]::View('Hex'); [void][Probe]::View('Request body'); [void][Probe]::View('Response body') }
        }
        [void][Probe]::Filter('', [Func[string, bool]] { param($r) $r -match '/append/' })
        foreach ($i in 0, 2) { [void][Probe]::Select($i) }
    } catch { [Probe]::Log('error', "cycle $cycle", -1, $false, $_.Exception.Message) }
}
[Probe]::Log('phase', 'load-end', 0, $true, "cycles=$cycle")
Note "load finished after $cycle probe cycles"

$stop = $root.FindAll([System.Windows.Automation.TreeScope]::Descendants, [System.Windows.Automation.Condition]::TrueCondition) | Where-Object { $_.Current.Name -like 'Stop HTTP/1.1 capture listener*' } | Select-Object -First 1
$swStop = [Diagnostics.Stopwatch]::StartNew()
$stop.GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern).Invoke()
while ($swStop.ElapsedMilliseconds -lt 60000) { if ($root.FindAll([System.Windows.Automation.TreeScope]::Descendants, [System.Windows.Automation.Condition]::TrueCondition) | Where-Object { $_.Current.Name -like 'Start HTTP/1.1 loopback capture*' }) { break }; Start-Sleep -Milliseconds 20 }
[Probe]::Log('stop-capture', 'invoke-to-start-button', $swStop.Elapsed.TotalMilliseconds, $true, '')
Stop-Process -Id $origin.Id -Confirm:$false -ErrorAction SilentlyContinue
[Probe]::Log('phase', 'idle-after-start', 0, $true, '')
Start-Sleep -Seconds 120
# A final idle interaction set
[void][Probe]::Filter('status = 404', [Func[string, bool]] { param($r) $r -match 'status 404' })
foreach ($i in 0, 3, 7) { [void][Probe]::Select($i) }
[void][Probe]::Filter('', [Func[string, bool]] { param($r) $r -match 'Exchange' })
Start-Sleep -Seconds 10
[Probe]::Log('phase', 'idle-after-end', 0, $true, '')
$cts.Cancel(); Start-Sleep -Seconds 3

$close = $root.FindAll([System.Windows.Automation.TreeScope]::Descendants, [System.Windows.Automation.Condition]::TrueCondition) | Where-Object { $_.Current.Name -like 'Close project*' } | Select-Object -First 1
$close.GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern).Invoke()
Start-Sleep -Seconds 5
[void][Wnd]::PostMessage($h, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero)
Start-Sleep -Seconds 5
Note ("app exited={0}" -f $p.HasExited)

