using System;
using System.Runtime.InteropServices;

namespace Devolutions.IronRdp.Raw;

using Devolutions.IronRdp;
using Devolutions.IronRdp.Diplomat;

[StructLayout(LayoutKind.Sequential)]
internal partial struct DiplomatResultMonitorLayoutIteratorIronRdpError
{
    [StructLayout(LayoutKind.Explicit)]
    private unsafe struct InnerUnion
    {
        [FieldOffset(0)] internal MonitorLayoutIterator* ok;
        [FieldOffset(0)] internal IronRdpError* err;
    }

    private InnerUnion _inner;

    public DiplomatBool IsOk;
    public unsafe MonitorLayoutIterator* Ok => IsOk ? _inner.ok : throw new InvalidOperationException("Result does not contain Ok value");
    public unsafe IronRdpError* Err => !IsOk ? _inner.err : throw new InvalidOperationException("Result does not contain Err value");

    internal static unsafe DiplomatResultMonitorLayoutIteratorIronRdpError FromOk(MonitorLayoutIterator* ok) => new DiplomatResultMonitorLayoutIteratorIronRdpError
    {
        _inner = new InnerUnion { ok = ok },
        IsOk = true,
    };

    internal static unsafe DiplomatResultMonitorLayoutIteratorIronRdpError FromErr(IronRdpError* err) => new DiplomatResultMonitorLayoutIteratorIronRdpError
    {
        _inner = new InnerUnion { err = err },
        IsOk = false,
    };
}