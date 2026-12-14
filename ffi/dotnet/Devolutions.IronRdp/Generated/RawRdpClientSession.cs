using System;
using System.Runtime.InteropServices;
using Devolutions.IronRdp;
using Devolutions.IronRdp.Diplomat;

namespace Devolutions.IronRdp.Raw;

[StructLayout(LayoutKind.Sequential)]
internal partial struct RdpClientSession
{

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "RdpClientSession_connect", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultRdpClientSessionIronRdpError Connect(RdpPropertySet* properties, RdpClientOptions options);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "RdpClientSession_take_event_receiver", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultRdpClientEventReceiverIronRdpError TakeEventReceiver(RdpClientSession* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "RdpClientSession_mouse_move", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultVoidIronRdpError MouseMove(RdpClientSession* handle, ushort x, ushort y);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "RdpClientSession_mouse_down", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultVoidIronRdpError MouseDown(RdpClientSession* handle, MouseButtonType button);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "RdpClientSession_mouse_up", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultVoidIronRdpError MouseUp(RdpClientSession* handle, MouseButtonType button);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "RdpClientSession_scroll_vertical", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultVoidIronRdpError ScrollVertical(RdpClientSession* handle, short rotationUnits);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "RdpClientSession_scroll_horizontal", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultVoidIronRdpError ScrollHorizontal(RdpClientSession* handle, short rotationUnits);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "RdpClientSession_key_down", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultVoidIronRdpError KeyDown(RdpClientSession* handle, ushort scancode, [MarshalAs(UnmanagedType.U1)] bool extended);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "RdpClientSession_key_up", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultVoidIronRdpError KeyUp(RdpClientSession* handle, ushort scancode, [MarshalAs(UnmanagedType.U1)] bool extended);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "RdpClientSession_unicode_key", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultVoidIronRdpError UnicodeKey(RdpClientSession* handle, uint codePoint, [MarshalAs(UnmanagedType.U1)] bool pressed);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "RdpClientSession_release_all_keys", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultVoidIronRdpError ReleaseAllKeys(RdpClientSession* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "RdpClientSession_resize", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultVoidIronRdpError Resize(RdpClientSession* handle, ushort width, ushort height, uint scaleFactor);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "RdpClientSession_clipboard_copy_unicode_text", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultVoidIronRdpError ClipboardCopyUnicodeText(RdpClientSession* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "RdpClientSession_clipboard_copy_formats", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultVoidIronRdpError ClipboardCopyFormats(RdpClientSession* handle, ClipboardFormatList* formats);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "RdpClientSession_clipboard_request_format_data", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultVoidIronRdpError ClipboardRequestFormatData(RdpClientSession* handle, uint formatId);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "RdpClientSession_clipboard_submit_format_data", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultVoidIronRdpError ClipboardSubmitFormatData(RdpClientSession* handle, DiplomatSliceU8 data);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "RdpClientSession_clipboard_submit_format_data_error", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultVoidIronRdpError ClipboardSubmitFormatDataError(RdpClientSession* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "RdpClientSession_request_graceful_close", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void RequestGracefulClose(RdpClientSession* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "RdpClientSession_request_close", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void RequestClose(RdpClientSession* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "RdpClientSession_get_is_running", CallingConvention = CallingConvention.Cdecl)]
    [return: MarshalAs(UnmanagedType.U1)]
    internal static unsafe extern bool GetIsRunning(RdpClientSession* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "RdpClientSession_destroy", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void Destroy(RdpClientSession* handle);
}