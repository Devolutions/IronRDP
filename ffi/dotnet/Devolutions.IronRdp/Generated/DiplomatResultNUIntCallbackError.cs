using System;
using System.Runtime.InteropServices;

namespace Devolutions.IronRdp.Raw;

using Devolutions.IronRdp;
using Devolutions.IronRdp.Diplomat;

[StructLayout(LayoutKind.Sequential)]
internal partial struct DiplomatResultNUIntCallbackError
{
    [StructLayout(LayoutKind.Explicit)]
    private unsafe struct InnerUnion
    {
        [FieldOffset(0)] internal nuint ok;
        [FieldOffset(0)] internal CallbackError err;
    }

    private InnerUnion _inner;

    public DiplomatBool IsOk;
    public nuint Ok => IsOk ? _inner.ok : throw new InvalidOperationException("Result does not contain Ok value");
    public CallbackError Err => !IsOk ? _inner.err : throw new InvalidOperationException("Result does not contain Err value");

    internal static DiplomatResultNUIntCallbackError FromOk(nuint ok) => new DiplomatResultNUIntCallbackError
    {
        _inner = new InnerUnion { ok = ok },
        IsOk = true,
    };

    internal static DiplomatResultNUIntCallbackError FromErr(CallbackError err) => new DiplomatResultNUIntCallbackError
    {
        _inner = new InnerUnion { err = err },
        IsOk = false,
    };
}