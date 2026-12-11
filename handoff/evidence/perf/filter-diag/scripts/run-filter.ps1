# One filter-latency session: -Mode idle|load, -Exe <path>, -Tag <name>.
# Opens a fresh copy of the pristine 100k fixture, runs the same filter
# sequence, and (load) drives 100/s loopback capture throughout.
param([string]$Mode, [string]$Exe, [string]$Tag, [int]$Reps = 12)
$ErrorActionPreference = 'Stop'
$qa = "$env:TEMP\m43-rc2-perf-a6d2546"
$fd = "$qa\filter-diag"
$ev = "$fd\evidence\$Tag"
New-Item -ItemType Directory -Force $ev, "$fd\runs" | Out-Null
$proj = "$fd\runs\$Tag.wbproj"
Copy-Item "$qa\fixture\pristine\history-100k.wbproj" $proj -Force
Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes, WindowsBase
Add-Type -Path "$fd\scripts\FProbe.cs" -ReferencedAssemblies UIAutomationClient, UIAutomationTypes, WindowsBase
Add-Type @'
using System; using System.Runtime.InteropServices; using System.Text;
public static class Wf { public delegate bool EnumProc(IntPtr h, IntPtr l); [DllImport("user32.dll")] static extern bool EnumWindows(EnumProc f, IntPtr l); [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid); [DllImport("user32.dll", CharSet=CharSet.Unicode)] static extern int GetClassName(IntPtr h, StringBuilder s, int n);
 public static IntPtr AppWindow(uint pid){ IntPtr f=IntPtr.Zero; EnumWindows((h,l)=>{ uint p; GetWindowThreadProcessId(h,out p); var c=new StringBuilder(64); GetClassName(h,c,64); if(p==pid && c.ToString()=="Zed::Window"){ f=h; return false; } return true; },IntPtr.Zero); return f; }
 [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr h, int c); [DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr h, IntPtr a, int x, int y, int cx, int cy, uint f); [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr h, uint m, IntPtr w, IntPtr l); }
'@
$A = [System.Windows.Automation.AutomationElement]
foreach ($port in 8080, 18767) { if (Get-NetTCPConnection -LocalPort $port -State Listen -ErrorAction SilentlyContinue) { throw "port $port busy" } }
$env:APPDATA = "$qa\profile\appdata"; $env:LOCALAPPDATA = "$qa\profile\localappdata"; $env:TEMP = "$qa\profile\temp"; $env:TMP = "$qa\profile\temp"
$env:WB_FILTER_TRACE = '1'
$p = Start-Process -FilePath $Exe -ArgumentList @('--open', $proj) -RedirectStandardError "$ev\app-stderr.log" -RedirectStandardOutput "$ev\app-stdout.log" -PassThru -WindowStyle Minimized
$h = [IntPtr]::Zero; $sw = [Diagnostics.Stopwatch]::StartNew()
while ($sw.ElapsedMilliseconds -lt 60000) { $h = [Wf]::AppWindow([uint32]$p.Id); if ($h -ne [IntPtr]::Zero) { break }; Start-Sleep -Milliseconds 5 }
[void][Wf]::ShowWindow($h, 4); [void][Wf]::SetWindowPos($h, [IntPtr]::Zero, -3000, 50, 1400, 1000, 0x0014)
$root = $A::FromHandle($h)
while ($sw.ElapsedMilliseconds -lt 120000) { $l = $root.FindFirst([System.Windows.Automation.TreeScope]::Descendants, (New-Object System.Windows.Automation.PropertyCondition($A::NameProperty, 'Exchange history'))); if ($l -and $l.FindFirst([System.Windows.Automation.TreeScope]::Children, (New-Object System.Windows.Automation.PropertyCondition($A::ControlTypeProperty, [System.Windows.Automation.ControlType]::ListItem)))) { break }; Start-Sleep -Milliseconds 20 }
Start-Sleep -Seconds 3
[FProbe]::Init($h, "$ev\probe.tsv")
"mode=$Mode exe=$Exe pid=$($p.Id) start_unix_us=$([FProbe]::UnixUs())" | Out-File -Encoding utf8 "$ev\runner.log"

$origin = $null; $load = $null
if ($Mode -eq 'load') {
    $origin = Start-Process python -ArgumentList @('-I', "$qa\scripts\origin.py", '18767') -PassThru -WindowStyle Hidden
    ($root.FindAll([System.Windows.Automation.TreeScope]::Descendants, [System.Windows.Automation.Condition]::TrueCondition) | Where-Object { $_.Current.Name -like 'Start HTTP/1.1 loopback capture*' } | Select-Object -First 1).GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern).Invoke()
    Start-Sleep -Seconds 2
    $load = Start-Process python -ArgumentList @('-I', "$qa\scripts\load.py", '127.0.0.1:8080', '127.0.0.1:18767', '100', '360', "$ev\load.json") -PassThru -WindowStyle Hidden -RedirectStandardOutput "$ev\load-summary.json" -RedirectStandardError "$ev\load-stderr.log"
    Start-Sleep -Seconds 20
}
$cases = @(
    @('status = 404', 'status 404'),
    @('host = api.fixture.test', 'api.fixture.test'),
    @('status = 500', 'status 500'),
    @('host = cdn.fixture.test', 'cdn.fixture.test')
)
$seq = 0
for ($r = 0; $r -lt $Reps; $r++) {
    foreach ($c in $cases) {
        $seq++
        [FProbe]::Run($seq, $Mode, $c[0], $c[1], 15000)
        Start-Sleep -Milliseconds 700
    }
}
"probe done unix_us=$([FProbe]::UnixUs())" | Out-File -Append -Encoding utf8 "$ev\runner.log"
if ($load) { $load.WaitForExit(); }
if ($Mode -eq 'load') {
    ($root.FindAll([System.Windows.Automation.TreeScope]::Descendants, [System.Windows.Automation.Condition]::TrueCondition) | Where-Object { $_.Current.Name -like 'Stop HTTP/1.1 capture listener*' } | Select-Object -First 1).GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern).Invoke()
    Start-Sleep -Seconds 2
    Get-CimInstance Win32_Process -Filter "Name='python.exe'" | Where-Object { $_.CommandLine -match 'filter-diag|m43-rc2-perf-a6d2546\\scripts\\origin.py' } | ForEach-Object { Stop-Process -Id $_.ProcessId -Confirm:$false -ErrorAction SilentlyContinue }
    if ($origin) { Stop-Process -Id $origin.Id -Confirm:$false -ErrorAction SilentlyContinue }
}
($root.FindAll([System.Windows.Automation.TreeScope]::Descendants, [System.Windows.Automation.Condition]::TrueCondition) | Where-Object { $_.Current.Name -like 'Close project*' } | Select-Object -First 1).GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern).Invoke()
Start-Sleep -Seconds 4
[void][Wf]::PostMessage($h, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero)
Start-Sleep -Seconds 4
"app exited=$($p.HasExited)" | Out-File -Append -Encoding utf8 "$ev\runner.log"
Remove-Item -Force "$proj*" -ErrorAction SilentlyContinue
