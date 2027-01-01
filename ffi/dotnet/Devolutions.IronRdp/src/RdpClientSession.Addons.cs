using System;
using System.Collections.Generic;
using System.Threading;

namespace Devolutions.IronRdp;

public partial class RdpClientSession
{
    /// <summary>
    /// The events of the session until the last one, of kind <see cref="ClientEventKind.Ended"/>, or until
    /// <paramref name="cancellationToken"/> is cancelled. Enumerate it on a thread of your own: it blocks while it
    /// waits. Dispose of every event.
    /// </summary>
    public IEnumerable<ClientEvent> ReadEvents(CancellationToken cancellationToken = default)
    {
        const uint PollMs = 100;

        while (!cancellationToken.IsCancellationRequested && !IsEnded)
        {
            ClientEvent? clientEvent = NextEvent(PollMs);
            if (clientEvent is not null)
            {
                yield return clientEvent;
            }
        }
    }

    /// <summary>Waits for the next event for up to <paramref name="timeout"/>; <c>null</c> when none came.</summary>
    public ClientEvent? NextEvent(TimeSpan timeout) =>
        NextEvent((uint)Math.Clamp(timeout.TotalMilliseconds, 0, uint.MaxValue));
}
