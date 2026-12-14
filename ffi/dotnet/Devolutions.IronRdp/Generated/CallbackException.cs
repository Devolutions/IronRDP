#nullable enable
using System;

namespace Devolutions.IronRdp;

/// <summary>
/// If <c>CallbackError</c> is an opaque error that borrows from an opaque
/// parameter or the receiver, that source handle is held by <c>Inner</c>'s
/// managed lifetime edge rather than by this exception class.
/// </summary>
public class CallbackException : Exception
{
    public CallbackError Inner { get; }

    public CallbackException(CallbackError inner) : this(inner, null)
    {
    }

    public CallbackException(CallbackError inner, Exception? innerException) : base(
        $"CallbackError: {inner}",
        innerException
    )
    {
        Inner = inner;
    }
}