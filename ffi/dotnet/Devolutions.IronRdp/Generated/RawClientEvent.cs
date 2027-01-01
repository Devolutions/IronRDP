using System;
using System.Runtime.InteropServices;
using Devolutions.IronRdp;
using Devolutions.IronRdp.Diplomat;

namespace Devolutions.IronRdp.Raw;

[StructLayout(LayoutKind.Sequential)]
internal partial struct ClientEvent
{

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ClientEvent_get_kind", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern ClientEventKind GetKind(ClientEvent* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ClientEvent_get_certificate", CallingConvention = CallingConvention.Cdecl)]
    [return: MarshalAs(UnmanagedType.U1)]
    internal static unsafe extern bool GetCertificate(ClientEvent* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ClientEvent_get_kerberos", CallingConvention = CallingConvention.Cdecl)]
    [return: MarshalAs(UnmanagedType.U1)]
    internal static unsafe extern bool GetKerberos(ClientEvent* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ClientEvent_get_relative_mouse", CallingConvention = CallingConvention.Cdecl)]
    [return: MarshalAs(UnmanagedType.U1)]
    internal static unsafe extern bool GetRelativeMouse(ClientEvent* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ClientEvent_get_width", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern ushort GetWidth(ClientEvent* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ClientEvent_get_height", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern ushort GetHeight(ClientEvent* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ClientEvent_get_x", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern ushort GetX(ClientEvent* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ClientEvent_get_y", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern ushort GetY(ClientEvent* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ClientEvent_get_region_width", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern ushort GetRegionWidth(ClientEvent* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ClientEvent_get_region_height", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern ushort GetRegionHeight(ClientEvent* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ClientEvent_copy_frame_to_desktop", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultVoidIronRdpError CopyFrameToDesktop(ClientEvent* handle, DiplomatSliceMutU8 buffer, nuint stride);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ClientEvent_copy_frame_region", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultVoidIronRdpError CopyFrameRegion(ClientEvent* handle, DiplomatSliceMutU8 buffer);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ClientEvent_get_pointer_size", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern nuint GetPointerSize(ClientEvent* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ClientEvent_copy_pointer", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultVoidIronRdpError CopyPointer(ClientEvent* handle, DiplomatSliceMutU8 buffer);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ClientEvent_get_attempt", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern uint GetAttempt(ClientEvent* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ClientEvent_get_maximum_attempts", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern uint GetMaximumAttempts(ClientEvent* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ClientEvent_get_end", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern ClientSessionEnd GetEnd(ClientEvent* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ClientEvent_get_close_reason", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern ClientCloseReason GetCloseReason(ClientEvent* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ClientEvent_get_error_info", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern uint GetErrorInfo(ClientEvent* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ClientEvent_message", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void Message(ClientEvent* handle, DiplomatWrite* writeable);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ClientEvent_destroy", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void Destroy(ClientEvent* handle);
}