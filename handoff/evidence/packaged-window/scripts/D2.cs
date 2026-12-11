using System; using System.Text; using System.Runtime.InteropServices; using System.Collections.Generic;
public static class D2 {
 public delegate bool EnumProc(IntPtr h, IntPtr l);
 [DllImport("user32.dll")] public static extern bool EnumChildWindows(IntPtr p, EnumProc f, IntPtr l);
 [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int GetClassName(IntPtr h, StringBuilder s, int n);
 [DllImport("user32.dll")] public static extern int GetDlgCtrlID(IntPtr h);
 [DllImport("user32.dll")] public static extern IntPtr GetParent(IntPtr h);
 [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern IntPtr SendMessage(IntPtr h, uint m, IntPtr w, string l);
 [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr h, uint m, IntPtr w, IntPtr l);
 public static List<string> List(IntPtr dlg){ var r=new List<string>(); EnumChildWindows(dlg,(h,l)=>{ var sb=new StringBuilder(64); GetClassName(h,sb,64); var c=sb.ToString(); if(c=="Edit"||c.StartsWith("ComboBox")){ var pb=new StringBuilder(64); GetClassName(GetParent(h),pb,64); r.Add(h+" "+c+" id="+GetDlgCtrlID(h)+" parent="+pb); } return true; },IntPtr.Zero); return r; }
 public static IntPtr EditIn(IntPtr dlg, int comboId){ IntPtr f=IntPtr.Zero; EnumChildWindows(dlg,(h,l)=>{ var sb=new StringBuilder(64); GetClassName(h,sb,64); if(sb.ToString()=="Edit"){ IntPtr p=GetParent(h); while(p!=IntPtr.Zero && p!=dlg){ if(GetDlgCtrlID(p)==comboId){ f=h; return false;} p=GetParent(p);} } return true; },IntPtr.Zero); return f; }
 public static void SetAndOk(IntPtr dlg, IntPtr edit, string path){ SendMessage(edit,0x000C,IntPtr.Zero,path); PostMessage(dlg,0x0111,(IntPtr)1,IntPtr.Zero); }
}
