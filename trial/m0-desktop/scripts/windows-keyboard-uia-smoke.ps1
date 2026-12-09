# Keyboard-only and UI Automation smoke test for the M0.1 trial window (Windows).
#
# Launches the release build through its normal entry point, drives it with
# real keystrokes only, then reads the accessibility tree through UI
# Automation, the API that Narrator and other Windows screen readers consume.
# It does not prove what a screen reader announces; that remains a manual check.
#
# Usage: powershell -NoProfile -ExecutionPolicy Bypass -File scripts\windows-keyboard-uia-smoke.ps1 -Exe target\release\workbench-desktop-trial.exe -Out evidence\windows

param(
    [Parameter(Mandatory = $true)][string]$Exe,
    [Parameter(Mandatory = $true)][string]$Out
)

$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes, System.Windows.Forms
Add-Type @'
using System;
using System.Runtime.InteropServices;
public static class Win32Focus {
    [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr hWnd);
    [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr hWnd, int nCmdShow);
}
'@

New-Item -ItemType Directory -Force $Out | Out-Null
if (-not ([System.Management.Automation.PSTypeName]'FocusRecorder').Type) {
Add-Type -ReferencedAssemblies UIAutomationClient, UIAutomationTypes, WindowsBase -TypeDefinition @"
using System.Collections.Generic;
using System.Windows.Automation;
public static class FocusRecorder {
public static readonly List<string> Events = new List<string>();
public static int OtherProcesses;
public static int Pid;
static AutomationFocusChangedEventHandler handler;
public static void Start(int pid) {
    Pid = pid;
    handler = (s, e) => {
        try {
            var el = s as AutomationElement;
            if (el == null) return;
            if (el.Current.ProcessId != Pid) { lock (Events) OtherProcesses++; return; }
            lock (Events) Events.Add(el.Current.ControlType.ProgrammaticName + " | " + el.Current.Name);
        } catch { }
    };
    Automation.AddAutomationFocusChangedEventHandler(handler);
}
public static void Stop() { Automation.RemoveAutomationFocusChangedEventHandler(handler); }
}
"@
}
$results = [ordered]@{}
$proc = Start-Process -FilePath $Exe -PassThru
try {
    $root = $null
    for ($i = 0; $i -lt 100 -and -not $root; $i++) {
        Start-Sleep -Milliseconds 100
        $proc.Refresh()
        if ($proc.MainWindowHandle -ne 0) {
            $root = [System.Windows.Automation.AutomationElement]::FromHandle($proc.MainWindowHandle)
        }
    }
    if (-not $root) { throw 'window did not appear' }
    Start-Sleep -Milliseconds 800
    [Win32Focus]::ShowWindow($proc.MainWindowHandle, 9) | Out-Null
    [Win32Focus]::SetForegroundWindow($proc.MainWindowHandle) | Out-Null
    Start-Sleep -Milliseconds 300

    function Send([string]$keys, [int]$wait = 250) {
        [System.Windows.Forms.SendKeys]::SendWait($keys)
        Start-Sleep -Milliseconds $wait
    }
    function Focused() {
        $f = [System.Windows.Automation.AutomationElement]::FocusedElement
        if ($f) { "{0} | {1}" -f $f.Current.ControlType.ProgrammaticName, $f.Current.Name } else { '' }
    }
    function FindByName([string]$name) {
        $cond = New-Object System.Windows.Automation.PropertyCondition([System.Windows.Automation.AutomationElement]::NameProperty, $name)
        $root.FindFirst([System.Windows.Automation.TreeScope]::Descendants, $cond)
    }
    function SelectedRows() {
        $cond = New-Object System.Windows.Automation.PropertyCondition([System.Windows.Automation.SelectionItemPattern]::IsSelectedProperty, $true)
        @($root.FindAll([System.Windows.Automation.TreeScope]::Descendants, $cond) | ForEach-Object { $_.Current.Name })
    }

    # Record UI Automation focus-changed events, the push notifications screen
    # readers such as NVDA and Narrator follow (as opposed to polling focus).
    [FocusRecorder]::Events.Clear(); [FocusRecorder]::OtherProcesses = 0
    [FocusRecorder]::Start($proc.Id)

    $results.window_name = $root.Current.Name
    $results.focus_at_start = Focused

    # Filter field by keyboard: Ctrl+L, type, Enter.
    Send '^l'
    $results.focus_after_ctrl_l = Focused
    Send 'status:404' 100
    Send '{ENTER}' 400
    $filter = FindByName 'History filter'
    $results.filter_value = if ($filter) {
        try { $filter.GetCurrentPattern([System.Windows.Automation.ValuePattern]::Pattern).Current.Value } catch { "no ValuePattern: $_" }
    } else { 'filter element not found' }

    # Invalid filter shows an in-place error exposed as an alert.
    Send '^l'
    Send ' bogus' 100
    Send '{ENTER}' 400
    $err = $root.FindAll([System.Windows.Automation.TreeScope]::Descendants, [System.Windows.Automation.Condition]::TrueCondition) |
        Where-Object { $_.Current.Name -like 'Filter error*' } | Select-Object -First 1
    $results.filter_error_exposed = if ($err) { $err.Current.Name } else { '' }
    Send '{BACKSPACE 6}' 100
    Send '{ENTER}' 400

    # Tab to the history table and move the selection with arrow keys.
    Send '{TAB}'
    $results.focus_after_tab = Focused
    Send '{DOWN}'
    Send '{DOWN}'
    Send '{DOWN}' 500
    $results.selected_items_after_arrows = SelectedRows
    $results.focus_after_arrows = Focused

    # Ctrl+2 moves to the detail, Shift+Down selects two hex rows, Ctrl+C copies.
    Send '^2'
    $results.focus_after_ctrl_2 = Focused
    Set-Clipboard -Value 'sentinel'
    Send '+{DOWN}'
    $results.focus_after_shift_down = Focused
    Send '^c' 400
    $clip = Get-Clipboard -Raw
    $results.clipboard_after_ctrl_c = $clip
    $parsed = @()
    if ($clip) {
        try { $parsed = @($clip.Trim() -split '\s+' | ForEach-Object { [Convert]::ToByte($_, 16) }) }
        catch { $parsed = @(); $results.clipboard_parse_error = $_.Exception.Message }
    }
    $results.clipboard_bytes = $parsed.Count

    # Ctrl+T switches to decoded text; the status describes encoding and errors.
    Send '^t' 400
    $state = $root.FindAll([System.Windows.Automation.TreeScope]::Descendants, [System.Windows.Automation.Condition]::TrueCondition) |
        Where-Object { $_.Current.Name -like 'Decoded as*' -or $_.Current.Name -like 'Hex, byte offsets*' } | Select-Object -First 1
    $results.body_state_after_ctrl_t = if ($state) { $state.Current.Name } else { '' }

    # Shift+Tab returns focus predictably.
    Send '+{TAB}'
    $results.focus_after_shift_tab = Focused

    Start-Sleep -Milliseconds 500
    [FocusRecorder]::Stop()
    $results.uia_focus_changed_events = @([FocusRecorder]::Events)
    $results.uia_focus_changed_event_count = [FocusRecorder]::Events.Count
    $results.uia_focus_changed_events_other_processes = [FocusRecorder]::OtherProcesses

    # Snapshot of named nodes for review.
    $nodes = $root.FindAll([System.Windows.Automation.TreeScope]::Descendants, [System.Windows.Automation.Condition]::TrueCondition)
    $results.uia_node_count = $nodes.Count
    $results.uia_named_sample = @($nodes | Where-Object { $_.Current.Name } | Select-Object -First 40 |
        ForEach-Object { "{0} | {1}" -f $_.Current.ControlType.ProgrammaticName, $_.Current.Name })
}
finally {
    if (-not $proc.HasExited) { $proc.CloseMainWindow() | Out-Null; Start-Sleep -Milliseconds 500 }
    if (-not $proc.HasExited) { $proc.Kill() }
}
$results | ConvertTo-Json -Depth 4 | Out-File -Encoding utf8 (Join-Path $Out 'keyboard-uia-smoke.json')
$results | ConvertTo-Json -Depth 4
