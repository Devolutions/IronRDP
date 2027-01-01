using System;
using System.Runtime.InteropServices;
using Devolutions.IronRdp;
using Devolutions.IronRdp.Diplomat;

namespace Devolutions.IronRdp.Raw;

[StructLayout(LayoutKind.Sequential)]
internal partial struct ClientConfig
{

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ClientConfig_new", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern ClientConfig* New();

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ClientConfig_set_destination", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void SetDestination(ClientConfig* handle, DiplomatSliceU8 host, ushort port);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ClientConfig_set_vmconnect", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void SetVmconnect(ClientConfig* handle, DiplomatSliceU8 vmId, ClientVmConnectMode mode);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ClientConfig_set_username", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void SetUsername(ClientConfig* handle, DiplomatSliceU8 username);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ClientConfig_set_password", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void SetPassword(ClientConfig* handle, DiplomatSliceU8 password);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ClientConfig_set_domain", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void SetDomain(ClientConfig* handle, DiplomatSliceU8 domain);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ClientConfig_set_vmconnect_current_user", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void SetVmconnectCurrentUser(ClientConfig* handle, [MarshalAs(UnmanagedType.U1)] bool enabled);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ClientConfig_set_kdc_url", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void SetKdcUrl(ClientConfig* handle, DiplomatSliceU8 url);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ClientConfig_set_client_name", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void SetClientName(ClientConfig* handle, DiplomatSliceU8 name);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ClientConfig_set_client_build", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void SetClientBuild(ClientConfig* handle, uint build);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ClientConfig_set_client_dir", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void SetClientDir(ClientConfig* handle, DiplomatSliceU8 dir);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ClientConfig_set_keyboard_layout", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void SetKeyboardLayout(ClientConfig* handle, uint layout);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ClientConfig_set_webauthn_parent_hwnd", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void SetWebauthnParentHwnd(ClientConfig* handle, nint hwnd);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ClientConfig_set_desktop_size", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void SetDesktopSize(ClientConfig* handle, ushort width, ushort height);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ClientConfig_set_desktop_scale_factor", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void SetDesktopScaleFactor(ClientConfig* handle, uint scale);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ClientConfig_add_monitor", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void AddMonitor(ClientConfig* handle, int left, int top, ushort width, ushort height, [MarshalAs(UnmanagedType.U1)] bool isPrimary);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ClientConfig_set_connection_timeout_ms", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void SetConnectionTimeoutMs(ClientConfig* handle, uint timeout);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ClientConfig_set_relative_mouse_input", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void SetRelativeMouseInput(ClientConfig* handle, [MarshalAs(UnmanagedType.U1)] bool enabled);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ClientConfig_set_audio_mode", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void SetAudioMode(ClientConfig* handle, ClientAudioMode mode);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ClientConfig_set_audio_capture", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void SetAudioCapture(ClientConfig* handle, [MarshalAs(UnmanagedType.U1)] bool enabled);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ClientConfig_set_clipboard", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void SetClipboard(ClientConfig* handle, [MarshalAs(UnmanagedType.U1)] bool enabled);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ClientConfig_set_rdpdr", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void SetRdpdr(ClientConfig* handle, [MarshalAs(UnmanagedType.U1)] bool enabled);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ClientConfig_add_drive_letter", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void AddDriveLetter(ClientConfig* handle, DiplomatSliceU8 letter);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ClientConfig_set_later_drives", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void SetLaterDrives(ClientConfig* handle, [MarshalAs(UnmanagedType.U1)] bool enabled);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ClientConfig_set_shared_folder", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void SetSharedFolder(ClientConfig* handle, DiplomatSliceU8 path, DiplomatSliceU8 name);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ClientConfig_set_printers", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void SetPrinters(ClientConfig* handle, [MarshalAs(UnmanagedType.U1)] bool enabled);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ClientConfig_set_easy_print", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void SetEasyPrint(ClientConfig* handle, [MarshalAs(UnmanagedType.U1)] bool enabled);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ClientConfig_set_smartcard", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void SetSmartcard(ClientConfig* handle, [MarshalAs(UnmanagedType.U1)] bool enabled);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ClientConfig_set_webauthn", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void SetWebauthn(ClientConfig* handle, [MarshalAs(UnmanagedType.U1)] bool enabled);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ClientConfig_add_usb_device", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void AddUsbDevice(ClientConfig* handle, DiplomatSliceU8 instanceId);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ClientConfig_set_later_usb_devices", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void SetLaterUsbDevices(ClientConfig* handle, [MarshalAs(UnmanagedType.U1)] bool enabled);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ClientConfig_add_pnp_device", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void AddPnpDevice(ClientConfig* handle, DiplomatSliceU8 instanceId);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ClientConfig_set_auto_reconnect", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void SetAutoReconnect(ClientConfig* handle, uint maximumAttempts);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "ClientConfig_destroy", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void Destroy(ClientConfig* handle);
}