using System;
using System.Runtime.InteropServices;
using Devolutions.IronRdp;
using Devolutions.IronRdp.Diplomat;

namespace Devolutions.IronRdp.Raw;

[StructLayout(LayoutKind.Sequential)]
internal partial struct CameraDeviceIterator
{

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "CameraDeviceIterator_enumerate", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultCameraDeviceIteratorIronRdpError Enumerate();

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "CameraDeviceIterator_len", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern nuint Len(CameraDeviceIterator* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "CameraDeviceIterator_is_empty", CallingConvention = CallingConvention.Cdecl)]
    [return: MarshalAs(UnmanagedType.U1)]
    internal static unsafe extern bool IsEmpty(CameraDeviceIterator* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "CameraDeviceIterator_next", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern CameraDeviceInfo* Next(CameraDeviceIterator* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "CameraDeviceIterator_destroy", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void Destroy(CameraDeviceIterator* handle);
}