# Windows interaction evidence for the M0.1 trial window. Intended for a
# disposable runner session: it changes the display scale while it runs.
#
# 1. HiDPI: applies a live display-scale override (SPI_SETLOGICALDPIOVERRIDE,
#    the call behind the Settings scale slider), runs a short qualification in
#    the real window, screenshots it, then restores the original scale.
# 2. NVDA: runs the keyboard/UI Automation smoke with NVDA at input/output log
#    level, which records each speech sequence NVDA produced.
# 3. Narrator: starts Narrator during the same path. Narrator has no transcript
#    interface, so only its process state is recorded.
#
# Usage: windows-nvda-hidpi.ps1 -Exe <path> -Out <dir> [-Nvda <nvda.exe>]
param(
    [Parameter(Mandatory = $true)][string]$Exe,
    [Parameter(Mandatory = $true)][string]$Out,
    [string]$Nvda = ''
)
$ErrorActionPreference = 'Continue'
New-Item -ItemType Directory -Force $Out | Out-Null
$Exe = (Resolve-Path $Exe).Path
$Out = (Resolve-Path $Out).Path
$here = Split-Path -Parent $MyInvocation.MyCommand.Path
function Log($m) { $l = "[{0:HH:mm:ss}] {1}" -f (Get-Date), $m; $l; Add-Content -Path "$Out\steps.log" -Value $l }

Add-Type -AssemblyName System.Windows.Forms, System.Drawing
Add-Type @'
using System;
using System.Runtime.InteropServices;
public static class Dpi {
    [DllImport("user32.dll")] public static extern bool SystemParametersInfo(uint a, int p, IntPtr v, uint w);
    [DllImport("user32.dll", EntryPoint = "SystemParametersInfoW")] public static extern bool SpiGetInt(uint a, uint p, ref int v, uint w);
    [DllImport("user32.dll")] public static extern IntPtr SetThreadDpiAwarenessContext(IntPtr c);
    [DllImport("user32.dll")] public static extern uint GetDpiForSystem();
    [DllImport("user32.dll")] public static extern int GetSystemMetrics(int i);
}
'@
# Per-monitor-v2 aware, so screenshots are in physical pixels.
[Dpi]::SetThreadDpiAwarenessContext([IntPtr](-4)) | Out-Null

function Get-Override { $v = 0; [Dpi]::SpiGetInt(0x009E, 0, [ref]$v, 0) | Out-Null; $v }
function Set-Override([int]$rel) { [Dpi]::SystemParametersInfo(0x009F, $rel, [IntPtr]::Zero, 1) }
function Shot([string]$path) {
    $w = [Dpi]::GetSystemMetrics(0); $h = [Dpi]::GetSystemMetrics(1)
    $bmp = New-Object System.Drawing.Bitmap $w, $h
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $g.CopyFromScreen(0, 0, 0, 0, $bmp.Size)
    $bmp.Save($path, [System.Drawing.Imaging.ImageFormat]::Png)
    $g.Dispose(); $bmp.Dispose()
    "$w x $h"
}

# ---- HiDPI -------------------------------------------------------------------
# Windows caps the scale choices by resolution (1024x768 allows only 125%),
# so raise the virtual display first where the platform cmdlet exists.
if (Get-Command Set-DisplayResolution -ErrorAction SilentlyContinue) {
    try { Set-DisplayResolution -Width 1920 -Height 1080 -Force -ErrorAction Stop; Start-Sleep -Seconds 3; Log 'resolution set to 1920x1080' }
    catch { Log "Set-DisplayResolution failed: $($_.Exception.Message)" }
} else { Log 'Set-DisplayResolution is not available on this image' }
$original = Get-Override
Log "display: override=$original system_dpi=$([Dpi]::GetDpiForSystem()) screen=$([Dpi]::GetSystemMetrics(0))x$([Dpi]::GetSystemMetrics(1))"
foreach ($step in @(0, 2, 4)) {
    $ok = Set-Override ($original + $step)
    Start-Sleep -Seconds 3
    Log "hidpi step +$step applied=$ok override_now=$(Get-Override) system_dpi=$([Dpi]::GetDpiForSystem())"
    $dir = Join-Path $Out "hidpi-step$step"
    $p = Start-Process -FilePath $Exe -ArgumentList @('--qualify', '40', '--out', $dir) -PassThru -RedirectStandardError "$Out\hidpi-step$step.log"
    Start-Sleep -Seconds 14
    $size = Shot (Join-Path $Out "hidpi-step$step.png")
    Log "hidpi step +$step screenshot $size"
    $p.WaitForExit(120000) | Out-Null
    $q = Join-Path $dir 'qualification.json'
    if (Test-Path $q) {
        $j = Get-Content $q -Raw | ConvertFrom-Json
        Log ("hidpi step +{0}: scale_factor={1} window_logical={2} exit={3}" -f $step, $j.notes.display_scale_factor, $j.notes.window_size_logical, $p.ExitCode)
    } else { Log "hidpi step +${step}: no report, exit=$($p.ExitCode)" }
}
Set-Override $original | Out-Null
Start-Sleep -Seconds 2
Log "restored override=$(Get-Override) system_dpi=$([Dpi]::GetDpiForSystem())"

# ---- NVDA --------------------------------------------------------------------
if (-not $Nvda) {
    $Nvda = @("$env:ProgramFiles\NVDA\nvda.exe", "${env:ProgramFiles(x86)}\NVDA\nvda.exe") | Where-Object { Test-Path $_ } | Select-Object -First 1
}
if ($Nvda -and (Test-Path $Nvda)) {
    Log "nvda: $Nvda version $((Get-Item $Nvda).VersionInfo.ProductVersion)"
    $nvdaLog = Join-Path $Out 'nvda.log'
    # Debug log with UIA and event categories, to see which API NVDA chose for
    # the window and which events reached it.
    $cfgDir = Join-Path $env:APPDATA 'nvda'
    New-Item -ItemType Directory -Force $cfgDir | Out-Null
    Set-Content -Encoding ascii -Path (Join-Path $cfgDir 'nvda.ini') -Value @(
        '[general]', 'loggingLevel = DEBUG', 'showWelcomeDialogAtStartup = False',
        '[update]', 'autoCheck = False', 'askedAllowUsageStats = True',
        '[debugLog]', 'UIA = True', 'events = True', 'MSAA = True', 'timeSinceInput = True')
    Start-Process -FilePath $Nvda -ArgumentList @('-m', "--log-file=$nvdaLog", '--log-level=10')
    Start-Sleep -Seconds 12
    Log "nvda running: $([bool](Get-Process nvda -ErrorAction SilentlyContinue))"
    & "$here\windows-keyboard-uia-smoke.ps1" -Exe $Exe -Out (Join-Path $Out 'nvda-run') | Out-Null
    Start-Sleep -Seconds 2
    Start-Process -FilePath $Nvda -ArgumentList @('-q') -Wait
    Start-Sleep -Seconds 3
    if (Test-Path $nvdaLog) {
        $speech = Select-String -Path $nvdaLog -Pattern 'Speaking \[' -Context 0, 0 | ForEach-Object { $_.Line }
        $speech | Out-File -Encoding utf8 (Join-Path $Out 'nvda-speech.txt')
        Log "nvda speech lines: $($speech.Count); naming the app: $(@($speech | Where-Object { $_ -match 'Exchange|History filter|workbench' }).Count)"
    } else { Log 'nvda: no log produced' }
} else { Log 'nvda: not installed' }

# ---- Narrator ----------------------------------------------------------------
$narr = Start-Process -FilePath "$env:WINDIR\System32\Narrator.exe" -PassThru -ErrorAction SilentlyContinue
Start-Sleep -Seconds 8
$running = [bool](Get-Process Narrator -ErrorAction SilentlyContinue)
Log "narrator started: $running"
if ($running) {
    & "$here\windows-keyboard-uia-smoke.ps1" -Exe $Exe -Out (Join-Path $Out 'narrator-run') | Out-Null
    Log 'narrator: keyboard path completed while Narrator ran; Narrator exposes no speech transcript'
    Get-Process Narrator -ErrorAction SilentlyContinue | Stop-Process -Force
}
exit 0
