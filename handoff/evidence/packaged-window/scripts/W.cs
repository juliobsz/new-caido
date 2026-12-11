using System; using System.Runtime.InteropServices;
public static class W { [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr h, uint m, IntPtr w, IntPtr l); [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
 public static void Chars(IntPtr h, string s){ foreach(char c in s){ PostMessage(h,0x0102,(IntPtr)c,(IntPtr)1); } }
 public static void Key(IntPtr h, int vk){ PostMessage(h,0x0100,(IntPtr)vk,(IntPtr)1); PostMessage(h,0x0101,(IntPtr)vk,(IntPtr)unchecked((int)0xC0000001)); } }
