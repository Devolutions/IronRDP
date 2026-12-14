using System;
using System.Runtime.InteropServices;

namespace Devolutions.IronRdp.Raw;

using Devolutions.IronRdp;
using Devolutions.IronRdp.Diplomat;

[StructLayout(LayoutKind.Sequential)]
internal partial struct DiplomatResultVoidCallbackError
{
    [StructLayout(LayoutKind.Explicit)]
    private unsafe struct InnerUnion
    {
        [FieldOffset(0)] internal CallbackError err;
    }

    private InnerUnion _inner;

    public DiplomatBool IsOk;
    public CallbackError Err => !IsOk ? _inner.err : throw new InvalidOperationException("Result does not contain Err value");

    internal static DiplomatResultVoidCallbackError FromOk() => new DiplomatResultVoidCallbackError
    {
        IsOk = true,
    };

    internal static DiplomatResultVoidCallbackError FromErr(CallbackError err) => new DiplomatResultVoidCallbackError
    {
        _inner = new InnerUnion { err = err },
        IsOk = false,
    };
}