using System;
using System.Collections.Generic;
using System.Threading;

namespace Devolutions.IronRdp.Diplomat;

#nullable enable

/// Frees a Rust-owned <typeparamref name="T"/> by calling its native destructor.
internal unsafe delegate void RustDestructor<T>(T* ptr) where T : unmanaged;

/// <summary>
/// What a wrapper is to its native value: the C# stand-in for <c>Box&lt;T&gt;</c>,
/// <c>&amp;T</c>, or <c>&amp;mut T</c>. Set once at construction.
/// </summary>
internal enum Ownership
{
    /// <c>Box&lt;T&gt;</c>: runs the destructor at the last claim and may take any lease.
    Owned,
    /// <c>&amp;T</c>: edges are versioned, and an exclusive lease is refused.
    SharedView,
    /// <c>&amp;mut T</c>: holds its source exclusively until disposed.
    ExclusiveView,
}

/// <summary>
/// Tracks the native lifetime and active borrow mode for one opaque value.
/// The initial claim belongs to the wrapper. Each borrow lease adds one claim.
/// </summary>
/// <remarks>
/// Two ledgers live in this one object: <see cref="Claims"/> counts who still
/// needs the native value alive, and <see cref="BorrowLedger"/> tracks who is
/// borrowing it right now. They are not separate objects on purpose. C# gives no
/// static guarantee that a borrow ends before the wrapper it came from dies: a
/// view can outlive its source wrapper, and finalizers run in any order. So the
/// one decision that needs both answers — may this handle let go of its edges
/// yet — is made here, from both ledgers: at the last claim
/// (<see cref="DropClaim"/>), and for an exclusive view once its scope has ended
/// and no call is in flight (<see cref="ReleaseScopedEdgesIfReady"/>). When the
/// last claim ends, this runs the native destructor before releasing the
/// value's dependency edges.
/// </remarks>
internal sealed unsafe class RustHandle<T> where T : unmanaged
{
    private T* _ptr;
    private readonly RustDestructor<T>? _destructor;
    private IDisposable?[] _edges;
    private readonly Ownership _ownership;
    // Both ledgers must stay mutable fields: C# calls a method on a readonly
    // struct field through a defensive copy, so the atomics would update the copy.
    private Claims _claims = Claims.Initial;
    private BorrowLedger _borrows;

    private RustHandle(
        T* ptr,
        RustDestructor<T>? destructor,
        Ownership ownership,
        IDisposable?[] edges
    )
    {
        _ptr = ptr;
        _destructor = destructor;
        _ownership = ownership;
        _edges = CaptureEdges(edges, versioned: ownership == Ownership.SharedView);
    }

    /// The C# side owns the pointer and will run its destructor on release.
    internal static RustHandle<T> Owned(T* ptr, RustDestructor<T> destructor) =>
        new RustHandle<T>(ptr, destructor, Ownership.Owned, System.Array.Empty<IDisposable?>());

    /// Owned handle that also roots pins and/or borrow leases in <paramref name="edges"/>.
    internal static RustHandle<T> Owned(T* ptr, RustDestructor<T> destructor, IDisposable?[] edges) =>
        new RustHandle<T>(ptr, destructor, Ownership.Owned, edges);

    /// Rust still owns the pointer; release never runs a destructor. Edges root
    /// what the borrowed value depends on.
    internal static RustHandle<T> Borrowed(T* ptr, Ownership ownership, IDisposable?[] edges) =>
        new RustHandle<T>(ptr, null, ownership, edges);

    internal T* Ptr => _ptr;

    /// Kept for hand-written partial classes (picky's *.Addons.cs guard raw
    /// calls with it); generated code no longer reads it.
    internal bool IsNull => _ptr is null;

    private static IDisposable?[] CaptureEdges(IDisposable?[] edges, bool versioned)
    {
        for (int i = 0; i < edges.Length; i++)
        {
            if (edges[i] is IBorrowLease lease)
            {
                edges[i] = versioned ? lease.TransferVersioned() : lease.Transfer();
            }
        }

        return edges;
    }

    internal long Version => _borrows.Version;

    internal bool IsScopeEnded => _borrows.IsScopeEnded;

    // A lease is a claim plus a borrow, taken in that order so the value cannot
    // be destroyed between the two steps. Either step failing hands back what
    // the other took.
    internal BorrowLease<T> Lease(BorrowKind kind)
    {
        if (kind == BorrowKind.Exclusive && _ownership == Ownership.SharedView)
        {
            throw new InvalidOperationException("This wrapper only carries a shared borrow.");
        }

        _claims.Retain();
        bool borrowed = false;
        try
        {
            _borrows.Acquire(kind);
            borrowed = true;
            if (_borrows.IsScopeEnded)
            {
                throw new InvalidOperationException(
                    "This borrowed view was invalidated by mutation of its source."
                );
            }
            return new BorrowLease<T>(this, kind, AcquireDependencies());
        }
        catch
        {
            if (borrowed)
            {
                ReleaseBorrowKeepingClaim(kind);
            }
            DropClaim();
            throw;
        }
    }

    private IBorrowLease[] AcquireDependencies()
    {
        List<IBorrowLease>? acquired = null;
        try
        {
            foreach (IDisposable? edge in _edges)
            {
                if (edge is IVersionedClaim dependency)
                {
                    (acquired ??= new List<IBorrowLease>()).Add(dependency.Acquire());
                }
            }

            return acquired?.ToArray() ?? System.Array.Empty<IBorrowLease>();
        }
        catch
        {
            if (acquired is not null)
            {
                for (int i = acquired.Count - 1; i >= 0; i--)
                {
                    acquired[i].Dispose();
                }
            }
            throw;
        }
    }

    internal void ReleaseBorrow(BorrowKind kind)
    {
        ReleaseBorrowKeepingClaim(kind);
        DropClaim();
    }

    /// Hands the borrow back but keeps the lifetime claim. Returns the version
    /// a view created from this borrow has to check against.
    internal long ReleaseBorrowKeepingClaim(BorrowKind kind)
    {
        long version = _borrows.Release(kind);
        ReleaseScopedEdgesIfReady();
        return version;
    }

    /// Ends the wrapper's own claim; an exclusive view also ends its scope.
    internal void ReleaseOwnerClaim()
    {
        if (_ownership == Ownership.ExclusiveView && _borrows.EndScope())
        {
            ReleaseScopedEdgesIfReady();
        }

        DropClaim();
    }

    /// Releases one lifetime claim; the last one runs the destructor, then the edges.
    internal void DropClaim()
    {
        if (!_claims.Release())
        {
            return;
        }

        T* ptr = _ptr;
        _ptr = null;
        if (ptr != null && _destructor is not null)
        {
            _destructor(ptr);
        }

        ReleaseEdges();
    }

    // An exclusive view's edges hold its source borrowed. They may go only once
    // the view is both disposed and idle; whichever of those happens second
    // does the release.
    private void ReleaseScopedEdgesIfReady()
    {
        if (_borrows.IsScopeEnded && _borrows.IsFree)
        {
            ReleaseEdges();
        }
    }

    private void ReleaseEdges()
    {
        IDisposable?[] edges = Interlocked.Exchange(ref _edges, System.Array.Empty<IDisposable?>());
        foreach (IDisposable? edge in edges)
        {
            edge?.Dispose();
        }
    }

    /// <summary>
    /// Who still needs the native value alive: the wrapper, every active lease,
    /// and every token a dependent holds. Zero means the destructor may run.
    /// </summary>
    private struct Claims
    {
        private int _count;

        private Claims(int count)
        {
            _count = count;
        }

        internal static Claims Initial => new Claims(1);

        internal void Retain()
        {
            while (true)
            {
                int current = Volatile.Read(ref _count);
                if (current == 0)
                {
                    throw new ObjectDisposedException(typeof(T).Name);
                }

                if (Interlocked.CompareExchange(ref _count, current + 1, current) == current)
                {
                    return;
                }
            }
        }

        /// True when this was the last claim.
        internal bool Release() => Interlocked.Decrement(ref _count) == 0;
    }

    /// <summary>
    /// Who is borrowing right now: a positive count of shared borrows, or -1 for
    /// one exclusive borrow. The version goes up each time an exclusive borrow
    /// ends, so a view taken earlier can tell the value may have changed. For an
    /// exclusive view it also remembers that the view was disposed: the view's
    /// edges may go only once the scope has ended and no call is in flight.
    /// </summary>
    private struct BorrowLedger
    {
        private const int Free = 0;
        private const int Exclusive = -1;

        private int _state;
        private long _version;
        private int _scopeEnded;

        internal long Version => Volatile.Read(ref _version);

        internal bool IsFree => Volatile.Read(ref _state) == Free;

        internal bool IsScopeEnded => Volatile.Read(ref _scopeEnded) != 0;

        /// True only for the call that ends the scope; it ends once.
        internal bool EndScope() => Interlocked.Exchange(ref _scopeEnded, 1) == 0;

        internal void Acquire(BorrowKind kind)
        {
            if (kind == BorrowKind.Exclusive)
            {
                if (Interlocked.CompareExchange(ref _state, Exclusive, Free) != Free)
                {
                    throw new InvalidOperationException("Another borrow is already active.");
                }

                return;
            }

            while (true)
            {
                int current = Volatile.Read(ref _state);
                if (current < Free)
                {
                    throw new InvalidOperationException("An exclusive borrow is already active.");
                }

                if (Interlocked.CompareExchange(ref _state, current + 1, current) == current)
                {
                    return;
                }
            }
        }

        /// Returns the version in effect once this borrow is released. Ending
        /// an exclusive borrow bumps it first: that is the mutation boundary
        /// older views must notice.
        internal long Release(BorrowKind kind)
        {
            if (kind == BorrowKind.Shared)
            {
                long version = Volatile.Read(ref _version);
                Interlocked.Decrement(ref _state);
                return version;
            }

            long nextVersion = Interlocked.Increment(ref _version);
            Volatile.Write(ref _state, Free);
            return nextVersion;
        }
    }
}