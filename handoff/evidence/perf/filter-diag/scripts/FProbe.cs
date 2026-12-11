// Filter-only UIA probe. Stamps the last posted keystroke and the UIA
// observation with GetSystemTimePreciseAsFileTime (unix microseconds), the
// same clock the instrumented app traces use, so the two logs can be joined.
using System;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;
using System.Windows.Automation;

public static class FProbe
{
    [DllImport("user32.dll")] static extern bool PostMessage(IntPtr h, uint m, IntPtr w, IntPtr l);
    [DllImport("user32.dll")] static extern short VkKeyScan(char c);
    [DllImport("user32.dll")] static extern uint MapVirtualKey(uint c, uint t);
    [DllImport("kernel32.dll")] static extern void GetSystemTimePreciseAsFileTime(out long ft);

    static IntPtr H; static AutomationElement Root, Filter, List; static StreamWriter Out;

    public static long UnixUs() { long ft; GetSystemTimePreciseAsFileTime(out ft); return (ft - 116444736000000000L) / 10; }

    public static void Init(IntPtr hwnd, string outPath)
    {
        H = hwnd; Root = AutomationElement.FromHandle(hwnd);
        Out = new StreamWriter(outPath, true, new UTF8Encoding(false)) { AutoFlush = true };
        Out.WriteLine("seq\tlabel\texpr\tkeys_done_unix_us\tobserved_unix_us\tuia_ms\tok\tfirst_row");
    }

    static void Key(int vk, char? ch)
    {
        uint sc = MapVirtualKey((uint)vk, 0);
        IntPtr ld = (IntPtr)(1 | (sc << 16));
        PostMessage(H, 0x0100, (IntPtr)vk, ld);
        if (ch.HasValue) PostMessage(H, 0x0102, (IntPtr)ch.Value, ld);
        PostMessage(H, 0x0101, (IntPtr)vk, (IntPtr)unchecked((int)(1 | (sc << 16) | 0xC0000000)));
    }

    static string FirstRow()
    {
        if (List == null) List = Root.FindFirst(TreeScope.Descendants, new PropertyCondition(AutomationElement.NameProperty, "Exchange history"));
        var e = List.FindFirst(TreeScope.Children, new PropertyCondition(AutomationElement.ControlTypeProperty, ControlType.ListItem));
        return e == null ? "" : e.Current.Name;
    }

    public static void Run(int seq, string label, string expr, string mustContain, int timeoutMs)
    {
        if (Filter == null) Filter = Root.FindFirst(TreeScope.Descendants, new PropertyCondition(AutomationElement.NameProperty, "History filter"));
        Filter.SetFocus();
        Thread.Sleep(20);
        for (int i = 0; i < 60; i++) Key(0x08, null);
        foreach (char c in expr) Key(VkKeyScan(c) & 0xff, c);
        long keysDone = UnixUs();
        long observed = -1; string row = "";
        var sw = System.Diagnostics.Stopwatch.StartNew();
        while (sw.ElapsedMilliseconds < timeoutMs)
        {
            try { row = FirstRow(); if (row.Contains(mustContain)) { observed = UnixUs(); break; } } catch (Exception ex) { row = "#" + ex.GetType().Name; }
            Thread.Sleep(2);
        }
        Out.WriteLine(seq + "\t" + label + "\t" + expr + "\t" + keysDone + "\t" + observed + "\t"
            + (observed < 0 ? "-1" : ((observed - keysDone) / 1000.0).ToString(System.Globalization.CultureInfo.InvariantCulture))
            + "\t" + (observed >= 0) + "\t" + row.Replace('\t', ' '));
    }
}
