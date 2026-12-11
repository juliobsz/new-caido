// External UI Automation probe for the installed workbench window.
// Every latency is "UIA-observed": from the moment the action is issued
// (UIA call or last posted key message) until the UIA tree reflects the
// expected result, polled every ~2 ms. It includes the app's own debounce,
// UIA provider/tree update latency and polling granularity; it is not an
// in-app frame or event timestamp.
using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.Linq;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;
using System.Windows.Automation;

public static class Probe
{
    [DllImport("user32.dll")] static extern bool PostMessage(IntPtr h, uint m, IntPtr w, IntPtr l);
    [DllImport("user32.dll")] static extern short VkKeyScan(char c);
    [DllImport("user32.dll")] static extern uint MapVirtualKey(uint c, uint t);

    static IntPtr H;
    static AutomationElement Root;
    static StreamWriter Out;
    static readonly Stopwatch Clock = Stopwatch.StartNew();
    static readonly object Gate = new object();

    public static void Init(IntPtr hwnd, string outPath)
    {
        H = hwnd;
        Root = AutomationElement.FromHandle(hwnd);
        Out = new StreamWriter(outPath, true, new UTF8Encoding(false)) { AutoFlush = true };
    }

    public static double Now() { return Clock.Elapsed.TotalMilliseconds; }

    public static void Log(string kind, string detail, double ms, bool ok, string extra)
    {
        lock (Gate)
        {
            Out.WriteLine("{\"t_ms\":" + Now().ToString("F1") + ",\"kind\":\"" + kind + "\",\"detail\":\"" + Esc(detail)
                + "\",\"ms\":" + ms.ToString("F2") + ",\"ok\":" + (ok ? "true" : "false") + ",\"extra\":\"" + Esc(extra) + "\"}");
        }
    }

    static string Esc(string s) { return (s ?? "").Replace("\\", "\\\\").Replace("\"", "\\\"").Replace("\n", " "); }

    // --- input ------------------------------------------------------------

    static void Key(int vk)
    {
        uint sc = MapVirtualKey((uint)vk, 0);
        PostMessage(H, 0x0100, (IntPtr)vk, (IntPtr)(1 | (sc << 16)));
        PostMessage(H, 0x0101, (IntPtr)vk, (IntPtr)unchecked((int)(1 | (sc << 16) | 0xC0000000)));
    }

    static void Type(string s)
    {
        foreach (char c in s)
        {
            int vk = VkKeyScan(c) & 0xff;
            uint sc = MapVirtualKey((uint)vk, 0);
            IntPtr ld = (IntPtr)(1 | (sc << 16));
            PostMessage(H, 0x0100, (IntPtr)vk, ld);
            PostMessage(H, 0x0102, (IntPtr)c, ld);
            PostMessage(H, 0x0101, (IntPtr)vk, (IntPtr)unchecked((int)(1 | (sc << 16) | 0xC0000000)));
        }
    }

    // --- tree helpers --------------------------------------------------------

    static AutomationElement ByName(string prefix)
    {
        var all = Root.FindAll(TreeScope.Descendants, Condition.TrueCondition);
        foreach (AutomationElement e in all)
        {
            string n = e.Current.Name ?? "";
            if (n.StartsWith(prefix, StringComparison.Ordinal)) return e;
        }
        return null;
    }

    static AutomationElement History()
    {
        return Root.FindFirst(TreeScope.Descendants, new PropertyCondition(AutomationElement.NameProperty, "Exchange history"));
    }

    static AutomationElement Detail()
    {
        return Root.FindFirst(TreeScope.Descendants, new PropertyCondition(AutomationElement.NameProperty, "Exchange detail"));
    }

    public static List<string> Rows()
    {
        var list = History();
        var r = new List<string>();
        if (list == null) return r;
        var items = list.FindAll(TreeScope.Children, new PropertyCondition(AutomationElement.ControlTypeProperty, ControlType.ListItem));
        foreach (AutomationElement e in items) r.Add(e.Current.Name);
        return r;
    }

    static string FirstRow()
    {
        var list = History();
        if (list == null) return null;
        var e = list.FindFirst(TreeScope.Children, new PropertyCondition(AutomationElement.ControlTypeProperty, ControlType.ListItem));
        return e == null ? null : e.Current.Name;
    }

    static string DetailHeader()
    {
        var d = Detail();
        if (d == null) return null;
        var e = d.FindFirst(TreeScope.Children, new PropertyCondition(AutomationElement.ControlTypeProperty, ControlType.Text));
        return e == null ? null : e.Current.Name;
    }

    static string BodyStatus()
    {
        var d = Detail();
        if (d == null) return null;
        var bars = d.FindAll(TreeScope.Descendants, new PropertyCondition(AutomationElement.ControlTypeProperty, ControlType.StatusBar));
        foreach (AutomationElement b in bars)
        {
            string n = b.Current.Name ?? "";
            if (n.Contains("body")) return n;
        }
        return bars.Count > 0 ? bars[0].Current.Name : null;
    }

    static double Wait(Func<bool> done, double timeoutMs)
    {
        double start = Now();
        while (Now() - start < timeoutMs)
        {
            try { if (done()) return Now() - start; } catch { }
            Thread.Sleep(2);
        }
        return -1;
    }

    // --- actions ------------------------------------------------------------

    /// Sets the history filter and waits until the first row satisfies `expect`
    /// (or, for `expectEmpty`, until the history shows no rows).
    public static double Filter(string expr, Func<string, bool> expect)
    {
        var f = ByName("History filter");
        f.SetFocus();
        Thread.Sleep(30);
        for (int i = 0; i < 60; i++) Key(0x08);
        Thread.Sleep(30);
        Type(expr);
        double t = Wait(() => { var r = FirstRow(); return r != null && expect(r); }, 15000);
        Log("filter", expr, t, t >= 0, FirstRow() ?? "");
        return t;
    }

    /// Selects the visible row at `index` and waits until the detail header names it.
    public static double Select(int index)
    {
        var list = History();
        var items = list.FindAll(TreeScope.Children, new PropertyCondition(AutomationElement.ControlTypeProperty, ControlType.ListItem));
        if (items.Count <= index) { Log("select", "row " + index, -1, false, "not visible"); return -1; }
        var item = items[index];
        string name = item.Current.Name;
        string seq = name.Split(',')[0]; // "Exchange N"
        ((SelectionItemPattern)item.GetCurrentPattern(SelectionItemPattern.Pattern)).Select();
        double t = Wait(() => { var h = DetailHeader(); return h != null && h.StartsWith(seq + " ", StringComparison.Ordinal); }, 15000);
        Log("select", seq, t, t >= 0, BodyStatus() ?? "");
        return t;
    }

    /// Posts one key to the focused history and waits until the first visible row changes.
    public static double ScrollStep(int vk, string label)
    {
        var list = History();
        list.SetFocus();
        Thread.Sleep(20);
        string before = FirstRow();
        Key(vk);
        double t = Wait(() => FirstRow() != before, 5000);
        Log("scroll", label, t, t >= 0, FirstRow() ?? "");
        return t;
    }

    /// Selects a body view tab and waits until the body status line changes.
    public static double View(string tabName)
    {
        var d = Detail();
        var tab = d.FindFirst(TreeScope.Descendants, new AndCondition(
            new PropertyCondition(AutomationElement.ControlTypeProperty, ControlType.TabItem),
            new PropertyCondition(AutomationElement.NameProperty, tabName)));
        if (tab == null) { Log("view", tabName, -1, false, "no tab"); return -1; }
        var sel = (SelectionItemPattern)tab.GetCurrentPattern(SelectionItemPattern.Pattern);
        if (sel.Current.IsSelected) { Log("view", tabName, 0, true, "already selected"); return 0; }
        string before = BodyStatus();
        sel.Select();
        double t = Wait(() => BodyStatus() != before, 10000);
        Log("view", tabName, t, t >= 0, BodyStatus() ?? "");
        return t;
    }

    /// Moves the history cursor with posted keys until the detail header contains `needle`.
    public static double SeekRow(int vk, string needle, int maxSteps)
    {
        var list = History();
        list.SetFocus();
        Thread.Sleep(20);
        for (int i = 0; i < maxSteps; i++)
        {
            string h = DetailHeader() ?? "";
            if (h.Contains(needle)) { Log("seek", needle, i, true, h); return i; }
            string before = h;
            Key(vk);
            Wait(() => (DetailHeader() ?? "") != before, 5000);
        }
        Log("seek", needle, -1, false, DetailHeader() ?? "");
        return -1;
    }

    // --- resource sampler ---------------------------------------------------

    public static void StartSampler(int pid, string path, int periodMs, CancellationToken stop)
    {
        var t = new Thread(() =>
        {
            using (var w = new StreamWriter(path, true, new UTF8Encoding(false)) { AutoFlush = true })
            {
                w.WriteLine("t_ms,working_set_mb,private_mb,paged_mb,handles,threads,cpu_total_s");
                var p = Process.GetProcessById(pid);
                while (!stop.IsCancellationRequested)
                {
                    try
                    {
                        p.Refresh();
                        w.WriteLine(Now().ToString("F0") + "," + (p.WorkingSet64 / 1048576.0).ToString("F1") + ","
                            + (p.PrivateMemorySize64 / 1048576.0).ToString("F1") + "," + (p.PagedMemorySize64 / 1048576.0).ToString("F1") + ","
                            + p.HandleCount + "," + p.Threads.Count + "," + p.TotalProcessorTime.TotalSeconds.ToString("F2"));
                    }
                    catch (Exception e) { w.WriteLine("# " + e.GetType().Name); }
                    stop.WaitHandle.WaitOne(periodMs);
                }
            }
        });
        t.IsBackground = true;
        t.Start();
    }
}
