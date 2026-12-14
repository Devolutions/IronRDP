using System;
using System.Runtime.InteropServices;

namespace Devolutions.IronRdp.Raw;

using Devolutions.IronRdp;
using Devolutions.IronRdp.Diplomat;

[StructLayout(LayoutKind.Sequential)]
internal partial struct DiplomatResultConfigIronRdpError
{
    [StructLayout(LayoutKind.Explicit)]
    private unsafe struct InnerUnion
    {
        [FieldOffset(0)] internal Config* ok;
        [FieldOffset(0)] internal IronRdpError* err;
    }

    private InnerUnion _inner;

    public DiplomatBool IsOk;
    public unsafe Config* Ok => IsOk ? _inner.ok : throw new InvalidOperationException("Result does not contain Ok value");
    public unsafe IronRdpError* Err => !IsOk ? _inner.err : throw new InvalidOperationException("Result does not contain Err value");

    internal static unsafe DiplomatResultConfigIronRdpError FromOk(Config* ok) => new DiplomatResultConfigIronRdpError
    {
        _inner = new InnerUnion { ok = ok },
        IsOk = true,
    };

    internal static unsafe DiplomatResultConfigIronRdpError FromErr(IronRdpError* err) => new DiplomatResultConfigIronRdpError
    {
        _inner = new InnerUnion { err = err },
        IsOk = false,
    };
}