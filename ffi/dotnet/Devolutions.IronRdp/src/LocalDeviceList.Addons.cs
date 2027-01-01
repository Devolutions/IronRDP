using System.Collections.Generic;

namespace Devolutions.IronRdp;

/// <summary>A device of this computer that a session can redirect.</summary>
/// <param name="InstanceId">For <see cref="ClientConfig.AddUsbDevice"/> or <see cref="ClientConfig.AddPnpDevice"/>.</param>
/// <param name="IsAvailable">A USB device on Windows needs the WinUSB driver.</param>
public sealed record LocalDevice(string InstanceId, string Name, bool IsAvailable, ushort VendorId, ushort ProductId);

public partial class LocalDeviceList
{
    /// <summary>The devices of the list.</summary>
    public IReadOnlyList<LocalDevice> ToList()
    {
        var devices = new List<LocalDevice>();
        for (nuint index = 0; index < Count; index++)
        {
            devices.Add(new LocalDevice(
                InstanceId(index),
                Name(index),
                IsAvailable(index),
                VendorId(index),
                ProductId(index)));
        }

        return devices;
    }

    /// <summary>The USB devices of this computer. It can take a while.</summary>
    public static IReadOnlyList<LocalDevice> ListUsbDevices()
    {
        using LocalDeviceList list = UsbDevices();
        return list.ToList();
    }

    /// <summary>The Plug and Play devices of this computer (MTP and PTP, Windows only). It can take a while.</summary>
    public static IReadOnlyList<LocalDevice> ListPnpDevices()
    {
        using LocalDeviceList list = PnpDevices();
        return list.ToList();
    }
}
