using System;
using System.Runtime.InteropServices;

namespace Devolutions.IronRdp.Raw;

using Devolutions.IronRdp;
using Devolutions.IronRdp.Diplomat;

[StructLayout(LayoutKind.Sequential)]
internal partial struct DiplomatResultClientConnectorStateTypeIronRdpError
{
    [StructLayout(LayoutKind.Explicit)]
    private unsafe struct InnerUnion
    {
        [FieldOffset(0)] internal ClientConnectorStateType ok;
        [FieldOffset(0)] internal IronRdpError* err;
    }

    private InnerUnion _inner;

    public DiplomatBool IsOk;
    public ClientConnectorStateType Ok => IsOk ? _inner.ok : throw new InvalidOperationException("Result does not contain Ok value");
    public unsafe IronRdpError* Err => !IsOk ? _inner.err : throw new InvalidOperationException("Result does not contain Err value");

    internal static DiplomatResultClientConnectorStateTypeIronRdpError FromOk(ClientConnectorStateType ok) => new DiplomatResultClientConnectorStateTypeIronRdpError
    {
        _inner = new InnerUnion { ok = ok },
        IsOk = true,
    };

    internal static unsafe DiplomatResultClientConnectorStateTypeIronRdpError FromErr(IronRdpError* err) => new DiplomatResultClientConnectorStateTypeIronRdpError
    {
        _inner = new InnerUnion { err = err },
        IsOk = false,
    };
}