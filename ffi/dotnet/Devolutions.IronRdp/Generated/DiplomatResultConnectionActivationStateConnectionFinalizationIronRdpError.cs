using System;
using System.Runtime.InteropServices;

namespace Devolutions.IronRdp.Raw;

using Devolutions.IronRdp;
using Devolutions.IronRdp.Diplomat;

[StructLayout(LayoutKind.Sequential)]
internal partial struct DiplomatResultConnectionActivationStateConnectionFinalizationIronRdpError
{
    [StructLayout(LayoutKind.Explicit)]
    private unsafe struct InnerUnion
    {
        [FieldOffset(0)] internal ConnectionActivationStateConnectionFinalization* ok;
        [FieldOffset(0)] internal IronRdpError* err;
    }

    private InnerUnion _inner;

    public DiplomatBool IsOk;
    public unsafe ConnectionActivationStateConnectionFinalization* Ok => IsOk ? _inner.ok : throw new InvalidOperationException("Result does not contain Ok value");
    public unsafe IronRdpError* Err => !IsOk ? _inner.err : throw new InvalidOperationException("Result does not contain Err value");

    internal static unsafe DiplomatResultConnectionActivationStateConnectionFinalizationIronRdpError FromOk(ConnectionActivationStateConnectionFinalization* ok) => new DiplomatResultConnectionActivationStateConnectionFinalizationIronRdpError
    {
        _inner = new InnerUnion { ok = ok },
        IsOk = true,
    };

    internal static unsafe DiplomatResultConnectionActivationStateConnectionFinalizationIronRdpError FromErr(IronRdpError* err) => new DiplomatResultConnectionActivationStateConnectionFinalizationIronRdpError
    {
        _inner = new InnerUnion { err = err },
        IsOk = false,
    };
}