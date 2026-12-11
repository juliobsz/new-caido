using System; using System.Runtime.InteropServices;
public static class K {
 [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
 [DllImport("kernel32.dll")] static extern uint GetCurrentThreadId();
 [DllImport("user32.dll")] static extern bool AttachThreadInput(uint a, uint b, bool f);
 [DllImport("user32.dll")] static extern bool GetKeyboardState(byte[] s);
 [DllImport("user32.dll")] static extern bool SetKeyboardState(byte[] s);
 [DllImport("user32.dll")] static extern IntPtr SendMessage(IntPtr h, uint m, IntPtr w, IntPtr l);
 [DllImport("user32.dll")] static extern uint MapVirtualKey(uint c, uint t);
 public static string Chord(IntPtr h, bool ctrl, bool shift, int vk){
  uint pid; uint t=GetWindowThreadProcessId(h,out pid); uint me=GetCurrentThreadId();
  if(!AttachThreadInput(me,t,true)) return "attach failed";
  byte[] old=new byte[256]; GetKeyboardState(old); byte[] s=(byte[])old.Clone();
  if(ctrl){ s[0x11]=0x80; s[0xA2]=0x80; } if(shift){ s[0x10]=0x80; s[0xA0]=0x80; }
  SetKeyboardState(s);
  uint sc=MapVirtualKey((uint)vk,0);
  SendMessage(h,0x0100,(IntPtr)vk,(IntPtr)(1|(sc<<16)));
  SendMessage(h,0x0101,(IntPtr)vk,(IntPtr)unchecked((int)(1|(sc<<16)|0xC0000000)));
  SetKeyboardState(old); AttachThreadInput(me,t,false); return "ok";
 } }
