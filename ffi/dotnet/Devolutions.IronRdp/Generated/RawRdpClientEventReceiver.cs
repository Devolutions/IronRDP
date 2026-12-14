using System;
using System.Runtime.InteropServices;
using Devolutions.IronRdp;
using Devolutions.IronRdp.Diplomat;

namespace Devolutions.IronRdp.Raw;

[StructLayout(LayoutKind.Sequential)]
internal partial struct RdpClientEventReceiver
{

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "RdpClientEventReceiver_wait_events", CallingConvention = CallingConvention.Cdecl)]
    [return: MarshalAs(UnmanagedType.U1)]
    internal static unsafe extern bool WaitEvents(RdpClientEventReceiver* handle, uint timeoutMs);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "RdpClientEventReceiver_poll_events", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultNUIntCallbackError PollEvents(RdpClientEventReceiver* handle, DiplomatTraitStruct_RdpClientEventHandler handler);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "RdpClientEventReceiver_poll_clipboard_events", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultNUIntCallbackError PollClipboardEvents(RdpClientEventReceiver* handle, DiplomatTraitStruct_RdpClipboardHandler handler);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "RdpClientEventReceiver_get_is_running", CallingConvention = CallingConvention.Cdecl)]
    [return: MarshalAs(UnmanagedType.U1)]
    internal static unsafe extern bool GetIsRunning(RdpClientEventReceiver* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "RdpClientEventReceiver_destroy", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void Destroy(RdpClientEventReceiver* handle);
}