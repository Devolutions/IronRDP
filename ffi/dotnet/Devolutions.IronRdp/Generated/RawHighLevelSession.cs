using System;
using System.Runtime.InteropServices;
using Devolutions.IronRdp;
using Devolutions.IronRdp.Diplomat;

namespace Devolutions.IronRdp.Raw;

[StructLayout(LayoutKind.Sequential)]
internal partial struct HighLevelSession
{

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "HighLevelSession_connect", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultHighLevelSessionIronRdpError Connect(DiplomatSliceU8 host, ushort port, DiplomatSliceU8 username, DiplomatSliceU8 password, ushort width, ushort height);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "HighLevelSession_connect_with_options", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultHighLevelSessionIronRdpError ConnectWithOptions(DiplomatSliceU8 host, ushort port, DiplomatSliceU8 username, DiplomatSliceU8 password, ushort width, ushort height, HighLevelOptions* options);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "HighLevelSession_poll", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultHighLevelEventIronRdpError Poll(HighLevelSession* handle, uint timeoutMs);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "HighLevelSession_poll_certificate_request", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern HighLevelCertificateRequest* PollCertificateRequest(HighLevelSession* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "HighLevelSession_respond_certificate", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultVoidIronRdpError RespondCertificate(HighLevelSession* handle, ulong id, [MarshalAs(UnmanagedType.U1)] bool approve);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "HighLevelSession_send_input", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultVoidIronRdpError SendInput(HighLevelSession* handle, FastPathInputEventIterator* events);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "HighLevelSession_resize", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultVoidIronRdpError Resize(HighLevelSession* handle, ushort width, ushort height, uint scaleFactor);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "HighLevelSession_request_graceful_close", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultVoidIronRdpError RequestGracefulClose(HighLevelSession* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "HighLevelSession_close", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultVoidIronRdpError Close(HighLevelSession* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "HighLevelSession_destroy", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void Destroy(HighLevelSession* handle);
}