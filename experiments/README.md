# Watcher probe

`watch_probe.ps1` is a Windows-only probe used by `../RESEARCH.md`. It is not
the hotspike host and must not be read as an end-to-end reload benchmark.

It measures two things:

1. `WriteAllText` -> `FileSystemWatcher.Changed` -> immediate read, retry until
   readable, or optional timer debounce -> read + SHA-256, over 20 writes per
   mode.
2. Idle CPU over 3 s with 200 small `.rs` files: a 20 ms metadata poll, a native
   watcher, a 500 ms "framework" hash, and the combinations.

Run from this directory:

```powershell
powershell.exe -NoProfile -ExecutionPolicy Bypass -File watch_probe.ps1
```

The checked-in `watch_probe_results.txt` and `watch_probe_results_2.txt` are two
runs on Windows x86_64 on 2026-12-07. They are noisy samples, not a stable
envelope; a later run can fall outside their ranges. The probe uses Windows
PowerShell's .NET Framework, so `Timer` is subject to the default ~15.6 ms timer
quantum; the 5 ms and 20 ms debounce rows show that quantization, not Rust/Tokio
behavior.

The first version of this probe swallowed `IOException` and treated a failed
read as a successful sample. That was a real bug: the corrected direct row
failed **11–12 of 20** immediate reads because the file was still locked or
partially written. Those runs are not valid evidence of sub-millisecond
safe-to-build latency and were replaced.

The useful path is **retry until readable**, then hash: **5.80–5.99 ms p50 /
6.33–7.56 ms p95, zero failures** across two 20-write runs. That is still only
a lower bound: a writer can make a valid but partial file readable and pause.
The report therefore requires an event epoch plus a quiet interval and two equal
hashes before a build; this probe does not implement that settle rule.

Idle CPU is synthetic: the file count, SHA-256 framework hash and 500 ms cadence
are not the host's real workload. The host's idle split was not measured; the
two checked-in runs measured poll-only at 265 and 609 ms CPU, and earlier noisy
reruns reached 781 ms.

Conclusion used in the report: native events are useful for explicit paths,
overflow recovery and lower idle work, but immediate callback reads are unsafe;
retry/settle is mandatory. The raw retry path is a few milliseconds below the
20 ms poll, but a correct quiet-period settle can consume that; treat p50 as
neutral, not faster. Do not add a low-millisecond clock debounce.
