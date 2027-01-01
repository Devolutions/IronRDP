using System;
using Devolutions.IronRdp.Diplomat;

namespace Devolutions.IronRdp;

public partial class ClientEvent
{
    /// <summary>
    /// <c>Frame</c>: writes the changed region, as opaque BGRA, into <paramref name="buffer"/>, which holds the whole
    /// desktop with <paramref name="stride"/> bytes per row. The rest of the buffer is left as it is.
    /// </summary>
    /// <exception cref="IronRdpException">The event is not a frame, or the buffer is too small.</exception>
    public void CopyFrameToDesktop(Span<byte> buffer, int stride)
    {
        ArgumentOutOfRangeException.ThrowIfNegative(stride);
        unsafe
        {
            fixed (byte* pointer = buffer)
            {
                CopyFrameToDesktop((IntPtr)pointer, buffer.Length, stride);
            }
        }
    }

    /// <summary>
    /// <c>Frame</c>: as <see cref="CopyFrameToDesktop(Span{byte}, int)"/>, into native memory such as the back buffer
    /// of a bitmap.
    /// </summary>
    /// <exception cref="IronRdpException">The event is not a frame, or the buffer is too small.</exception>
    public void CopyFrameToDesktop(IntPtr buffer, int length, int stride)
    {
        ArgumentOutOfRangeException.ThrowIfNegative(length);
        ArgumentOutOfRangeException.ThrowIfNegative(stride);
        unsafe
        {
            BorrowLease<Raw.ClientEvent>? selfLease = null;
            try
            {
                selfLease = _diplomatHandle.Lease(BorrowKind.Shared);
                var slice = new DiplomatSliceMutU8 { Ptr = (byte*)buffer, Len = (nuint)length };
                ThrowOnError(Raw.ClientEvent.CopyFrameToDesktop(selfLease!.Ptr, slice, (nuint)stride));
            }
            finally
            {
                selfLease?.Release();
            }
        }
    }

    /// <summary>
    /// <c>Frame</c>: writes the changed region alone, as opaque BGRA, with <c>4 × RegionWidth</c> bytes per row.
    /// </summary>
    /// <exception cref="IronRdpException">The event is not a frame, or the buffer is too small.</exception>
    public void CopyFrameRegion(Span<byte> buffer)
    {
        unsafe
        {
            fixed (byte* pointer = buffer)
            {
                BorrowLease<Raw.ClientEvent>? selfLease = null;
                try
                {
                    selfLease = _diplomatHandle.Lease(BorrowKind.Shared);
                    var slice = new DiplomatSliceMutU8 { Ptr = pointer, Len = (nuint)buffer.Length };
                    ThrowOnError(Raw.ClientEvent.CopyFrameRegion(selfLease!.Ptr, slice));
                }
                finally
                {
                    selfLease?.Release();
                }
            }
        }
    }

    /// <summary>
    /// <c>PointerBitmap</c>: copies the image of the pointer, as RGBA with premultiplied alpha, <c>4 × Width</c>
    /// bytes per row.
    /// </summary>
    /// <exception cref="IronRdpException">The event is not a pointer bitmap, or the buffer is too small.</exception>
    public void CopyPointer(Span<byte> buffer)
    {
        unsafe
        {
            fixed (byte* pointer = buffer)
            {
                BorrowLease<Raw.ClientEvent>? selfLease = null;
                try
                {
                    selfLease = _diplomatHandle.Lease(BorrowKind.Shared);
                    var slice = new DiplomatSliceMutU8 { Ptr = pointer, Len = (nuint)buffer.Length };
                    ThrowOnError(Raw.ClientEvent.CopyPointer(selfLease!.Ptr, slice));
                }
                finally
                {
                    selfLease?.Release();
                }
            }
        }
    }

    /// <summary><c>PointerBitmap</c>: the image of the pointer, as RGBA with premultiplied alpha.</summary>
    public byte[] GetPointerPixels()
    {
        var pixels = new byte[checked((int)PointerSize)];
        CopyPointer(pixels.AsSpan());
        return pixels;
    }

    private static unsafe void ThrowOnError(Raw.DiplomatResultVoidIronRdpError result)
    {
        if (!result.IsOk)
        {
            throw new IronRdpException(new IronRdpError(result.Err));
        }
    }
}
