using System;
using System.Runtime.InteropServices;

namespace Devolutions.IronRdp.Raw;

using Devolutions.IronRdp;
using Devolutions.IronRdp.Diplomat;

[StructLayout(LayoutKind.Sequential)]
internal partial struct DiplomatResultConnectionActivationSequenceIronRdpError
{
    [StructLayout(LayoutKind.Explicit)]
    private unsafe struct InnerUnion
    {
        [FieldOffset(0)] internal ConnectionActivationSequence* ok;
        [FieldOffset(0)] internal IronRdpError* err;
    }

    private InnerUnion _inner;

    public DiplomatBool IsOk;
    public unsafe ConnectionActivationSequence* Ok => IsOk ? _inner.ok : throw new InvalidOperationException("Result does not contain Ok value");
    public unsafe IronRdpError* Err => !IsOk ? _inner.err : throw new InvalidOperationException("Result does not contain Err value");

    internal static unsafe DiplomatResultConnectionActivationSequenceIronRdpError FromOk(ConnectionActivationSequence* ok) => new DiplomatResultConnectionActivationSequenceIronRdpError
    {
        _inner = new InnerUnion { ok = ok },
        IsOk = true,
    };

    internal static unsafe DiplomatResultConnectionActivationSequenceIronRdpError FromErr(IronRdpError* err) => new DiplomatResultConnectionActivationSequenceIronRdpError
    {
        _inner = new InnerUnion { err = err },
        IsOk = false,
    };
}