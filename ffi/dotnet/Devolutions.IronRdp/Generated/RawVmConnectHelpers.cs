using System;
using System.Runtime.InteropServices;
using Devolutions.IronRdp;
using Devolutions.IronRdp.Diplomat;

namespace Devolutions.IronRdp.Raw;

[StructLayout(LayoutKind.Sequential)]
internal partial struct VmConnectHelpers
{

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "VmConnectHelpers_encode_preconnection_blob", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultVecU8IronRdpError EncodePreconnectionBlob(DiplomatSliceU8 vmId, [MarshalAs(UnmanagedType.U1)] bool enhancedMode);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "VmConnectHelpers_local_instance_id", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultVoidIronRdpError LocalInstanceId(DiplomatWrite* writeable);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "VmConnectHelpers_destroy", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void Destroy(VmConnectHelpers* handle);
}