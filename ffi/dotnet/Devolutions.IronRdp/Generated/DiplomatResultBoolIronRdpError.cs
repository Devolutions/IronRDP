using System;
using System.Runtime.InteropServices;

namespace Devolutions.IronRdp.Raw;

using Devolutions.IronRdp;
using Devolutions.IronRdp.Diplomat;

[StructLayout(LayoutKind.Sequential)]
internal partial struct DiplomatResultBoolIronRdpError
{
    [StructLayout(LayoutKind.Explicit)]
    private unsafe struct InnerUnion
    {
        [FieldOffset(0)] internal byte ok;
        [FieldOffset(0)] internal IronRdpError* err;
    }

    private InnerUnion _inner;

    public DiplomatBool IsOk;
    public bool Ok => IsOk ? _inner.ok != 0 : throw new InvalidOperationException("Result does not contain Ok value");
    public unsafe IronRdpError* Err => !IsOk ? _inner.err : throw new InvalidOperationException("Result does not contain Err value");

    internal static DiplomatResultBoolIronRdpError FromOk(bool ok) => new DiplomatResultBoolIronRdpError
    {
        _inner = new InnerUnion { ok = ok ? (byte)1 : (byte)0 },
        IsOk = true,
    };

    internal static unsafe DiplomatResultBoolIronRdpError FromErr(IronRdpError* err) => new DiplomatResultBoolIronRdpError
    {
        _inner = new InnerUnion { err = err },
        IsOk = false,
    };
}