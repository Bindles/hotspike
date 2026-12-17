# Windows watcher probe for the hotspike research note.
# This is a probe, not the hotspike host: it uses .NET FileSystemWatcher, which
# is backed by ReadDirectoryChangesW on Windows. It measures:
#   1. write -> Changed event -> debounce -> read + SHA-256
#   2. idle CPU with a 500 ms "framework" hash and either a 20 ms source poll or
#      a native watcher
# Run: powershell.exe -NoProfile -ExecutionPolicy Bypass -File watch_probe.ps1
$ErrorActionPreference = 'Stop'

Add-Type -TypeDefinition @"
using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.Security.Cryptography;
using System.Threading;

public static class HotspikeWatchProbe
{
    const int FileCount = 200;

    static string MakeTree(string name)
    {
        var dir = Path.Combine(Path.GetTempPath(), name);
        Directory.CreateDirectory(dir);
        for (int i = 0; i < FileCount; i++)
            File.WriteAllText(Path.Combine(dir, "file" + i + ".rs"), new string('x', 256));
        return dir;
    }

    static void HashBytes(byte[] bytes)
    {
        using (var sha = SHA256.Create())
            sha.ComputeHash(bytes);
    }

    static void HashTree(string dir)
    {
        foreach (var path in Directory.EnumerateFiles(dir, "*.rs"))
            HashBytes(File.ReadAllBytes(path));
    }

    static void PollTree(string dir)
    {
        foreach (var path in Directory.EnumerateFiles(dir, "*.rs"))
        {
            var info = new FileInfo(path);
            long length = info.Length;
            DateTime modified = info.LastWriteTimeUtc;
            if (length < 0 || modified.Ticks < 0) throw new IOException("bad metadata");
        }
    }

    static double OneLatency(string dir, string file, int debounceMs)
    {
        using (var fsw = new FileSystemWatcher(dir, "*.rs"))
        using (var done = new ManualResetEventSlim(false))
        {
            fsw.NotifyFilter = NotifyFilters.LastWrite | NotifyFilters.FileName | NotifyFilters.Size;
            bool closed = false;
            bool failed = false;
            Timer timer = null;
            timer = new Timer(_ =>
            {
                try
                {
                    var bytes = File.ReadAllBytes(file);
                    HashBytes(bytes);
                }
                catch (ObjectDisposedException)
                {
                    if (!closed) failed = true;
                }
                catch (IOException) { failed = true; }
                catch (UnauthorizedAccessException) { failed = true; }
                finally
                {
                    done.Set();
                }
            }, null, Timeout.Infinite, Timeout.Infinite);
            FileSystemEventHandler handler = (s, e) =>
            {
                if (!closed) timer.Change(debounceMs, Timeout.Infinite);
            };
            fsw.Changed += handler;
            fsw.EnableRaisingEvents = true;
            Thread.Sleep(100);
            var sw = Stopwatch.StartNew();
            File.WriteAllText(file, "edit-" + Guid.NewGuid().ToString("N"));
            bool ok = done.Wait(5000);
            sw.Stop();
            closed = true;
            fsw.EnableRaisingEvents = false;
            fsw.Changed -= handler;
            timer.Dispose();
            return (ok && !failed) ? sw.Elapsed.TotalMilliseconds : -1;
        }
    }

    static double OneDirect(string dir, string file)
    {
        using (var fsw = new FileSystemWatcher(dir, "*.rs"))
        using (var done = new ManualResetEventSlim(false))
        {
            fsw.NotifyFilter = NotifyFilters.LastWrite | NotifyFilters.FileName | NotifyFilters.Size;
            bool failed = false;
            FileSystemEventHandler handler = (s, e) =>
            {
                try
                {
                    HashBytes(File.ReadAllBytes(file));
                }
                catch (IOException) { failed = true; }
                catch (UnauthorizedAccessException) { failed = true; }
                finally
                {
                    done.Set();
                }
            };
            fsw.Changed += handler;
            fsw.EnableRaisingEvents = true;
            Thread.Sleep(100);
            var sw = Stopwatch.StartNew();
            File.WriteAllText(file, "direct-" + Guid.NewGuid().ToString("N"));
            bool ok = done.Wait(5000);
            sw.Stop();
            fsw.EnableRaisingEvents = false;
            fsw.Changed -= handler;
            return (ok && !failed) ? sw.Elapsed.TotalMilliseconds : -1;
        }
    }

    static string Summarize(string label, double[] samples)
    {
        var valid = new List<double>();
        int failures = 0;
        foreach (var sample in samples)
        {
            if (sample >= 0) valid.Add(sample);
            else failures++;
        }
        if (valid.Count == 0)
            return label + ": no successful samples, failures=" + failures;
        valid.Sort();
        int p95 = (int)Math.Ceiling(valid.Count * 0.95) - 1;
        if (p95 < 0) p95 = 0;
        if (p95 >= valid.Count) p95 = valid.Count - 1;
        return label + " p50=" + valid[valid.Count / 2].ToString("F2")
            + " p95=" + valid[p95].ToString("F2")
            + " max=" + valid[valid.Count - 1].ToString("F2")
            + " ms, failures=" + failures;
    }

    public static string Direct(int iterations)
    {
        var dir = MakeTree("hotspike-watch-direct");
        var file = Path.Combine(dir, "edit.rs");
        File.WriteAllText(file, "seed");
        var times = new double[iterations];
        for (int i = 0; i < iterations; i++)
            times[i] = OneDirect(dir, file);
        return Summarize("direct immediate read+SHA256", times);
    }

    static double OneSettled(string dir, string file)
    {
        using (var fsw = new FileSystemWatcher(dir, "*.rs"))
        using (var done = new ManualResetEventSlim(false))
        {
            fsw.NotifyFilter = NotifyFilters.LastWrite | NotifyFilters.FileName | NotifyFilters.Size;
            bool failed = false;
            FileSystemEventHandler handler = (s, e) =>
            {
                var spin = new SpinWait();
                try
                {
                    while (true)
                    {
                        try
                        {
                            HashBytes(File.ReadAllBytes(file));
                            break;
                        }
                        catch (IOException)
                        {
                            if (spin.Count > 100000) { failed = true; break; }
                            spin.SpinOnce();
                        }
                    }
                }
                catch (UnauthorizedAccessException) { failed = true; }
                finally
                {
                    done.Set();
                }
            };
            fsw.Changed += handler;
            fsw.EnableRaisingEvents = true;
            Thread.Sleep(100);
            var sw = Stopwatch.StartNew();
            File.WriteAllText(file, "settled-" + Guid.NewGuid().ToString("N"));
            bool ok = done.Wait(5000);
            sw.Stop();
            fsw.EnableRaisingEvents = false;
            fsw.Changed -= handler;
            return (ok && !failed) ? sw.Elapsed.TotalMilliseconds : -1;
        }
    }

    public static string Settled(int iterations)
    {
        var dir = MakeTree("hotspike-watch-settled");
        var file = Path.Combine(dir, "edit.rs");
        File.WriteAllText(file, "seed");
        var times = new double[iterations];
        for (int i = 0; i < iterations; i++)
            times[i] = OneSettled(dir, file);
        return Summarize("event+retry-until-readable+SHA256", times);
    }

    public static string Latency(int debounceMs, int iterations)
    {
        var dir = MakeTree("hotspike-watch-lat");
        var file = Path.Combine(dir, "edit.rs");
        File.WriteAllText(file, "seed");
        var times = new double[iterations];
        for (int i = 0; i < iterations; i++)
            times[i] = OneLatency(dir, file, debounceMs);
        return Summarize("debounce=" + debounceMs + "ms", times);
    }

    static long IdleCpu(string dir, bool nativeWatch, bool pollSource, bool frameworkEnabled, int seconds)
    {
        using (var fsw = new FileSystemWatcher(dir, "*.rs"))
        {
            Timer framework = null;
            if (frameworkEnabled)
                framework = new Timer(_ => HashTree(dir), null, 0, 500);
            try
            {
                if (nativeWatch)
                {
                    fsw.NotifyFilter = NotifyFilters.LastWrite | NotifyFilters.FileName | NotifyFilters.Size;
                    fsw.EnableRaisingEvents = true;
                }
                var start = Process.GetCurrentProcess().TotalProcessorTime;
                var until = DateTime.UtcNow.AddSeconds(seconds);
                while (DateTime.UtcNow < until)
                {
                    if (pollSource) PollTree(dir);
                    Thread.Sleep(pollSource ? 20 : 100);
                }
                var elapsed = Process.GetCurrentProcess().TotalProcessorTime - start;
                if (framework != null) framework.Change(Timeout.Infinite, Timeout.Infinite);
                fsw.EnableRaisingEvents = false;
                return (long)elapsed.TotalMilliseconds;
            }
            finally
            {
                if (framework != null) framework.Dispose();
            }
        }
    }

    public static string Idle(int seconds)
    {
        var dir = MakeTree("hotspike-watch-idle");
        // Warm both paths, then measure each in the same process.
        IdleCpu(dir, false, true, true, 1);
        IdleCpu(dir, true, false, true, 1);
        long pollOnly = IdleCpu(dir, false, true, false, seconds);
        long watchOnly = IdleCpu(dir, true, false, false, seconds);
        long frameworkOnly = IdleCpu(dir, false, false, true, seconds);
        long pollCombined = IdleCpu(dir, false, true, true, seconds);
        long watchCombined = IdleCpu(dir, true, false, true, seconds);
        return "idle over " + seconds + "s: poll-only=" + pollOnly + "ms, watch-only=" + watchOnly
            + "ms, framework-only=" + frameworkOnly + "ms, poll+framework=" + pollCombined
            + "ms, watch+framework=" + watchCombined + "ms cpu";
    }
}
"@

"latency probe: write -> Changed -> debounce -> read+SHA256, 20 writes each"
[HotspikeWatchProbe]::Direct(20)
[HotspikeWatchProbe]::Settled(20)
[HotspikeWatchProbe]::Latency(0, 20)
[HotspikeWatchProbe]::Latency(5, 20)
[HotspikeWatchProbe]::Latency(20, 20)
"idle probe: 200 small .rs files; framework hash every 500 ms in both modes"
[HotspikeWatchProbe]::Idle(3)
