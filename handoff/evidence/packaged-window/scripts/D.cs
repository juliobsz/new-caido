using System; using System.Text; using System.Runtime.InteropServices; using System.Collections.Generic;
public static class D {
 public delegate bool EnumProc(IntPtr h, IntPtr l);
 [DllImport("user32.dll")] public static extern bool EnumChildWindows(IntPtr p, EnumProc f, IntPtr l);
 [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int GetClassName(IntPtr h, StringBuilder s, int n);
 [DllImport("user32.dll")] public static extern int GetDlgCtrlID(IntPtr h);
 [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern IntPtr SendMessage(IntPtr h, uint m, IntPtr w, string l);
 [DllImport("user32.dll")] public static extern IntPtr SendMessage(IntPtr h, uint m, IntPtr w, IntPtr l);
 [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr h, uint m, IntPtr w, IntPtr l);
 [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int GetWindowText(IntPtr h, StringBuilder s, int n);
 public static IntPtr FindEdit(IntPtr dlg){ IntPtr found=IntPtr.Zero; EnumChildWindows(dlg,(h,l)=>{ var sb=new StringBuilder(64); GetClassName(h,sb,64); if(sb.ToString()=="Edit" && GetDlgCtrlID(h)==1001){ found=h; return false;} return true; },IntPtr.Zero); return found; }
 public static string Text(IntPtr h){ var sb=new StringBuilder(1024); SendMessage(h,0x000D,(IntPtr)1024,sb.ToString()); GetWindowText(h,sb,1024); return sb.ToString(); }
 public static void SetFileAndOk(IntPtr dlg, string path){ IntPtr e=FindEdit(dlg); if(e==IntPtr.Zero) throw new Exception("no edit"); SendMessage(e,0x000C,IntPtr.Zero,path); PostMessage(dlg,0x0111,(IntPtr)1,IntPtr.Zero); }
}
