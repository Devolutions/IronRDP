using System;
using System.Runtime.InteropServices;
using Devolutions.IronRdp;
using Devolutions.IronRdp.Diplomat;

namespace Devolutions.IronRdp.Raw;

[StructLayout(LayoutKind.Sequential)]
internal partial struct VmConnectNativeCredssp
{

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "VmConnectNativeCredssp_new", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultVmConnectNativeCredsspIronRdpError New(DiplomatSliceU8 serverName, DiplomatSliceU8 serverPublicKey);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "VmConnectNativeCredssp_close", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void Close(VmConnectNativeCredssp* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "VmConnectNativeCredssp_step", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultVecU8IronRdpError Step(VmConnectNativeCredssp* handle, DiplomatSliceU8 incoming);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "VmConnectNativeCredssp_is_finished", CallingConvention = CallingConvention.Cdecl)]
    [return: MarshalAs(UnmanagedType.U1)]
    internal static unsafe extern bool IsFinished(VmConnectNativeCredssp* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "VmConnectNativeCredssp_kerberos_authenticated", CallingConvention = CallingConvention.Cdecl)]
    [return: MarshalAs(UnmanagedType.U1)]
    internal static unsafe extern bool KerberosAuthenticated(VmConnectNativeCredssp* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "VmConnectNativeCredssp_next_pdu_hint", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern PduHint* NextPduHint(VmConnectNativeCredssp* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "VmConnectNativeCredssp_destroy", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void Destroy(VmConnectNativeCredssp* handle);
}