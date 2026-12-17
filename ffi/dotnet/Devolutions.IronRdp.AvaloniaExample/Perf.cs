using System;
using System.Diagnostics;
using System.IO;
using System.Threading;

namespace Devolutions.IronRdp.AvaloniaExample;

static class Perf
{
    public static readonly (int Width, int Height)? Size = ParseSize(Environment.GetEnvironmentVariable("IRONRDP_PERF_SIZE"));

    static long _renders, _renderTicks, _processes, _processTicks;
    static readonly Timer? _timer;

    static Perf()
    {
        var path = Environment.GetEnvironmentVariable("IRONRDP_PERF_CSV");
        if (path is null)
        {
            return;
        }

        var writer = new StreamWriter(path, false) { AutoFlush = true };
        writer.WriteLine("t_s,renders,render_ms,processes,process_ms,cpu_ms,gc0,gc1,gc2,alloc_mb");
        var process = Process.GetCurrentProcess();
        var clock = Stopwatch.StartNew();
        long renders = 0, renderTicks = 0, processes = 0, processTicks = 0, alloc = GC.GetTotalAllocatedBytes();
        int gc0 = GC.CollectionCount(0), gc1 = GC.CollectionCount(1), gc2 = GC.CollectionCount(2);
        var cpu = process.TotalProcessorTime;
        _timer = new Timer(_ =>
        {
            process.Refresh();
            long r = Interlocked.Read(ref _renders), rt = Interlocked.Read(ref _renderTicks);
            long p = Interlocked.Read(ref _processes), pt = Interlocked.Read(ref _processTicks);
            long a = GC.GetTotalAllocatedBytes();
            int g0 = GC.CollectionCount(0), g1 = GC.CollectionCount(1), g2 = GC.CollectionCount(2);
            var c = process.TotalProcessorTime;
            writer.WriteLine(string.Join(',',
                (clock.ElapsedMilliseconds / 1000.0).ToString("F1"),
                r - renders, Ms(rt - renderTicks).ToString("F1"),
                p - processes, Ms(pt - processTicks).ToString("F1"),
                (c - cpu).TotalMilliseconds.ToString("F0"),
                g0 - gc0, g1 - gc1, g2 - gc2,
                ((a - alloc) / 1048576.0).ToString("F1")));
            (renders, renderTicks, processes, processTicks, alloc, gc0, gc1, gc2, cpu) = (r, rt, p, pt, a, g0, g1, g2, c);
        }, null, 1000, 1000);
    }

    public static void AddRender(long start)
    {
        Interlocked.Increment(ref _renders);
        Interlocked.Add(ref _renderTicks, Stopwatch.GetTimestamp() - start);
    }

    public static void AddProcess(long start)
    {
        Interlocked.Increment(ref _processes);
        Interlocked.Add(ref _processTicks, Stopwatch.GetTimestamp() - start);
    }

    static double Ms(long ticks) => ticks * 1000.0 / Stopwatch.Frequency;

    static (int, int)? ParseSize(string? value)
    {
        var parts = value?.Split('x');
        return parts is { Length: 2 } ? (int.Parse(parts[0]), int.Parse(parts[1])) : null;
    }
}
