using System; using System.Runtime.InteropServices; using System.Threading;
public static class K3 {
 [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
 [DllImport("kernel32.dll")] static extern uint GetCurrentThreadId();
 [DllImport("user32.dll")] static extern bool AttachThreadInput(uint a, uint b, bool f);
 [DllImport("user32.dll")] static extern bool GetKeyboardState(byte[] s);
 [DllImport("user32.dll")] static extern bool SetKeyboardState(byte[] s);
 [DllImport("user32.dll")] static extern bool PostMessage(IntPtr h, uint m, IntPtr w, IntPtr l);
 [DllImport("user32.dll")] static extern uint MapVirtualKey(uint c, uint t);
 static IntPtr Down(int vk){ return (IntPtr)(1|(MapVirtualKey((uint)vk,0)<<16)); }
 static IntPtr Up(int vk){ return (IntPtr)unchecked((int)(1|(MapVirtualKey((uint)vk,0)<<16)|0xC0000000)); }
 public static string Chord(IntPtr h, int[] mods, int vk, int holdMs){
  uint pid; uint t=GetWindowThreadProcessId(h,out pid); uint me=GetCurrentThreadId();
  bool att=AttachThreadInput(me,t,true);
  byte[] old=new byte[256]; GetKeyboardState(old); byte[] s=(byte[])old.Clone();
  foreach(int m in mods){ s[m]=0x80; if(m==0x11) s[0xA2]=0x80; if(m==0x10) s[0xA0]=0x80; }
  bool set=SetKeyboardState(s);
  foreach(int m in mods) PostMessage(h,0x0100,(IntPtr)m,Down(m));
  PostMessage(h,0x0100,(IntPtr)vk,Down(vk)); PostMessage(h,0x0101,(IntPtr)vk,Up(vk));
  Thread.Sleep(holdMs);
  for(int i=mods.Length-1;i>=0;i--) PostMessage(h,0x0101,(IntPtr)mods[i],Up(mods[i]));
  Thread.Sleep(100);
  SetKeyboardState(old); if(att) AttachThreadInput(me,t,false); return "att="+att+" set="+set;
 } }
