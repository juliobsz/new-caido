# Supplementary idle window pass on the post-run project: reach the 16 MiB binary
# and 4 MiB single-line text rows, measure selection and Ctrl+T / Ctrl+R view
# switches (UIA-observed). Runs after the 10-minute load run, without load.
$ErrorActionPreference = 'Stop'
$qa = "$env:TEMP\m43-rc2-perf-a6d2546"
$exe = "$qa\install\workbench-desktop-0.0.0-574b32d-x86_64-pc-windows-msvc\workbench-desktop.exe"
$proj = "$qa\runs\window\window.wbproj"
$ev = "$qa\evidence\large-bodies-2"
New-Item -ItemType Directory -Force $ev | Out-Null
Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes, WindowsBase
Add-Type -Path "$qa\scripts\Probe.cs" -ReferencedAssemblies UIAutomationClient, UIAutomationTypes, WindowsBase
Add-Type -Path "$env:TEMP\m43-qa-8c287c08\scripts\K3.cs"
Add-Type @'
using System; using System.Runtime.InteropServices; using System.Text;
public static class Wl { public delegate bool EnumProc(IntPtr h, IntPtr l); [DllImport("user32.dll")] static extern bool EnumWindows(EnumProc f, IntPtr l); [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid); [DllImport("user32.dll", CharSet=CharSet.Unicode)] static extern int GetClassName(IntPtr h, StringBuilder s, int n);
 public static IntPtr AppWindow(uint pid){ IntPtr f=IntPtr.Zero; EnumWindows((h,l)=>{ uint p; GetWindowThreadProcessId(h,out p); var c=new StringBuilder(64); GetClassName(h,c,64); if(p==pid && c.ToString()=="Zed::Window"){ f=h; return false; } return true; },IntPtr.Zero); return f; }
 [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr h, int c); [DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr h, IntPtr a, int x, int y, int cx, int cy, uint f); [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr h, uint m, IntPtr w, IntPtr l); [DllImport("user32.dll")] public static extern uint MapVirtualKey(uint c, uint t);
 public static void Key(IntPtr h, int vk){ uint sc=MapVirtualKey((uint)vk,0); PostMessage(h,0x0100,(IntPtr)vk,(IntPtr)(1|(sc<<16))); PostMessage(h,0x0101,(IntPtr)vk,(IntPtr)unchecked((int)(1|(sc<<16)|0xC0000000))); } }
'@
$A = [System.Windows.Automation.AutomationElement]
$env:APPDATA = "$qa\profile\appdata"; $env:LOCALAPPDATA = "$qa\profile\localappdata"; $env:TEMP = "$qa\profile\temp"; $env:TMP = "$qa\profile\temp"
$p = Start-Process -FilePath $exe -ArgumentList @('--open', $proj) -RedirectStandardError "$ev\app-stderr.log" -RedirectStandardOutput "$ev\app-stdout.log" -PassThru -WindowStyle Minimized
$h = [IntPtr]::Zero; $sw = [Diagnostics.Stopwatch]::StartNew()
while ($sw.ElapsedMilliseconds -lt 60000) { $h = [Wl]::AppWindow([uint32]$p.Id); if ($h -ne [IntPtr]::Zero) { break }; Start-Sleep -Milliseconds 5 }
[void][Wl]::ShowWindow($h, 4); [void][Wl]::SetWindowPos($h, [IntPtr]::Zero, -3000, 50, 1400, 1000, 0x0014)
$root = $A::FromHandle($h)
while ($sw.ElapsedMilliseconds -lt 120000) { if ([Probe]::Rows -and ($root.FindFirst([System.Windows.Automation.TreeScope]::Descendants, (New-Object System.Windows.Automation.PropertyCondition($A::NameProperty, 'Exchange history'))))) { break }; Start-Sleep -Milliseconds 20 }
Start-Sleep -Seconds 3
[Probe]::Init($h, "$ev\probe.jsonl")
"rows after reopen: " + (([Probe]::Rows())[0]) | Out-File -Encoding utf8 "$ev\runner.log"

function Header() { $d = $root.FindFirst([System.Windows.Automation.TreeScope]::Descendants, (New-Object System.Windows.Automation.PropertyCondition($A::NameProperty, 'Exchange detail'))); $t = $d.FindFirst([System.Windows.Automation.TreeScope]::Children, (New-Object System.Windows.Automation.PropertyCondition($A::ControlTypeProperty, [System.Windows.Automation.ControlType]::Text))); if ($t) { $t.Current.Name } else { '' } }
function BodyStatus() { $d = $root.FindFirst([System.Windows.Automation.TreeScope]::Descendants, (New-Object System.Windows.Automation.PropertyCondition($A::NameProperty, 'Exchange detail'))); ($d.FindAll([System.Windows.Automation.TreeScope]::Descendants, (New-Object System.Windows.Automation.PropertyCondition($A::ControlTypeProperty, [System.Windows.Automation.ControlType]::StatusBar))) | Where-Object { $_.Current.Name -match 'body' } | Select-Object -First 1).Current.Name }
function WaitChange($get, $before, $ms) { $s = [Diagnostics.Stopwatch]::StartNew(); while ($s.ElapsedMilliseconds -lt $ms) { $v = & $get; if ($v -and $v -ne $before) { return $s.Elapsed.TotalMilliseconds }; Start-Sleep -Milliseconds 2 }; return -1 }

foreach ($case in @(@{ host = 'cdn.fixture.test'; needle = 'firmware-image.bin'; label = 'binary-16MiB' }, @{ host = 'docs.fixture.test'; needle = 'export-single-line.txt'; label = 'text-4MiB' })) {
    $ft = [Probe]::Filter("host = $($case.host) and status = 200", [Func[string, bool]] { param($r) $r -match [regex]::Escape($case.host) }); if ($ft -lt 0) { [void][Probe]::Filter("host = $($case.host) and status = 200", [Func[string, bool]] { param($r) $r -match [regex]::Escape($case.host) }) }
    $list = $root.FindFirst([System.Windows.Automation.TreeScope]::Descendants, (New-Object System.Windows.Automation.PropertyCondition($A::NameProperty, 'Exchange history')))
    $list.SetFocus(); Start-Sleep -Milliseconds 100
    for ($e = 0; $e -lt 25; $e++) { $hb = Header; [Wl]::Key($h, 0x23); $em = WaitChange { Header } $hb 1500; [Probe]::Log("end", $case.label, $em, $true, (Header)); if ($em -lt 0) { break } }   # End until the oldest row is reached
    $found = $false
    for ($i = 0; $i -lt 400; $i++) {
        $before = Header
        if ($before -match [regex]::Escape($case.needle)) { $found = $true; break }
        [Wl]::Key($h, 0x26)                                # Up: one newer row
        $ms = WaitChange { Header } $before 10000
        [Probe]::Log('step', $case.label, $ms, $ms -ge 0, (Header))
    }
    if (-not $found) { [Probe]::Log('reach', $case.label, -1, $false, (Header)); continue }
    [Probe]::Log('reach', $case.label, 0, $true, (Header) + ' | ' + (BodyStatus))
    # Re-select the row from its neighbour with Down/Up to time arrival on the large row itself.
    foreach ($k in 1..5) {
        [Wl]::Key($h, 0x28); [void](WaitChange { Header } (Header) 10000)   # Down to older neighbour
        $before = Header
        [Wl]::Key($h, 0x26)
        $ms = WaitChange { Header } $before 15000
        [Probe]::Log('select-large', $case.label, $ms, $ms -ge 0, (BodyStatus))
    }
    # View switches on the large row: Ctrl+T (hex/text) and Ctrl+R (request/response).
    foreach ($k in 1..6) {
        foreach ($chord in @(@{ vk = 0x54; name = 'ctrl+t' }, @{ vk = 0x52; name = 'ctrl+r' })) {
            $before = BodyStatus
            [void][K3]::Chord($h, [int[]]@(0x11), $chord.vk, 150)
            $ms = WaitChange { BodyStatus } $before 15000
            [Probe]::Log('view-large', "$($case.label) $($chord.name)", $ms, $ms -ge 0, (BodyStatus))
        }
    }
}
$p.Refresh()
[Probe]::Log('resources', 'end', 0, $true, ("ws_mb={0:N1} private_mb={1:N1}" -f ($p.WorkingSet64 / 1MB), ($p.PrivateMemorySize64 / 1MB)))
$close = $root.FindAll([System.Windows.Automation.TreeScope]::Descendants, [System.Windows.Automation.Condition]::TrueCondition) | Where-Object { $_.Current.Name -like 'Close project*' } | Select-Object -First 1
$close.GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern).Invoke()
Start-Sleep -Seconds 4
[void][Wl]::PostMessage($h, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero)
Start-Sleep -Seconds 4
"app exited=" + $p.HasExited | Out-File -Append -Encoding utf8 "$ev\runner.log"

