using System;
using System.Runtime.InteropServices;
using Devolutions.IronRdp;
using Devolutions.IronRdp.Diplomat;

namespace Devolutions.IronRdp.Raw;

[StructLayout(LayoutKind.Sequential)]
internal partial struct LocalDeviceList
{

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "LocalDeviceList_usb_devices", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultLocalDeviceListIronRdpError UsbDevices();

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "LocalDeviceList_pnp_devices", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultLocalDeviceListIronRdpError PnpDevices();

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "LocalDeviceList_get_count", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern nuint GetCount(LocalDeviceList* handle);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "LocalDeviceList_instance_id", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultVoidIronRdpError InstanceId(LocalDeviceList* handle, nuint index, DiplomatWrite* writeable);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "LocalDeviceList_name", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultVoidIronRdpError Name(LocalDeviceList* handle, nuint index, DiplomatWrite* writeable);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "LocalDeviceList_is_available", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultBoolIronRdpError IsAvailable(LocalDeviceList* handle, nuint index);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "LocalDeviceList_vendor_id", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultUShortIronRdpError VendorId(LocalDeviceList* handle, nuint index);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "LocalDeviceList_product_id", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern DiplomatResultUShortIronRdpError ProductId(LocalDeviceList* handle, nuint index);

    [DllImport(DiplomatNativeLib.Name, EntryPoint = "LocalDeviceList_destroy", CallingConvention = CallingConvention.Cdecl)]
    internal static unsafe extern void Destroy(LocalDeviceList* handle);
}