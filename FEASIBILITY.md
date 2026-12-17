# 0.77 s hot reload: feasibility and final-version assessment

> **Historical.** The 0.77 s target is deprioritized; the active reliability
> target and current check counts are in [`ASSESSMENT.md`](ASSESSMENT.md). The
> 156- and 476-check numbers below are the historical points they were measured
> at, not the current gate (172 at 20 reloads, 492 at 100).

**Verdict: 0.77 s is not reachable with this worker architecture on Windows.**
The measured reloads span **1.01–1.36 s** (p50 1.03–1.20 s, p95 1.06–1.22 s,
max 1.22–1.36 s). The 2026-12-07 hardening runs include a 40 ms settle and
measure p50 1.03–1.09 s; the earlier runs measured p50 1.09 s. Reaching
0.77 s requires a
different worker boundary (a micro-worker with a stable C ABI) or an unsafe
manual PE loader/JIT, not a profile or linker tweak. At ~1.1 s the feature is
viable as a **development-only** hot reload with the limits below; it is not a
production runtime.

## Where the time goes

Three runs, same binary, 20 clean reloads each (pinned reports
`archive/measure-runs-2026-12-07/measure-run-2026-12-07-final-z-r{1,2,3}.txt`):

| Phase | p50 | p95 | Notes |
|---|---|---|---|
| watcher build (`cargo build -p handlers --lib`) | 939–942 ms | 968–981 ms | 27 successful builds per run |
| staging copy (4.0 MiB) | 2 ms | 2 ms | same disk |
| `LoadLibrary` of the worker image | 112 ms | 118 ms | 28 loads per run |
| migrations + router | < 1 ms | < 1 ms | one migration, memory DB |
| watcher poll | ~10 ms average | 20 ms max | 20 ms interval |
| ABI check + generation swap + first response | < 5 ms | < 5 ms | in-process |
| **end-to-end reload** | **1.09 s** | **1.11 s** | max 1.24–1.26 s |

The fixed load and swap alone are ~0.13 s (0.112 s `LoadLibrary` plus staging,
poll and swap). A 0.77 s reload therefore leaves only **~0.64 s for the entire
build**, including cargo process startup (~0.12–0.16 s), rustc frontend, codegen
and linking a 4.0 MiB cdylib. The current build is 0.94 s inside the watcher; no
setting found in this work closes that gap. A 100-reload tail run measured
p50 1.09 s, p95 1.11 s, p99 1.19 s, max 1.24 s.

## Why the load cannot be made cheap

Load cost roughly follows image size, with a fixed handler/import component, and
it is paid on every changed file:

| File | Size | Fresh-path load |
|---|---|---|
| `version.dll` copy | 30 KB | 3 ms |
| trivial Rust cdylib (static std) | 5.0 MiB | 85 ms |
| `handlers.dll`, earlier opt0 profile | 8.1 MiB | 333 ms |
| `handlers.dll`, final opt-z/8-CGU profile | 4.0 MiB | 112 ms (harness) |
| same path, **unchanged** content | 8.1 MiB | 0.3 ms |
| same path, overwritten with new code | 5.0 MiB | 80 ms |

The 0.3 ms is a Windows loader cache hit for an unchanged file. Overwriting the
file with new code invalidates it: a rewritten 5.0 MiB image costs the same 80 ms
as a fresh path. A leased path pool was implemented and measured; it kept the
2-file invariant broken and did not reduce load, so it was reverted. There is no
safe same-path cache win for code that actually changes.

Optimization is the one lever that moved this number: size-first optimization
cut the image from 8.1 to 4.0 MiB and load from 0.34 to 0.11 s. The trivial
5.0 MiB cdylib still loads in 85 ms, so size is not the only factor; imports and
the handler graph matter too. Disabling ASLR (`--no-dynamicbase`) changed load
from 331 to 329 ms at the old profile, so relocations are not the main cost.

## Attempts that did not reach 0.77

| Attempt | Result | Verdict |
|---|---|---|
| `opt-level = "z"`, `codegen-units = 8` (final) | build 0.94 s, image 4.0 MiB, load 112 ms, reload p50 1.09 s | kept |
| `opt-level = "s"`, 8 units, checks on | build 0.97 s, image 4.1 MiB, load 113 ms, reload p50 1.11–1.12 s | rejected, z is faster |
| `opt-level = "z"`, 12 units | same p50 1.09 s, but build 0.954 s and load 0.113 s | rejected |
| `opt-level = "z"`, 16 units | p50 1.11 s, load 0.115 s | rejected |
| `opt-level = 2`, 8 or 16 units, checks on | build 1.12 s, load 131–134 ms, reload p50 1.28–1.30 s | rejected |
| `opt-level = 1`, 8 units, checks on | build 0.98 s, image 4.9 MiB, load 139 ms, reload p50 1.15 s | superseded |
| `opt-level = 1`, 16 units (checks-off probe) | build 0.85 s but image 7.3 MiB, load 0.31 s, reload p50 1.18 s | rejected |
| `opt-level = 1`, 6 or 12 units, checks on | reload p50 1.17 s / 1.16 s | 8 is the balance |
| `opt-level = 1`, 4 units | reload p50 1.26 s (1.09 s build, 0.14 s load) | neutral |
| `lto = "thin"` at opt-level 1 | build 4.38 s, image 1.1 MiB, load 42 ms, p95 4.49 s, **118/119** (fails under-2 s) | rejected |
| `panic = "abort"` | smaller image, but a worker panic escapes as a foreign exception and aborts the host | rejected (breaks containment) |
| `debug-assertions = false` + `overflow-checks = false` | p50 1.13 s at opt-level 1, only 0.02 s faster than its safe profile | rejected (weakens checks) |
| poll 250 ms → 20 ms | reload 1.37–1.40 → 1.26–1.27 s at the old profile | keep 20 ms |
| `--icf=all` link | no repeatable gain | rejected |
| `--no-dynamicbase` | load 329 vs 331 ms at 8.1 MiB | rejected |
| leased same-path staging | load unchanged on new content; 2 files | reverted |
| shared iron `dylib` + `prefer-dynamic` | worker 294 KB, load 28 ms — but rustc frontend took **15.5 s even for a one-line crate** against iron's dylib metadata | blocked |
| Cranelift backend (nightly) | 866 ms build, 10.5 MB artifact | rejected |
| MSVC / `link.exe` / incremental PE | toolchain not installed; GNU ld has no incremental PE mode | unavailable |

The opt-level result reverses the earlier finding. With full debug info and all
three SQL drivers, optimizing cost more than it saved (3.13–3.79 s at 17.6 MiB).
After `debug = 0`, stripping and driver gating, optimization emits less code
than it adds: a real edit builds in 0.94 s and produces a 4.0 MiB image, versus
0.90 s and 8.1 MiB unoptimized. Size-first (`"z"`) beat speed-first (`1`) and
size-balanced (`"s"`). Comment-only probes understated all optimized builds
(0.59–0.62 s) because incremental compilation can skip codegen; the watcher's
real-edit numbers are the evidence. Thin LTO is the clearest rejected extreme:
it cuts load to 42 ms but takes 4.4 s per build and misses the <2 s target.

The shared-dylib result is the important one: it proves the load half is
solvable (28 ms), but Rust's dylib metadata makes the compile half an order of
magnitude worse. A smaller **micro-worker** would need a stable C ABI rather
than linking iron's Rust metadata. The shared-dylib, Cranelift and ASLR rows
were exploratory probes whose logs were not retained; the 0.77 s verdict does
not depend on them, because the measured build plus `LoadLibrary` floor is
already 1.05 s.

## What would actually reach 0.77

1. **Micro-worker with a stable C ABI.** A worker DLL containing only the app's
   handlers, calling a preloaded host runtime through `extern "C"` tables.
   Estimated build 0.25–0.35 s, load 5–20 ms, total ~0.3–0.4 s. Cost: redesign
   the controller/context/DB/view boundary; unsafe FFI; no direct use of iron's
   Rust APIs; likely slower request paths; months of work and a new class of
   ABI bugs. This is the only route with plausible 0.77 s and production
   semantics, and it is a steep rewrite, not a tuning change.
2. **Manual PE mapping / code JIT.** Map relocatable images without
   `LoadLibrary`, or patch functions into a running image. Could reach tens of
   milliseconds, but must reimplement relocations, TLS, SEH/unwind tables and
   import resolution, sign the result, and defend a RWX/JIT surface. Not
   acceptable for a framework's default dev path.
3. **Toolchain/OS help.** An incremental PE linker or a loader that reuses
   unchanged sections would help; none is available in the installed GNU
   toolchain, and MSVC is not installed. This is outside the project.

## Can the current feature ship?

At ~1.1–1.2 s, as a **dev-only** feature, yes — with explicit limits:

**Proven**

- 119/119 checks in three consecutive runs (20 clean reloads each) and 439/439
  in the historical tail run; the final harness is 156 checks (149 off Windows)
  with 476-check 100-reload native and polling soaks, both p99 ≤ 1.11 s
  (`archive/measure-runs-2026-12-07/measure-solid-2026-12-07.txt`)
  in a 100-reload tail run.
- p50 1.09 s, p95 1.11 s, max 1.24–1.26 s in the 20-reload runs; the
  **100-reload tail is p99 1.19 s, max 1.24 s**. The three 20-run p50s and p95s
  are identical; the spread is in max only.
- Session and row advance by the same positive delta on every reload; no reset.
- 237 requests served across every reload under three clients; p95 1.9–2.0 ms,
  p99 2.2–2.6 ms.
- One mapped image and one staged file after every reload; RSS +0–32 KiB over
  the last five reloads and +232–388 KiB total over 20, far below one 4.0 MiB
  image. The 100-reload run added +0 KiB over its last five and +440 KiB total.
- Compile errors, failed migrations and ABI mismatches keep the old generation
  serving and recover on the next edit; a worker panic is caught inside the
  worker and the host keeps serving.
- ABI fingerprint includes crate version, SQL driver features and compiler
  provenance; a worker built by another toolchain is refused at load, which was
  exercised end to end (stable host, nightly worker, exit 1 with an ABI
  mismatch; pinned in `archive/measure-runs-2026-12-07/measure-toolchain-refusal-2026-12-07.txt`). Manifest,
  host, dependency-lock and iron changes force a restart rather than a stale
  worker.

**Costs and cons**

- Windows x86_64 only has runtime evidence. Linux and macOS are compile-checked;
  the loader and unload behavior there is unproven.
- The worker is 4.0 MiB and costs 0.11 s to map on every reload. It is the
  dominant non-build cost and cannot be removed while iron is statically linked.
- Rust compiler/ABI coupling: the host and worker must be built by the same
  toolchain. A compiler upgrade is now detected by the provenance fingerprint
  and refused at load rather than called across a changed ABI, but it still
  requires a host restart.
- Antivirus and disk state move the build between 0.94 and 1.12 s; the p95
  numbers above include that variance, and a slower machine will be slower.
- A development build now runs size-optimized code (`opt-level = "z"`), so
  worker backtraces, stepping and runtime speed are less faithful even though
  debug assertions and overflow checks remain on.
- No sandbox: editing the worker's source and reloading runs that code in the
  host. That is the feature, but it is trusted-code execution, not isolation.
- `GenerationBody` pins a generation for ordinary/streamed bodies. SSE and
  WebSocket upgrades are not exercised; long-lived streams could hold old
  generations and their RSS.
- The native watcher content-hashes every worker `.rs` file on notification.
  The polling fallback pre-filters with path + length + mtime, so a same-size
  write that preserves the timestamp can be missed there. The dev host has no
  authentication.
  Loopback bind, `Host` and `Origin` are enforced unless
  `HOTSPIKE_ALLOW_REMOTE=1` is set.
- Idle cost is not zero: the native watcher plus the 500 ms framework check
  measured 0.00–0.03 CPU-seconds per 10 s (≤0.3% of one core); the polling
  fallback measured 0.08–0.11. The pre-watcher source poll used 0.16, down from
  0.31–0.33 before the framework check was decelerated.
- Loading is the trust boundary: the DLL is mapped before the ABI value can be
  read, so DllMain/TLS has already run when a mismatch is refused. The host
  checks before calling exported code, but it does not sandbox the image.

**Recommendation:** ship the dev reload at ~1.1–1.2 s with these limits
documented. Do not advertise 0.77 s. That target was a historical floor
analysis, not the current priority; the micro-worker/C-ABI prototype is not
funded for speed any more. The active target is reliability and the 1% tail in
[`ASSESSMENT.md`](ASSESSMENT.md).

## Historical decision (2026-12-07): the target was ≤ 0.77 s

> This decision is retained for provenance. It is **not** the active objective;
> 0.77 s was explicitly deprioritized in favor of reliability.

The target moved from 0.7 s to **0.77 s or less**. The measured 1.11–1.20 s
cycle does not meet it, and the 40 ms settle added by the hardened watcher is
not the reason: 0.95–1.00 s of build plus 0.11 s `LoadLibrary` is already
larger than the whole budget before any staging or swap.

The historical proposal reserved **ten working days** for the C-ABI
micro-worker, with explicit success and kill gates. It is not funded or active
now:

| Gate | Target |
|---|---|
| micro-worker build (2 routes, same profile) | ≤ 0.35 s |
| `LoadLibrary` | ≤ 20 ms |
| reload p50 | ≤ 0.60 s (headroom under 0.77) |
| invariants | generation drain, ABI refusal, failed migration, panic containment |

If the spike cannot hold the C boundary or misses 0.60 s at the ten-day gate,
stop and keep the cdylib path. The two smaller experiments stay time-boxed and
must fall back automatically:

- **Subsecond (three days, opt-in):** only for handler-body-only edits. If the
  edit changes module shape, the ABI or a crate it cannot patch, the host must
  build and load the cdylib instead; a failed patch is never served.
- **Wasm (three days, probe):** measure a worker that registers the same two
  routes through a host-owned import table. Keep it only if dispatch and load
  beat the cdylib cycle without losing an invariant; otherwise record the
  measurement and delete the path.

Neither experiment may become the default until it beats the measured cdylib
cycle on this machine and passes the same harness.
