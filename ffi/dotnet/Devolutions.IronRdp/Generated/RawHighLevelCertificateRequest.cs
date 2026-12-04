using System;
using System.Runtime.InteropServices;
using Devolutions.IronRdp;
using Devolutions.IronRdp.Diplomat;

namespace Devolutions.IronRdp.Raw;

[StructLayout(LayoutKind.Sequential)]
internal partial struct HighLevelCertificateRequest
{

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "HighLevelCertificateRequest_id", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern ulong Id(HighLevelCertificateRequest* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "HighLevelCertificateRequest_der_len", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern nuint DerLen(HighLevelCertificateRequest* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "HighLevelCertificateRequest_copy_der", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultVoidIronRdpError CopyDer(HighLevelCertificateRequest* handle, DiplomatSliceMutU8 destination);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "HighLevelCertificateRequest_endpoint", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void Endpoint(HighLevelCertificateRequest* handle, DiplomatWrite* writeable);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "HighLevelCertificateRequest_failure", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void Failure(HighLevelCertificateRequest* handle, DiplomatWrite* writeable);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "HighLevelCertificateRequest_destroy", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void Destroy(HighLevelCertificateRequest* handle);
}