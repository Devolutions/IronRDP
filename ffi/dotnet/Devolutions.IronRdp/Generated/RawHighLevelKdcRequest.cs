using System;
using System.Runtime.InteropServices;
using Devolutions.IronRdp;
using Devolutions.IronRdp.Diplomat;

namespace Devolutions.IronRdp.Raw;

[StructLayout(LayoutKind.Sequential)]
internal partial struct HighLevelKdcRequest
{

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "HighLevelKdcRequest_id", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern ulong Id(HighLevelKdcRequest* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "HighLevelKdcRequest_protocol", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern HighLevelKdcProtocol Protocol(HighLevelKdcRequest* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "HighLevelKdcRequest_url", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void Url(HighLevelKdcRequest* handle, DiplomatWrite* writeable);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "HighLevelKdcRequest_data_len", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern nuint DataLen(HighLevelKdcRequest* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "HighLevelKdcRequest_copy_data", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultVoidIronRdpError CopyData(HighLevelKdcRequest* handle, DiplomatSliceMutU8 destination);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "HighLevelKdcRequest_destroy", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void Destroy(HighLevelKdcRequest* handle);
}