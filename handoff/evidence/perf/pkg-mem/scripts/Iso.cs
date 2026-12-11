// Isolated-desktop process launcher. Creates (or opens) a separate desktop in
// the interactive window station and starts processes on it, so their windows
// never appear on, take focus from, or receive input from the user's desktop.
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;
using System.Text;
using Microsoft.Win32.SafeHandles;

public static class Iso
{
    [DllImport("user32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    static extern IntPtr CreateDesktop(string name, IntPtr device, IntPtr devmode, uint flags, uint access, IntPtr sa);
    [DllImport("user32.dll", SetLastError = true)] static extern bool CloseDesktop(IntPtr h);
    [DllImport("user32.dll", SetLastError = true)] static extern IntPtr GetThreadDesktop(uint tid);
    [DllImport("user32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    static extern bool GetUserObjectInformation(IntPtr h, int index, StringBuilder info, int len, out int needed);
    [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
    [DllImport("user32.dll")] static extern IntPtr OpenInputDesktop(uint flags, bool inherit, uint access);

    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    struct STARTUPINFO
    {
        public int cb; public string lpReserved; public string lpDesktop; public string lpTitle;
        public int dwX, dwY, dwXSize, dwYSize, dwXCountChars, dwYCountChars, dwFillAttribute, dwFlags;
        public short wShowWindow, cbReserved2; public IntPtr lpReserved2, hStdInput, hStdOutput, hStdError;
    }
    [StructLayout(LayoutKind.Sequential)]
    struct PROCESS_INFORMATION { public IntPtr hProcess, hThread; public int dwProcessId, dwThreadId; }
    [StructLayout(LayoutKind.Sequential)]
    struct SECURITY_ATTRIBUTES { public int nLength; public IntPtr lpSecurityDescriptor; public bool bInheritHandle; }

    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    static extern bool CreateProcess(string app, StringBuilder cmd, IntPtr pa, IntPtr ta, bool inherit, uint flags,
        IntPtr env, string cwd, ref STARTUPINFO si, out PROCESS_INFORMATION pi);
    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    static extern SafeFileHandle CreateFile(string name, uint access, uint share, ref SECURITY_ATTRIBUTES sa, uint disp, uint flags, IntPtr tmpl);
    [DllImport("kernel32.dll")] static extern bool CloseHandle(IntPtr h);

    const uint DESKTOP_ALL = 0x01FF | 0x000F0000;
    static IntPtr desk = IntPtr.Zero;

    /// Creates the isolated desktop and keeps the handle open for the session.
    public static string EnsureDesktop(string name)
    {
        if (desk == IntPtr.Zero)
        {
            desk = CreateDesktop(name, IntPtr.Zero, IntPtr.Zero, 0, DESKTOP_ALL, IntPtr.Zero);
            if (desk == IntPtr.Zero) throw new Win32Exception(Marshal.GetLastWin32Error(), "CreateDesktop");
        }
        return "WinSta0\\" + name;
    }

    /// Starts `cmdline` on `desktop` with stdout/stderr appended to files.
    public static int Launch(string desktop, string cmdline, string cwd, string outPath, string errPath)
    {
        var sa = new SECURITY_ATTRIBUTES { nLength = Marshal.SizeOf(typeof(SECURITY_ATTRIBUTES)), bInheritHandle = true };
        // FILE_APPEND_DATA | SYNCHRONIZE, share read/write, OPEN_ALWAYS
        var o = CreateFile(outPath, 0x0004 | 0x00100000, 3, ref sa, 4, 0x80, IntPtr.Zero);
        var e = CreateFile(errPath, 0x0004 | 0x00100000, 3, ref sa, 4, 0x80, IntPtr.Zero);
        if (o.IsInvalid || e.IsInvalid) throw new Win32Exception(Marshal.GetLastWin32Error(), "CreateFile");
        var si = new STARTUPINFO();
        si.cb = Marshal.SizeOf(typeof(STARTUPINFO));
        si.lpDesktop = desktop;
        si.dwFlags = 0x00000100; // STARTF_USESTDHANDLES
        si.hStdOutput = o.DangerousGetHandle();
        si.hStdError = e.DangerousGetHandle();
        PROCESS_INFORMATION pi;
        // CREATE_NO_WINDOW: no console window anywhere.
        if (!CreateProcess(null, new StringBuilder(cmdline), IntPtr.Zero, IntPtr.Zero, true, 0x08000000, IntPtr.Zero, cwd, ref si, out pi))
            throw new Win32Exception(Marshal.GetLastWin32Error(), "CreateProcess");
        CloseHandle(pi.hThread); CloseHandle(pi.hProcess);
        o.Close(); e.Close();
        return pi.dwProcessId;
    }

    static string DeskName(IntPtr h)
    {
        var sb = new StringBuilder(256); int n;
        return GetUserObjectInformation(h, 2, sb, 512, out n) ? sb.ToString() : "?";
    }

    /// Name of the desktop that currently receives user input.
    public static string InputDesktop()
    {
        var h = OpenInputDesktop(0, false, 0x0001);
        return h == IntPtr.Zero ? "unavailable (" + Marshal.GetLastWin32Error() + ")" : DeskName(h);
    }

    /// Foreground window of the input desktop and its process id.
    public static string Foreground()
    {
        var h = GetForegroundWindow(); uint pid; GetWindowThreadProcessId(h, out pid);
        return h + " pid=" + pid;
    }
}
