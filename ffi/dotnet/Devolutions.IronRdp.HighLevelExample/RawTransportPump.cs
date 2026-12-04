using System.Net;
using System.Net.Sockets;
using System.Threading.Channels;
using Devolutions.IronRdp;

sealed class RawTransportPump : IAsyncDisposable
{
    private readonly TcpClient socket;
    private readonly NetworkStream stream;
    private readonly CancellationTokenSource cancellation = new();
    private readonly Channel<byte[]> inbound = Channel.CreateBounded<byte[]>(1);
    private readonly Task reader;
    private readonly byte[] outbound = new byte[16384];
    private byte[]? pending;
    private int offset;
    private bool inputEnded;
    private bool outputEnded;

    private RawTransportPump(TcpClient socket)
    {
        this.socket = socket;
        stream = socket.GetStream();
        reader = ReadAsync();
    }

    public string LocalAddress => ((IPEndPoint)socket.Client.LocalEndPoint!).ToString();

    public static async Task<RawTransportPump> ConnectAsync(string host, int port, CancellationToken cancellation)
    {
        var socket = new TcpClient();
        try
        {
            await socket.ConnectAsync(host, port, cancellation);
            return new RawTransportPump(socket);
        }
        catch
        {
            socket.Dispose();
            throw;
        }
    }

    private async Task ReadAsync()
    {
        try
        {
            while (true)
            {
                var buffer = new byte[16384];
                int count = await stream.ReadAsync(buffer, cancellation.Token);
                await inbound.Writer.WriteAsync(buffer[..count], cancellation.Token);
                if (count == 0) break;
            }
            inbound.Writer.TryComplete();
        }
        catch (OperationCanceledException) when (cancellation.IsCancellationRequested)
        {
            inbound.Writer.TryComplete();
        }
        catch (Exception error)
        {
            inbound.Writer.TryComplete(error);
        }
    }

    public async Task ServiceAsync(HighLevelSession session, CancellationToken cancellation)
    {
        if (pending is null && inbound.Reader.TryRead(out var received))
        {
            if (received.Length == 0)
            {
                session.TransportEndInput();
                inputEnded = true;
            }
            else
            {
                pending = received;
                offset = 0;
            }
        }
        if (!inputEnded && pending is null && inbound.Reader.Completion.IsCompleted)
            await inbound.Reader.Completion;
        if (pending is not null)
        {
            int written = session.TransportWrite(pending[offset..], 1);
            if (written == 0) throw new IOException("Raw transport made no write progress");
            if (written > 0) offset += written;
            if (offset == pending.Length) pending = null;
        }
        if (!outputEnded)
        {
            int count = session.TransportRead(outbound, 1);
            if (count == 0) outputEnded = true;
            if (count > 0) await stream.WriteAsync(outbound.AsMemory(0, count), cancellation);
        }
    }

    public async ValueTask DisposeAsync()
    {
        cancellation.Cancel();
        socket.Dispose();
        await reader;
        cancellation.Dispose();
    }
}
