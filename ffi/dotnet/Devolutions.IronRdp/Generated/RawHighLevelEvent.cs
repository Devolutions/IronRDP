using System;
using System.Runtime.InteropServices;
using Devolutions.IronRdp;
using Devolutions.IronRdp.Diplomat;

namespace Devolutions.IronRdp.Raw;

[StructLayout(LayoutKind.Sequential)]
internal partial struct HighLevelEvent
{

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "HighLevelEvent_get_event_type", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern HighLevelEventType GetEventType(HighLevelEvent* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "HighLevelEvent_failure_kind", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultIronRdpErrorKindIronRdpError FailureKind(HighLevelEvent* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "HighLevelEvent_disconnect_reason", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultHighLevelDisconnectReasonIronRdpError DisconnectReason(HighLevelEvent* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "HighLevelEvent_resize_fallback_reason", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultHighLevelResizeFallbackReasonIronRdpError ResizeFallbackReason(HighLevelEvent* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "HighLevelEvent_remote_session_id", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultUIntIronRdpError RemoteSessionId(HighLevelEvent* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "HighLevelEvent_pointer_x", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultUShortIronRdpError PointerX(HighLevelEvent* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "HighLevelEvent_pointer_y", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultUShortIronRdpError PointerY(HighLevelEvent* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "HighLevelEvent_pointer_bitmap", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultDecodedPointerIronRdpError PointerBitmap(HighLevelEvent* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "HighLevelEvent_image_width", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultUShortIronRdpError ImageWidth(HighLevelEvent* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "HighLevelEvent_image_height", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultUShortIronRdpError ImageHeight(HighLevelEvent* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "HighLevelEvent_copy_image", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultVoidIronRdpError CopyImage(HighLevelEvent* handle, DiplomatSliceMutU32 pixels);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "HighLevelEvent_desktop_width", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultUShortIronRdpError DesktopWidth(HighLevelEvent* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "HighLevelEvent_desktop_height", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultUShortIronRdpError DesktopHeight(HighLevelEvent* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "HighLevelEvent_desktop_left", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultUShortIronRdpError DesktopLeft(HighLevelEvent* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "HighLevelEvent_desktop_top", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultUShortIronRdpError DesktopTop(HighLevelEvent* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "HighLevelEvent_desktop_right", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultUShortIronRdpError DesktopRight(HighLevelEvent* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "HighLevelEvent_desktop_bottom", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultUShortIronRdpError DesktopBottom(HighLevelEvent* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "HighLevelEvent_copy_desktop_update", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultVoidIronRdpError CopyDesktopUpdate(HighLevelEvent* handle, DiplomatSliceMutU32 pixels, nuint stride);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "HighLevelEvent_detail", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultVoidIronRdpError Detail(HighLevelEvent* handle, DiplomatWrite* writeable);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "HighLevelEvent_destroy", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void Destroy(HighLevelEvent* handle);
}