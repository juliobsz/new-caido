using System; using System.Text; using System.Runtime.InteropServices; using System.Collections.Generic;
public static class C {
 public delegate bool EnumProc(IntPtr h, IntPtr l);
 [DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc f, IntPtr l);
 [DllImport("user32.dll")] public static extern bool EnumChildWindows(IntPtr p, EnumProc f, IntPtr l);
 [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
 [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int GetClassName(IntPtr h, StringBuilder s, int n);
 [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int GetWindowText(IntPtr h, StringBuilder s, int n);
 [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
 [DllImport("user32.dll")] public static extern int GetDlgCtrlID(IntPtr h);
 [DllImport("user32.dll")] public static extern IntPtr SendMessage(IntPtr h, uint m, IntPtr w, IntPtr l);
 public static List<string> Dialogs(uint pid){ var r=new List<string>(); EnumWindows((h,l)=>{ uint p; GetWindowThreadProcessId(h,out p); if(p==pid && IsWindowVisible(h)){ var c=new StringBuilder(64); GetClassName(h,c,64); var t=new StringBuilder(256); GetWindowText(h,t,256); if(c.ToString()=="#32770") r.Add(h+"|"+t); } return true; },IntPtr.Zero); return r; }
 public static List<string> Buttons(IntPtr d){ var r=new List<string>(); EnumChildWindows(d,(h,l)=>{ var c=new StringBuilder(64); GetClassName(h,c,64); var t=new StringBuilder(256); GetWindowText(h,t,256); if(c.ToString()=="Button"||c.ToString()=="DirectUIHWND"||c.ToString()=="Static") r.Add(h+"|"+c+"|id="+GetDlgCtrlID(h)+"|"+t); return true; },IntPtr.Zero); return r; }
 public static void Click(IntPtr b){ SendMessage(b,0x00F5,IntPtr.Zero,IntPtr.Zero); }
}
