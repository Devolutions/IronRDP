using System;
using System.Runtime.InteropServices;
using Devolutions.IronRdp;
using Devolutions.IronRdp.Diplomat;

namespace Devolutions.IronRdp.Raw;

[StructLayout(LayoutKind.Sequential)]
internal partial struct RdpClientSession
{

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "RdpClientSession_new", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultRdpClientSessionIronRdpError New(ClientConfig* config);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "RdpClientSession_attach_native_clipboard", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultNativeClipboardIronRdpError AttachNativeClipboard(RdpClientSession* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "RdpClientSession_start", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultVoidIronRdpError Start(RdpClientSession* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "RdpClientSession_next_event", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern ClientEvent* NextEvent(RdpClientSession* handle, uint timeoutMs);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "RdpClientSession_is_ended", CallingConvention = CallingConvention.Cdecl)]
    [return: MarshalAs(UnmanagedType.U1)]
    internal static unsafe extern bool IsEnded(RdpClientSession* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "RdpClientSession_close", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void Close(RdpClientSession* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "RdpClientSession_close_gracefully", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void CloseGracefully(RdpClientSession* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "RdpClientSession_mouse_move", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void MouseMove(RdpClientSession* handle, ushort x, ushort y);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "RdpClientSession_mouse_move_relative", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void MouseMoveRelative(RdpClientSession* handle, short x, short y);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "RdpClientSession_mouse_button", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void MouseButton(RdpClientSession* handle, MouseButtonType button, [MarshalAs(UnmanagedType.U1)] bool pressed);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "RdpClientSession_mouse_button_relative", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void MouseButtonRelative(RdpClientSession* handle, MouseButtonType button, [MarshalAs(UnmanagedType.U1)] bool pressed);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "RdpClientSession_mouse_wheel", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void MouseWheel(RdpClientSession* handle, double vertical, double horizontal);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "RdpClientSession_key", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void Key(RdpClientSession* handle, ushort scancode, [MarshalAs(UnmanagedType.U1)] bool pressed);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "RdpClientSession_unicode_key", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultVoidIronRdpError UnicodeKey(RdpClientSession* handle, uint character, [MarshalAs(UnmanagedType.U1)] bool pressed);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "RdpClientSession_pause_key", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void PauseKey(RdpClientSession* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "RdpClientSession_is_key_pressed", CallingConvention = CallingConvention.Cdecl)]
    [return: MarshalAs(UnmanagedType.U1)]
    internal static unsafe extern bool IsKeyPressed(RdpClientSession* handle, ushort scancode);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "RdpClientSession_release_all", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void ReleaseAll(RdpClientSession* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "RdpClientSession_set_lock_keys", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void SetLockKeys(RdpClientSession* handle, [MarshalAs(UnmanagedType.U1)] bool scrollLock, [MarshalAs(UnmanagedType.U1)] bool numLock, [MarshalAs(UnmanagedType.U1)] bool capsLock);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "RdpClientSession_resize", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void Resize(RdpClientSession* handle, ushort width, ushort height, uint scaleFactor);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "RdpClientSession_destroy", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void Destroy(RdpClientSession* handle);
}