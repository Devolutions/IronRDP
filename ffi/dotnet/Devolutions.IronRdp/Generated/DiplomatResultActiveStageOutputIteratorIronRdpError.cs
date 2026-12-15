using System;
using System.Runtime.InteropServices;

namespace Devolutions.IronRdp.Raw;

using Devolutions.IronRdp;
using Devolutions.IronRdp.Diplomat;

[StructLayout(LayoutKind.Sequential)]
internal partial struct DiplomatResultActiveStageOutputIteratorIronRdpError
{
    [StructLayout(LayoutKind.Explicit)]
    private unsafe struct InnerUnion
    {
        [FieldOffset(0)] internal ActiveStageOutputIterator* ok;
        [FieldOffset(0)] internal IronRdpError* err;
    }

    private InnerUnion _inner;

    public DiplomatBool IsOk;
    public unsafe ActiveStageOutputIterator* Ok => IsOk ? _inner.ok : throw new InvalidOperationException("Result does not contain Ok value");
    public unsafe IronRdpError* Err => !IsOk ? _inner.err : throw new InvalidOperationException("Result does not contain Err value");

    internal static unsafe DiplomatResultActiveStageOutputIteratorIronRdpError FromOk(ActiveStageOutputIterator* ok) => new DiplomatResultActiveStageOutputIteratorIronRdpError
    {
        _inner = new InnerUnion { ok = ok },
        IsOk = true,
    };

    internal static unsafe DiplomatResultActiveStageOutputIteratorIronRdpError FromErr(IronRdpError* err) => new DiplomatResultActiveStageOutputIteratorIronRdpError
    {
        _inner = new InnerUnion { err = err },
        IsOk = false,
    };
}