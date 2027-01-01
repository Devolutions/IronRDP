using System;
using System.Runtime.InteropServices;
using Devolutions.IronRdp;
using Devolutions.IronRdp.Diplomat;

namespace Devolutions.IronRdp.Raw;

[StructLayout(LayoutKind.Sequential)]
internal partial struct NativeClipboard
{

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "NativeClipboard_poll", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void Poll(NativeClipboard* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "NativeClipboard_destroy", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void Destroy(NativeClipboard* handle);
}