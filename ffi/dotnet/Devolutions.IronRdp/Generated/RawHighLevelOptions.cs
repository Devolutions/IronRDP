using System;
using System.Runtime.InteropServices;
using Devolutions.IronRdp;
using Devolutions.IronRdp.Diplomat;

namespace Devolutions.IronRdp.Raw;

[StructLayout(LayoutKind.Sequential)]
internal partial struct HighLevelOptions
{

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "HighLevelOptions_new", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern HighLevelOptions* New();

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "HighLevelOptions_desktop_updates", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void DesktopUpdates(HighLevelOptions* handle, [MarshalAs(UnmanagedType.U1)] bool enabled);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "HighLevelOptions_raw_transport", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultVoidIronRdpError RawTransport(HighLevelOptions* handle, DiplomatSliceU8 localAddress);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "HighLevelOptions_kdc_forwarding", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void KdcForwarding(HighLevelOptions* handle, [MarshalAs(UnmanagedType.U1)] bool enabled);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "HighLevelOptions_certificate_trust", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultVoidIronRdpError CertificateTrust(HighLevelOptions* handle, uint timeoutMs);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "HighLevelOptions_audio", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultVoidIronRdpError Audio(HighLevelOptions* handle, [MarshalAs(UnmanagedType.U1)] bool playback, [MarshalAs(UnmanagedType.U1)] bool capture, DiplomatSliceU8 outputDevice, DiplomatSliceU8 inputDevice);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "HighLevelOptions_cameras", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultVoidIronRdpError Cameras(HighLevelOptions* handle, [MarshalAs(UnmanagedType.U1)] bool enabled);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "HighLevelOptions_webauthn", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultVoidIronRdpError Webauthn(HighLevelOptions* handle, [MarshalAs(UnmanagedType.U1)] bool enabled, nint parentHwnd);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "HighLevelOptions_add_drive", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultVoidIronRdpError AddDrive(HighLevelOptions* handle, DiplomatSliceU8 name, DiplomatSliceU8 path, [MarshalAs(UnmanagedType.U1)] bool readOnly);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "HighLevelOptions_destroy", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void Destroy(HighLevelOptions* handle);
}