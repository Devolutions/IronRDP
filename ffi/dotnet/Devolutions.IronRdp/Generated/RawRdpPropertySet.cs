using System;
using System.Runtime.InteropServices;
using Devolutions.IronRdp;
using Devolutions.IronRdp.Diplomat;

namespace Devolutions.IronRdp.Raw;

[StructLayout(LayoutKind.Sequential)]
internal partial struct RdpPropertySet
{

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "RdpPropertySet_new", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern RdpPropertySet* New();

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "RdpPropertySet_set_string", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void SetString(RdpPropertySet* handle, DiplomatSliceU8 key, DiplomatSliceU8 value);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "RdpPropertySet_set_int", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void SetInt(RdpPropertySet* handle, DiplomatSliceU8 key, long value);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "RdpPropertySet_set_bool", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void SetBool(RdpPropertySet* handle, DiplomatSliceU8 key, [MarshalAs(UnmanagedType.U1)] bool value);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "RdpPropertySet_remove", CallingConvention = CallingConvention.Cdecl)]
    [return: MarshalAs(UnmanagedType.U1)]
    internal static unsafe extern bool Remove(RdpPropertySet* handle, DiplomatSliceU8 key);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "RdpPropertySet_contains", CallingConvention = CallingConvention.Cdecl)]
    [return: MarshalAs(UnmanagedType.U1)]
    internal static unsafe extern bool Contains(RdpPropertySet* handle, DiplomatSliceU8 key);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "RdpPropertySet_get_int", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatOptionLong GetInt(RdpPropertySet* handle, DiplomatSliceU8 key);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "RdpPropertySet_get_string", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultVoidIronRdpError GetString(RdpPropertySet* handle, DiplomatSliceU8 key, DiplomatWrite* writeable);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "RdpPropertySet_validate", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultVoidIronRdpError Validate(RdpPropertySet* handle, CertificateValidationMode certificateValidation);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "RdpPropertySet_destroy", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void Destroy(RdpPropertySet* handle);
}