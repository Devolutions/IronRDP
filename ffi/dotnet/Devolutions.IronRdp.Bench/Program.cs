using System.Diagnostics;
using System.Runtime.InteropServices;
using System.Security.Cryptography;
using Devolutions.IronRdp;

var label = args.Length > 0 ? args[0] : "run";
#if COPY_RECT
const string Strategy = "copy-rect";
#else
const string Strategy = "full-frame";
#endif

Console.WriteLine("label,strategy,case,median_ns,min_ns,max_ns,managed_bytes_per_op,hash");

foreach (var (pduSize, readSize) in new[] { (1200, 1460), (1200, 8192), (16384, 1460), (16384, 8192) })
{
    Report($"framed {pduSize}B pdu {readSize}B reads", Bench.FramedReadPdu(pduSize, readSize));
}

var (stage, image) = Bench.ConnectedStage(1920, 1080);
var fullFrame = Bench.PaintSurface(stage, image, 0, 0, 1920, 1080);
foreach (var (side, batch, batches) in new[] { (32, 200, 31), (64, 100, 31), (256, 20, 31), (0, 1, 31) })
{
    var damage = side == 0 ? fullFrame : Bench.PaintSurface(stage, image, 100, 100, (ushort)side, (ushort)side);
    var name = side == 0 ? "render 1920x1080 damage" : $"render {side}x{side} damage";
    Report(name, Bench.Render(image, damage, batch, batches));
}

void Report(string name, Result r) =>
    Console.WriteLine($"{label},{Strategy},{name},{r.MedianNs:F1},{r.MinNs:F1},{r.MaxNs:F1},{r.BytesPerOp:F0},{r.Hash}");

record Result(double MedianNs, double MinNs, double MaxNs, double BytesPerOp, string Hash);

static class Bench
{
    public static Result FramedReadPdu(int pduSize, int readSize)
    {
        int count = 8 * 1024 * 1024 / pduSize;
        var bytes = new byte[count * pduSize];
        for (int i = 0; i < count; i++)
        {
            int offset = i * pduSize;
            bytes[offset] = 0x03;
            bytes[offset + 2] = (byte)(pduSize >> 8);
            bytes[offset + 3] = (byte)pduSize;
            for (int j = 4; j < pduSize; j++)
            {
                bytes[offset + j] = (byte)(i * 31 + j);
            }
        }

        var frames = new byte[count][];
        void ReadAll()
        {
            var framed = new Framed<ChunkedReadStream>(new ChunkedReadStream(bytes, readSize));
            for (int i = 0; i < count; i++)
            {
                frames[i] = framed.ReadPdu().GetAwaiter().GetResult().Item2;
            }
        }

        var (median, min, max, perOp) = Measure(ReadAll, 1, 15);
        using var sha = IncrementalHash.CreateHash(HashAlgorithmName.SHA256);
        foreach (var frame in frames)
        {
            sha.AppendData(frame);
        }

        return new Result(median / count, min / count, max / count, perOp / count, Hex(sha.GetHashAndReset()));
    }

    public static unsafe Result Render(DecodedImage image, InclusiveRectangle damage, int batch, int batches)
    {
        int width = image.Width;
        int height = image.Height;
        int stride = width * 4;
        int rowBytes = stride;
        int bitmapLength = rowBytes * height;
        nint bitmap = (nint)NativeMemory.Alloc((nuint)bitmapLength);
        try
        {
#if COPY_RECT
            var frameBuffer = new byte[stride * height];
            image.FillData(frameBuffer);
            frameBuffer.CopyTo(new Span<byte>((void*)bitmap, bitmapLength));

            void RenderOnce()
            {
                image.CopyRectInto(damage, frameBuffer, (nuint)stride);
                int left = damage.Left, top = damage.Top, right = damage.Right, bottom = damage.Bottom;
                int rowLength = (right - left + 1) * 4;
                for (int y = top; y <= bottom; y++)
                {
                    var source = new ReadOnlySpan<byte>(frameBuffer, y * stride + left * 4, rowLength);
                    var destination = new Span<byte>((byte*)bitmap + y * rowBytes + left * 4, rowLength);
                    source.CopyTo(destination);
                }
            }
#else
            void RenderOnce()
            {
                int bufferSize = (int)image.DataSize;
                var buffer = new byte[bufferSize];
                image.FillData(buffer);
                var bitmapSpan = new Span<byte>((void*)bitmap, bitmapLength);
                bitmapSpan.Clear();
                new Span<byte>(buffer).CopyTo(bitmapSpan);
            }
#endif

            var (median, min, max, perOp) = Measure(RenderOnce, batch, batches);
            var hash = Hex(SHA256.HashData(new ReadOnlySpan<byte>((void*)bitmap, bitmapLength)));
            return new Result(median, min, max, perOp, hash);
        }
        finally
        {
            NativeMemory.Free((void*)bitmap);
        }
    }

    static (double Median, double Min, double Max, double BytesPerOp) Measure(System.Action op, int batch, int batches)
    {
        for (int i = 0; i < batch * 3; i++)
        {
            op();
        }

        var perOp = new double[batches];
        long allocated = 0;
        for (int b = 0; b < batches; b++)
        {
            long before = GC.GetAllocatedBytesForCurrentThread();
            long start = Stopwatch.GetTimestamp();
            for (int i = 0; i < batch; i++)
            {
                op();
            }

            long end = Stopwatch.GetTimestamp();
            allocated += GC.GetAllocatedBytesForCurrentThread() - before;
            perOp[b] = (end - start) * 1e9 / Stopwatch.Frequency / batch;
        }

        Array.Sort(perOp);
        return (perOp[batches / 2], perOp[0], perOp[^1], (double)allocated / ((long)batch * batches));
    }

    static string Hex(byte[] hash) => Convert.ToHexString(hash)[..12].ToLowerInvariant();

    static readonly byte[][] HandshakeServerPdus =
    {
        new byte[]
        {
            0x03, 0x00, 0x00, 0x13, 0x0e, 0xd0, 0x00, 0x00, 0x12, 0x34, 0x00,
            0x02, 0x00, 0x08, 0x00, 0x01, 0x00, 0x00, 0x00,
        },
        new byte[]
        {
            0x03, 0x00, 0x00, 0x68, 0x02, 0xf0, 0x80, 0x7f, 0x66, 0x5e, 0x0a, 0x01, 0x00, 0x02, 0x01, 0x00,
            0x30, 0x1a, 0x02, 0x01, 0x22, 0x02, 0x01, 0x03, 0x02, 0x01, 0x00, 0x02, 0x01, 0x01, 0x02, 0x01,
            0x00, 0x02, 0x01, 0x01, 0x02, 0x03, 0x00, 0xff, 0xf8, 0x02, 0x01, 0x02, 0x04, 0x3a, 0x00, 0x05,
            0x00, 0x14, 0x7c, 0x00, 0x01, 0x33, 0x14, 0x76, 0x0a, 0x01, 0x01, 0x00, 0x01, 0xc0, 0x00, 0x4d,
            0x63, 0x44, 0x6e, 0x24, 0x01, 0x0c, 0x10, 0x00, 0x04, 0x00, 0x08, 0x00, 0x01, 0x00, 0x00, 0x00,
            0x08, 0x00, 0x00, 0x00, 0x03, 0x0c, 0x08, 0x00, 0xeb, 0x03, 0x00, 0x00, 0x02, 0x0c, 0x0c, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        },
        new byte[] { 0x03, 0x00, 0x00, 0x0b, 0x02, 0xf0, 0x80, 0x2e, 0x00, 0x00, 0x06 },
        new byte[]
        {
            0x03, 0x00, 0x00, 0x22, 0x02, 0xf0, 0x80, 0x68, 0x00, 0x01, 0x03, 0xeb, 0x70, 0x14, 0x80, 0x00,
            0x00, 0x00, 0xff, 0x03, 0x14, 0x00, 0x07, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x04, 0x00,
            0x00, 0x00,
        },
        new byte[]
        {
            0x03, 0x00, 0x00, 0x24, 0x02, 0xf0, 0x80, 0x68, 0x00, 0x01, 0x03, 0xeb, 0x70, 0x16, 0x16, 0x00,
            0x11, 0x00, 0xea, 0x03, 0xea, 0x03, 0x01, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00,
        },
        new byte[]
        {
            0x03, 0x00, 0x00, 0x28, 0x02, 0xf0, 0x80, 0x68, 0x00, 0x01, 0x03, 0xeb, 0x70, 0x1a, 0x1a, 0x00,
            0x17, 0x00, 0xea, 0x03, 0xea, 0x03, 0x01, 0x00, 0x00, 0x02, 0x08, 0x00, 0x28, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x03, 0x00, 0x04, 0x00,
        },
    };

    public static (ActiveStage Stage, DecodedImage Image) ConnectedStage(ushort width, ushort height)
    {
        var builder = ConfigBuilder.New();
        builder.WithUsernameAndPassword("user", "password");
        builder.SetDesktopSize(width, height);
        builder.ClientName = "bench";
        builder.ClientDir = "C:\\Windows\\System32\\mstscax.dll";
        builder.EnableTls = true;
        builder.EnableCredssp = false;
        builder.PerformanceFlags = PerformanceFlags.NewDefault();

        var connector = ClientConnector.New(builder.Build(), "127.0.0.1:33890");
        var buf = WriteBuf.New();
        int i = 0;
        while (!connector.DynState.IsTerminal())
        {
            buf.Clear();
            if (connector.ShouldPerformSecurityUpgrade())
            {
                connector.MarkSecurityUpgradeAsDone();
            }
            else if (connector.NextPduHint() is null)
            {
                connector.StepNoInput(buf);
            }
            else
            {
                connector.Step(HandshakeServerPdus[i++], buf);
            }
        }

        var stage = ActiveStage.New(connector.ConsumeAndCastToClientConnectorState().GetConnectedResult());
        return (stage, DecodedImage.New(PixelFormat.RgbA32, width, height));
    }

    // One SetSurfaceBits (CODEC_ID_NONE, 32 bpp, MS-RDPBCGR §2.2.9.2.1), split into Fast-Path fragments
    // because a Fast-Path PDU carries at most 32,767 bytes.
    public static InclusiveRectangle PaintSurface(ActiveStage stage, DecodedImage image, ushort left, ushort top, ushort width, ushort height)
    {
        int dataLength = width * height * 4;
        var command = new byte[22 + dataLength];
        int right = left + width;
        int bottom = top + height;
        new byte[]
        {
            0x01, 0x00, (byte)left, (byte)(left >> 8), (byte)top, (byte)(top >> 8), (byte)right, (byte)(right >> 8), (byte)bottom, (byte)(bottom >> 8),
            0x20, 0x00, 0x00, 0x00, (byte)width, (byte)(width >> 8), (byte)height, (byte)(height >> 8),
            (byte)dataLength, (byte)(dataLength >> 8), (byte)(dataLength >> 16), (byte)(dataLength >> 24),
        }.CopyTo(command, 0);
        for (int i = 22; i < command.Length; i++)
        {
            command[i] = (byte)(i * 7 + left);
        }

        const int maxFragment = 32000;
        int fragments = (command.Length + maxFragment - 1) / maxFragment;
        InclusiveRectangle? update = null;
        for (int f = 0; f < fragments; f++)
        {
            int offset = f * maxFragment;
            int length = Math.Min(maxFragment, command.Length - offset);
            int fragmentation = fragments == 1 ? 0 : f == 0 ? 2 : f == fragments - 1 ? 1 : 3;
            var pdu = new byte[6 + length];
            pdu[1] = (byte)(0x80 | pdu.Length >> 8);
            pdu[2] = (byte)pdu.Length;
            pdu[3] = (byte)(0x04 | fragmentation << 4);
            pdu[4] = (byte)length;
            pdu[5] = (byte)(length >> 8);
            Array.Copy(command, offset, pdu, 6, length);

            var action = IronRdpPdu.New().FindSize(pdu)!.Action;
            var outputs = stage.Process(image, action, pdu);
            while (outputs.Next() is { } output)
            {
                if (output.EnumType == ActiveStageOutputType.GraphicsUpdate)
                {
                    update = output.GraphicsUpdate;
                }
            }
        }

        return update ?? throw new InvalidOperationException("SetSurfaceBits produced no GraphicsUpdate");
    }
}

sealed class ChunkedReadStream : MemoryStream
{
    private readonly int _readSize;

    public ChunkedReadStream(byte[] buffer, int readSize) : base(buffer)
    {
        _readSize = readSize;
    }

    public override ValueTask<int> ReadAsync(Memory<byte> buffer, CancellationToken cancellationToken = default) =>
        base.ReadAsync(buffer[..Math.Min(buffer.Length, _readSize)], cancellationToken);
}
