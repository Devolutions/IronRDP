using System;
using System.Threading;

namespace Devolutions.IronRdp.Diplomat;

#nullable enable

internal enum BorrowKind
{
    Shared,
    Exclusive,
}

internal interface IBorrowLease : IDisposable
{
    IDisposable Transfer();
    IDisposable TransferVersioned();
}

internal interface IVersionedClaim
{
    /// A dependency hold is always a live shared lease on the source.
    IBorrowLease Acquire();
}

internal sealed unsafe class BorrowLease<T> : IBorrowLease where T : unmanaged
{
    private RustHandle<T>? _owner;
    private readonly BorrowKind _kind;
    private IBorrowLease[] _dependencies;

    internal BorrowLease(RustHandle<T> owner, BorrowKind kind, IBorrowLease[] dependencies)
    {
        _owner = owner;
        _kind = kind;
        _dependencies = dependencies;
        Ptr = owner.Ptr;
    }

    internal T* Ptr { get; }

    internal IDisposable Transfer()
    {
        return new BorrowToken(TakeOwner(), _kind, TakeDependencies());
    }

    IDisposable IBorrowLease.Transfer() => Transfer();

    internal IDisposable TransferVersioned()
    {
        RustHandle<T> owner = TakeOwner();
        long version = owner.ReleaseBorrowKeepingClaim(_kind);
        VersionedClaim token = new VersionedClaim(owner, version);
        try
        {
            ReleaseDependencies(TakeDependencies());
            return token;
        }
        catch
        {
            token.Dispose();
            throw;
        }
    }

    IDisposable IBorrowLease.TransferVersioned() => TransferVersioned();

    public void Dispose()
    {
        RustHandle<T>? owner = Interlocked.Exchange(ref _owner, null);
        if (owner is null)
        {
            return;
        }

        try
        {
            ReleaseDependencies(TakeDependencies());
        }
        finally
        {
            owner.ReleaseBorrow(_kind);
        }
    }

    private RustHandle<T> TakeOwner()
    {
        RustHandle<T>? owner = Interlocked.Exchange(ref _owner, null);
        if (owner is null)
        {
            throw new ObjectDisposedException(nameof(BorrowLease<T>));
        }

        return owner;
    }

    private IBorrowLease[] TakeDependencies() => Take(ref _dependencies);

    private static IBorrowLease[] Take(ref IBorrowLease[] dependencies)
    {
        IBorrowLease[] taken = dependencies;
        dependencies = System.Array.Empty<IBorrowLease>();
        return taken;
    }

    private static void ReleaseDependencies(IBorrowLease[] dependencies)
    {
        for (int i = dependencies.Length - 1; i >= 0; i--)
        {
            dependencies[i].Dispose();
        }
    }

    private sealed class BorrowToken : IDisposable
    {
        private RustHandle<T>? _owner;
        private readonly BorrowKind _kind;
        private IBorrowLease[] _dependencies;

        internal BorrowToken(RustHandle<T> owner, BorrowKind kind, IBorrowLease[] dependencies)
        {
            _owner = owner;
            _kind = kind;
            _dependencies = dependencies;
        }

        public void Dispose()
        {
            RustHandle<T>? owner = Interlocked.Exchange(ref _owner, null);
            if (owner is null)
            {
                return;
            }

            try
            {
                ReleaseDependencies(Take(ref _dependencies));
            }
            finally
            {
                owner.ReleaseBorrow(_kind);
            }
        }
    }

    /// A claim on the source plus the version the view saw. It holds no borrow;
    /// each call re-borrows through <see cref="IVersionedClaim.Acquire"/>.
    private sealed class VersionedClaim : IVersionedClaim, IDisposable
    {
        private RustHandle<T>? _owner;
        private readonly long _version;

        internal VersionedClaim(RustHandle<T> owner, long version)
        {
            _owner = owner;
            _version = version;
        }

        IBorrowLease IVersionedClaim.Acquire()
        {
            RustHandle<T>? owner = Volatile.Read(ref _owner);
            if (owner is null)
            {
                throw new ObjectDisposedException(nameof(VersionedClaim));
            }

            if (owner.IsScopeEnded || owner.Version != _version)
            {
                throw Invalidated();
            }

            BorrowLease<T> lease = owner.Lease(BorrowKind.Shared);
            if (!owner.IsScopeEnded && owner.Version == _version)
            {
                return lease;
            }

            lease.Dispose();
            throw Invalidated();
        }

        public void Dispose()
        {
            RustHandle<T>? owner = Interlocked.Exchange(ref _owner, null);
            owner?.DropClaim();
        }

        private static InvalidOperationException Invalidated() =>
            new InvalidOperationException(
                "This borrowed view was invalidated by mutation of its source."
            );
    }
}