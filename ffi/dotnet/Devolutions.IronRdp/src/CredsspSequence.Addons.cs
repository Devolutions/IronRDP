namespace Devolutions.IronRdp;

// Diplomat can't mark the owner of a borrowed generator as manually disposable.
// The native Dispose method takes an exclusive borrow before dropping the exchange.
public partial class CredsspSequence : IDisposable
{
}
