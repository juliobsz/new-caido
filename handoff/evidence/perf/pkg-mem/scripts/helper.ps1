# Runs ON the isolated desktop (started there by Iso.Launch). Finds the target
# app window by process id on this desktop and invokes one control through UIA.
param([string]$Action, [int]$AppPid, [string]$Log)
$ErrorActionPreference = 'Stop'
function Note($s) { "{0:o} {1}" -f (Get-Date), $s | Out-File -Append -Encoding utf8 $Log }
try {
    Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes
    Add-Type @'
using System; using System.Runtime.InteropServices; using System.Text;
public static class Hw { public delegate bool EnumProc(IntPtr h, IntPtr l); [DllImport("user32.dll")] static extern bool EnumWindows(EnumProc f, IntPtr l); [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid); [DllImport("user32.dll", CharSet=CharSet.Unicode)] static extern int GetClassName(IntPtr h, StringBuilder s, int n);
 [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr h, uint m, IntPtr w, IntPtr l);
 [DllImport("user32.dll")] static extern IntPtr GetThreadDesktop(uint tid); [DllImport("kernel32.dll")] static extern uint GetCurrentThreadId();
 [DllImport("user32.dll", CharSet=CharSet.Unicode)] static extern bool GetUserObjectInformation(IntPtr h, int i, StringBuilder s, int n, out int need);
 public static string MyDesktop(){ var sb=new StringBuilder(256); int n; GetUserObjectInformation(GetThreadDesktop(GetCurrentThreadId()),2,sb,512,out n); return sb.ToString(); }
 public static IntPtr AppWindow(uint pid){ IntPtr f=IntPtr.Zero; EnumWindows((h,l)=>{ uint p; GetWindowThreadProcessId(h,out p); var c=new StringBuilder(64); GetClassName(h,c,64); if(p==pid && c.ToString()=="Zed::Window"){ f=h; return false; } return true; },IntPtr.Zero); return f; } }
'@
    Note "action=$Action pid=$AppPid helper_desktop=$([Hw]::MyDesktop())"
    $h = [IntPtr]::Zero; $sw = [Diagnostics.Stopwatch]::StartNew()
    while ($sw.ElapsedMilliseconds -lt 60000) { $h = [Hw]::AppWindow([uint32]$AppPid); if ($h -ne [IntPtr]::Zero) { break }; Start-Sleep -Milliseconds 100 }
    if ($h -eq [IntPtr]::Zero) { Note "no app window"; exit 2 }
    $A = [System.Windows.Automation.AutomationElement]
    $root = $A::FromHandle($h)
    function FindPrefix($prefix, $timeoutMs) {
        $s = [Diagnostics.Stopwatch]::StartNew()
        while ($s.ElapsedMilliseconds -lt $timeoutMs) {
            $e = $root.FindAll([System.Windows.Automation.TreeScope]::Descendants, [System.Windows.Automation.Condition]::TrueCondition) | Where-Object { $_.Current.Name -like "$prefix*" } | Select-Object -First 1
            if ($e) { return $e }
            Start-Sleep -Milliseconds 200
        }
        return $null
    }
    switch ($Action) {
        'start' {
            $b = FindPrefix 'Start HTTP/1.1 loopback capture' 60000
            if (-not $b) { Note "start button not found"; exit 3 }
            $b.GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern).Invoke()
            $ok = FindPrefix 'Stop HTTP/1.1 capture listener' 20000
            Note ("start invoked; listening={0}" -f [bool]$ok)
        }
        'stop' {
            $b = FindPrefix 'Stop HTTP/1.1 capture listener' 20000
            if (-not $b) { Note "stop button not found"; exit 3 }
            $b.GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern).Invoke()
            $ok = FindPrefix 'Start HTTP/1.1 loopback capture' 60000
            $status = ($root.FindAll([System.Windows.Automation.TreeScope]::Descendants, [System.Windows.Automation.Condition]::TrueCondition) | Where-Object { $_.Current.Name -like 'Stopped listener*' -or $_.Current.Name -like '*stopped*' } | Select-Object -First 1).Current.Name
            Note ("stop invoked; stopped={0}; status={1}" -f [bool]$ok, $status)
        }
        'rows' {
            $l = $root.FindFirst([System.Windows.Automation.TreeScope]::Descendants, (New-Object System.Windows.Automation.PropertyCondition($A::NameProperty, 'Exchange history')))
            $first = $l.FindFirst([System.Windows.Automation.TreeScope]::Children, (New-Object System.Windows.Automation.PropertyCondition($A::ControlTypeProperty, [System.Windows.Automation.ControlType]::ListItem)))
            Note ("first_row={0}" -f $first.Current.Name)
        }
        'close' {
            $b = FindPrefix 'Close project' 10000
            if ($b) { $b.GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern).Invoke(); Start-Sleep -Seconds 3 }
            [void][Hw]::PostMessage($h, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero)
            Note "close invoked"
        }
    }
    exit 0
} catch { Note ("error: " + $_.Exception.Message); exit 1 }
