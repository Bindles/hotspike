# Portability and measurement: what is proven, on which OS

Goal: an in-process code swap — no listener rebind, no process restart — that can
eventually ship in `iron dev` on Windows, macOS and Linux. This document is the
measurement record and the gate for starting that work. **The `iron-hot`
extraction has not been started**; this step only made the proof measurable and
fixed the platform assumptions that were already wrong.

## Bottom line

| OS | Runtime status | Evidence |
|---|---|---|
| Windows 11 x86_64 | **Measured: the 20-reload gate and 100-reload soak passed (`measure-run-2026-12-07-final-20.txt`, `measure-run-2026-12-07-final-100.txt`; 172 and 492 checks before the two generation-limit checks were added). A clean 175-check run (`archive/measure-runs-2026-12-07/measure-run-2026-12-07-features-r6.txt`) was the earlier absolute-speed baseline.** CI's 5-reload short profile also passes on Windows. | Current performance, loaded-stress result and limits are maintained in `ASSESSMENT.md`; one 4.0 MiB image mapped (unload proven) |
| Linux x86_64 | **CI runtime pass, 5-reload short profile; old workers stay mapped (TLS unload policy), but `HOTSPIKE_MAX_GENERATIONS` bounds a host lifetime (default cap 128; exit 75 at the cap; Unix supervisor restarts).** | GitHub Actions run `50024613860`, commit `ee75c82`, Ubuntu 2 vCPU, polling: build, unit tests, Iron default/driver-free tests and 104 harness checks pass, including the Unix supervisor restart at the generation limit; p50 1.11 s / p95 1.12 s, 14 mapped worker images, RSS 7.2 -> 14.0 MiB over 5 reloads (about +1.0 MiB per reload); no 20/100-reload soak; unload not proven |
| macOS arm64 | **CI runtime pass, 5-reload short profile; old workers stay mapped (TLS unload policy), but `HOTSPIKE_MAX_GENERATIONS` bounds a host lifetime (default cap 128; exit 75 at the cap; Unix supervisor restarts).** | Same run, macOS 5 vCPU, polling: the same jobs pass with `--allow-unload-leak` and 104 harness checks, including the Unix supervisor restart at the generation limit; p50 0.78 s / p95 0.81 s, 17 mapped worker images, RSS 5.1 -> 11.6 MiB over 5 reloads; no 20/100-reload soak; unload not proven |

This machine has no WSL distribution, no Docker and no macOS host, so the
Linux and macOS numbers come from GitHub-hosted runners, not this machine. The
repository-root `.github/workflows/hotspike.yml` runs the short profile on
Ubuntu, macOS and Windows; run `50024613860` on commit `ee75c82` is green on
all three. Linux and macOS pass `--allow-unload-leak` because glibc/dyld keep
old workers mapped while live runtime threads hold TLS destructors (see
below); that flag records the policy and does not prove unload. The CI runs
use 5 reloads and are not a substitute for the 20/100-reload Windows baseline
or for a Linux/macOS soak.

Environment measured: Windows 11 (build 26300), `rustc 1.100.1
x86_64-pc-windows-gnu`, `cargo 1.100.1`, 12 logical CPUs, warm `target/`.
The worker uses the profile in the build table below, iron without the SQL
drivers, and rust-lld (the WinLibs GNU ld is the portable fallback).

## How a run is measured

```sh
# from hotspike/
cargo build -p measure
./target/debug/measure          # ./target/debug/measure.exe on Windows
```

The harness is std-only (no HTTP client, no test framework, no shell scripts), so
the same binary runs on all three platforms. It:

1. builds the host and the worker and starts the host on a **free loopback
   port** (`HOTSPIKE_ADDR`), so runs never share a listener or a port; it
   selects one linker for every cargo invocation (rust-lld on Windows-GNU when
   the toolchain ships it) and reports it, so a measurement cannot depend on
   the shell it was launched from;
2. keeps one cookie jar and one session across every swap;
3. for each scenario, times **the source edit → the first response from the new
   generation** (so the number includes watcher detection, build, load, ABI
   check, migrations and the router swap);
4. restores every file it edited on exit, including after a failed check, and
   kills only the host it started;
5. exits non-zero on any invariant failure and writes
   `target/measure/report.txt`.

The scenarios: twenty clean reloads, a template edit, an 8 s in-flight request, a
compile failure, a failed migration, an ABI mismatch, a deliberate worker panic,
continuous load across a swap, and a manifest edit. The unload proof is read
from the OS — Windows process module list, Linux `/proc/<pid>/maps`, macOS
`vmmap` plus `lsof` — by *filename* (one image, not one memory region), and is
corroborated by RSS: the first reloads fault the image in, and the last five
clean reloads are steady state. The probes and the slope fail closed on Linux
and macOS; `--allow-unload-leak` (`--allow-macos-leak` is an alias) is the
deliberate exception for recording the TLS leak policy, and it skips the slope
too.

## Build profile: 3.54 s standalone → 0.94 s watcher build, 4.51 s → 1.09 s reload

The task has three related numbers, all below: the watcher's own build after a
source edit (the one the user asked to cut), a standalone `cargo build` median,
and the end-to-end reload. All are Windows x86_64, development profile, 12 CPUs,
warm dependency graph. The command is noted where it matters: `cargo rustc` with
extra flags has a different fingerprint from the plain `cargo build` the watcher
runs, and the watcher's in-process build is measured by the host itself.

| Change | Command | Worker build (median) | Artifact |
|---|---|---|---|
| Starting point: full debuginfo, GNU ld, all three DB drivers | cargo build | 3.54 s (3.43–3.71) | 122.4 MiB |
| `[profile.dev] debug = 0` | cargo build | 3.02 s (2.97–3.71) | 33.1 MiB |
| + iron without `sqlite`/`postgres`/`mysql` (rust-lld from here) | cargo build | 2.25 s (2.05–2.69) | 12.9 MiB |
| + `strip = "symbols"` | cargo rustc | 2.04 s (2.04–2.33) | 8.2 MiB |
| + `opt-level = "z"`, `codegen-units = 8` (final profile) | host's cargo build | **0.94 s median (0.94); p95 0.97–0.98 s** (27 builds per run) | **4.0 MiB** |
| **End-to-end reload, harness (twenty clean reloads)** | — | **p50 1.09 s; p95 1.11 s; max 1.24–1.26 s** | **4.0 MiB** |

The final profile is the result of re-testing optimization after debug info and
the SQL drivers were removed. Before that, `opt-level = 1` looked slower
(3.13–3.79 s at 17.6 MiB) because the frontend and linker were still handling
17.6 MiB. At the stripped, driver-free size the opposite is true: optimization
removes enough code that LLVM emits less, the linker places less, and the image
drops from 8.1 to 4.0 MiB. The watcher measures **0.94 s** per real source edit,
40 ms more than the old unoptimized 0.90 s, while `LoadLibrary` falls from
0.34 s to 0.11 s — a net 0.18 s per reload.

Comment-only probes are not a valid build benchmark here: appending a comment
lets incremental compilation skip codegen and measured 0.59–0.62 s. The
final-profile numbers are real constant edits in the harness; the historical
rows are standalone medians. Codegen-unit
sweeps at opt-level 1 measured p50 1.17 s at 6 units, 1.15–1.16 s at 8 and 12,
and 1.18 s at 16 in the checks-off probe; 16 units also grew the image to
7.3 MiB and load to 0.31 s. Eight is the balance. Four units at opt-level 1
was neutral (p50 1.26 s: 1.09 s build, 0.14 s load), and `opt-level = 2` was
worse on real edits (1.12 s build, p50 1.28–1.30 s). Size-first optimization
beat opt-level 1: `"s"` measured p50 1.11–1.12 s with a 4.1 MiB image and
0.113 s load, and `"z"` measured 1.09 s with 4.0 MiB and 0.112 s. At opt-z, 12
units matched p50 1.09 s but built in 0.954 s and loaded in 0.113 s; 16 units
fell to p50 1.11 s with 0.115 s load. Eight remains the balance. Thin LTO
shrank the image to 1.1 MiB and load to 42 ms but took 4.4 s to build and
failed the under-2 s p95 check; not viable.

rust-lld is used from the driver row onward. It is not cleanly separable from
the other changes: its first run measured 2.35 s, a later repeat of the same
configuration 3.2–3.4 s, and a same-command A/B at the 8.1 MiB profile measured
GNU ld 1.08–1.12 s vs rust-lld 0.93–0.94 s. Treat it as a ~0.17 s link gain at
that profile, not a one-second step. At the final 4.0 MiB profile the same
comparison measures 1.13 s vs 1.00 s; the A/B section below isolates it.

What each change did, and what was rejected:

- **Debug info was most of the artifact.** `debug = 0` dropped 122.4 → 33.1 MiB
  but only ~0.5 s: the linker still had 33 MiB of code to place. Cargo also
  passes `-C strip=debuginfo` automatically for `debug = 0`.
- **Optimization became a win only after the artifact shrank.** `opt-level = "z"`
  with the 8-CGU split builds in 0.94 s and produces a 4.0 MiB image;
  `opt-level = 2` builds in 1.12 s and is not smaller enough to pay for itself.
- **`codegen-units = 1` was slower** (2.38–2.47 s) and so was
  `incremental = false` (3.19–3.65 s). At opt-level 1, 6/8/12 units are within
  0.02 s of each other; 16 units is smaller to build but much larger to load.
- **Disabling debug assertions and overflow checks** measured p50 1.13 s, only
  0.02 s faster than the safe profile. Rejected: it weakens exactly the checks
  a development build should keep.
- **The DB drivers were the largest single win after debug info.** SQLite
  (bundled C), tokio-postgres and mysql_async are unconditional in iron today.
  Gating them behind default-on cargo features took the worker from 33.1 to
  12.9 MiB and the build from 3.02 to 2.25 s; with stripping and optimization,
  the artifact is 4.0 MiB.
- **`strip = "symbols"` removes the COFF symbol table but keeps the PE export
  table**, so `libloading` still finds `draw_routes` and
  `iron_abi_fingerprint`; the harness proves the load, swap and panic paths.
  Worker backtraces lose function names.
- **rust-lld** beats the WinLibs GNU ld by ~0.13–0.17 s at these profiles. The
  harness and a hand-started host both select it when the toolchain ships it;
  the probe resolves the toolchain-specific `rust-lld.exe` path. See
  Reproduce.

The resulting profile is in `Cargo.toml`:

```toml
[profile.dev]
debug = 0
strip = "symbols"
opt-level = "z"
codegen-units = 8
```

and the spike's `host`/`handlers` depend on iron with
`default-features = false`. The profile is workspace-wide, so `host`, `measure`
and tests also build at opt-z; a profile change costs a one-time host rebuild
(2.20 s observed), while a steady-state host build is 0.17 s and no host build
happens per worker edit. The reload measurement does not depend on host codegen.
The three features remain on by default for every
other user of iron; the modules and constructors are cfg-gated, and configuring
a disabled driver at startup returns an error instead of silently using memory.

The measured reload spends 0.94–0.95 s in the watcher's build, 2 ms staging,
0.11 s in `LoadLibrary`, ~10 ms average polling, and <5 ms in the ABI check,
migrations, router and swap. The <2 s target is met; **0.77 s is not**, and the
measured floor and its causes are recorded in `FEASIBILITY.md`. What remains is
the 4.0 MiB reachable image and its loader cost, not the harness.

## The 0.94 → 1.08 s worker build: A/B result

The journal/canary verification reported a 1090 ms build median and p50 1.24 s
against the historical 942 ms and 1.09 s. The whole difference was the build
(stage was 2 ms and `LoadLibrary` 112 ms in both), so the suspects were the
worker source, the host-side journal/canary code, the new harness assertions and
the linker.

The worker source was unchanged and the new code is host-only; an interleaved
A/B in one session, using the host's own command (`cargo build -p handlers
--lib`) and a real `const VERSION` edit per sample, isolated the rest:

| Linker | Build samples (ms) | Median | Image |
|---|---|---:|---:|
| WinLibs GNU ld | 1154 1122 1136 1130 1155 1130 1133 1119 | 1131.5 | 4,169,216 B |
| rust-lld | 1005 1002 969 966 993 1087 985 1011 | 997.5 | 4,186,624 B |

That is a 134 ms (12%) link-time difference, and the larger lld image still
loads in 112–113 ms. The full harness, same tree, confirms it end to end:

| Run | Build median | Reload p50 / p95 / max | Checks |
|---|---:|---|---|
| GNU ld | 1083 ms | 1.24 / 1.26 / 1.45 s | 132/132 |
| rust-lld | 944 ms | 1.09 / 1.11 / 1.30 s | 132/132 |
| rust-lld (repeat) | 947 ms | 1.09 / 1.13 / 1.28 s | 132/132 |

The GNU arm set the variable explicitly to `x86_64-w64-mingw32-gcc`, which is
the linker rustc picks by default on this target; the journal-era runs had the
variable unset. It reproduces their 1083–1090 ms / 1.24 s, so the explicit
setting is equivalent. Two earlier lld runs in the same A/B measured 948 and
942 ms with p50 1.09 s; the final pair above re-confirms the restored state.

So the 1.08 s build and 1.24 s reload were **configuration, not code**: those
runs were started from a shell without
`CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER`, and cargo fell back to the WinLibs
GNU ld. The harness now selects rust-lld for every cargo invocation in a run,
reports `worker linker` in its measurements, and asserts that the host inherited
the choice (the build A/B above proves the linker is what moves the time); the
host journal records it as `worker_linker`. A host started by hand takes the same
shared policy: it selects rust-lld when the variable is unset, honours an
explicit value, and shows which path it took in the startup log and status
(`archive/measure-runs-2026-12-07/measure-manual-linker-2026-12-07.txt`). Switching the linker
choice also rebuilds the dependency graph once (26.24 s for the host in the
first A/B run); that is visible in the standalone build metric, never in a
reload sample. Raw samples and the pinned reports are in
`archive/measure-runs-2026-12-07/measure-linker-ab-2026-12-07.txt`, `archive/measure-runs-2026-12-07/measure-run-2026-12-07-linker-ab-gnu.txt`,
`archive/measure-runs-2026-12-07/measure-run-2026-12-07-linker-ab-lld.txt` and
`archive/measure-runs-2026-12-07/measure-run-2026-12-07-linker-ab-lld-r2.txt`.

## Measured on Windows (2026-12-07)

**Current gate numbers and the final checked-in reports are maintained in
[`ASSESSMENT.md`](ASSESSMENT.md).** The Windows section below is the historical
profile detail from the earlier 119-check harness.

The detailed table is run 1 of three consecutive runs of the 119-check harness
as it stood then (twenty clean reloads); the journal and linker work brought it
to 132 checks, which the A/B runs above use. It is pinned at `archive/measure-runs-2026-12-07/measure-run-2026-12-07-final-z-r1.txt`;
the other reports are `archive/measure-runs-2026-12-07/measure-run-2026-12-07-final-z-r2.txt`,
`archive/measure-runs-2026-12-07/measure-run-2026-12-07-final-z-r3.txt` and the 100-reload
`archive/measure-runs-2026-12-07/measure-run-2026-12-07-final-z-tail.txt`. `target/measure/report.txt` is
overwritten by every run, so the dated copies are the record. The final profile
is applied; iterations that failed on the harness's own bugs are not evidence.

| Metric | Value |
|---|---|
| `cargo build -p host` | 0.17 s |
| `cargo build -p handlers`, first warm build | 1.16 s |
| `cargo build -p handlers`, immediately again, no edits | 0.16 s |
| **worker build inside the watcher (median of 27 successful)** | **0.942 s** |
| worker build p95 / max | 0.981 / 1.094 s |
| host ready (load + migrations, worker already built) | 0.51 s |
| host RSS after startup | 8.5 MiB |
| `GET /` p50 / p95, 50 sequential | 0.5 ms / 0.8 ms |
| **clean reload p50 / p95 / p99 / max** | **1.09 s / 1.11 s / 1.24 s / 1.24 s (min 1.07 s; p99 = max at 20 samples)** |
| host RSS after twenty reloads | 8.8 MiB |
| staging copy p50 / p95 | 2 / 2 ms |
| `LoadLibrary` p50 / p95 | 112 / 118 ms |
| total load (library + draw + migrate + router) p50 / p95 | 113 / 119 ms |
| ERB edit → rendered page | 5.0 ms |
| reload with an 8 s request in flight | 1.07 s |
| source edit → compiler error visible | 0.34 s |
| compile failure → recovered generation | 0.69 s |
| source edit → failed migration reported | 1.13 s |
| failed migration → recovered generation | 1.09 s |
| source edit → ABI refusal | 1.09 s |
| ABI refusal → recovered generation | 1.07 s |
| reload under load (3 clients) | 1.11 s |
| requests across that reload | 237 (237 OK, 0 transport errors, 0 non-200) |
| `GET /` p95 / p99 during that reload | 2.0 / 2.5 ms (237 samples) |
| manifest edit → "restart the host" | 0.04 s (0.04–0.54 s depending on the 500 ms check phase) |
| worker libraries on disk at rest | 1 file, 4.0 MiB |
| host RSS at end (after twenty swaps) | 9.6 MiB |
| `target/hot` images in the live process (Windows module list) | **1** |

### Run-to-run spread

Three consecutive runs of the same binary, no source changes between them:

| Run | Clean reload p50 / p95 / p99 / max | Watcher build median / p95 | Requests | RSS last five / total |
|---|---|---|---|---|
| 1 (detailed above) | 1.09 / 1.11 / 1.24 / 1.24 s | 942 / 981 ms | 237/237 | +32 / +296 KiB |
| 2 | 1.09 / 1.11 / 1.26 / 1.26 s | 939 / 978 ms | 237/237 | +0 / +388 KiB |
| 3 | 1.09 / 1.11 / 1.25 / 1.25 s | 941 / 968 ms | 237/237 | +0 / +232 KiB |

All three runs pass 119/119. p50 and p95 are identical in every run (1.09 s and
1.11 s), max is 1.24–1.26 s and the min is 1.05–1.07 s. With 20 samples the p99
index is the last sample, so the 20-run p99 **equals the max** (the reports say
so); the p99 is only resolved in the separate **100-reload tail run**
(`archive/measure-runs-2026-12-07/measure-run-2026-12-07-final-z-tail.txt`, 439/439), which measured p50 1.09 s,
p95 1.11 s, **p99 1.19 s**, max 1.24 s and p99 2.2 ms for the 237 requests
served across the swap. The tail's watcher build was 943 ms median, p95 0.972 s,
max 1.108 s; load stayed at 112 ms median. The 1.24–1.26 s maxima are build-tail
samples (max build 1.094–1.118 s), not a load or swap outlier; the p99 is 1.19 s.

The first-warm-build line varies with cache state (1.13–1.16 s here); the
representative source-change number is the watcher's 0.94 s. Everything else is
from run 1's pinned report.

### What the numbers mean

- **The build is still the reload, but both are smaller.** The reload is 4.1×
  faster (4.51 → 1.09 s); the watcher's build is 0.94 s, down from ~3.6 s. The 1.09 s p50 is 0.94 s building + 0.11 s `LoadLibrary` + 2 ms staging + ~10 ms
  average poll + <5 ms swap. The native-watch runs replace the poll with a
  40 ms settle (plus <1 ms for the health probe), so the final hardening runs
  measure p50 1.03–1.09 s with build medians 904–1001 ms. The no-op build is 0.16 s. The 100-reload tail run
  stayed at p99 1.19 s, max 1.24 s. The 0.77 s target is not met; the measured
  floor and what would be required are in `FEASIBILITY.md`.
- **State continuity is exact, not approximate.** In every clean reload the
  session and the row advanced by the same positive delta (the harness does not
  assume exactly one request, because a status poll could retry). A reset or a
  lost row would break the check.
- **The swap is invisible to traffic.** 237 concurrent requests during every
  reload: all 200, all parsed, and the only versions observed were the old one
  and the new one. No request saw an error page or a half-built router.
- **The old generation is really unloaded.** Windows will not unload a DLL that
  is still mapped, and the live process lists exactly one `target/hot` image
  after twenty swaps. RSS confirms it: 8.5 MiB empty, then 8.8 MiB over twenty
  reloads — +0–32 KiB across the last five and +232–388 KiB total (runs 1–3).
  The 100-reload tail run added +0 KiB across its last five and +440 KiB total,
  ending at 8.9 MiB. A leak cannot plateau: it would add about one 4.0 MiB
  image per reload.
- **Failures fail safe.** A compile error is visible in 0.34 s while the old
  generation keeps serving; a failed migration (1.13 s) and an ABI mismatch
  (1.09 s) likewise leave the old generation up, leave no staged file behind,
  and recover on the next good edit. A manifest edit is deliberately terminal:
  0.04–0.54 s to report "restart the host" depending on where the 500 ms
  framework check lands, no generation change.
- **Templates do not reload code.** An ERB edit renders in 5.0–6.5 ms with the
  generation unchanged.
- **Panics are caught inside the worker.** `/boom` returns 200, the next request
  is still served by the same version, and the host log has no `host/src` panic.

## What is already portable (and what was wrong)

The spike had exactly two Windows assumptions, both in the loader:

| Was | Now |
|---|---|
| `format!("{}.dll", package)` for the worker artifact | `std::env::consts::DLL_PREFIX` + `DLL_SUFFIX` (`handlers.dll`, `libhandlers.so`, `libhandlers.dylib`) |
| staged file named `…-<stamp>.dll` | staged with the platform prefix/suffix |

The naming rule is a pure function with a unit test that checks all three
platforms from whichever one is running:

```sh
cargo test -p host
# test tests::worker_artifact_names_match_each_platform ... ok
```

Everything else in the host is `std` plus `libloading` (LoadLibrary/FreeLibrary,
dlopen/dlclose) and `tokio`; the worker is a `cdylib`; there are no platform
APIs, linker flags or path separators in the logic. The listener address is
configurable (`HOTSPIKE_ADDR`) so a run can never collide with a leftover host.

The harness's platform code is type-checked for the other two targets:

```sh
cargo check -p measure --target x86_64-unknown-linux-gnu   # passes
cargo check -p measure --target x86_64-apple-darwin        # passes
```

That is compile-time evidence only. It proves the `#[cfg]` branches exist and
compile; it does not prove that `dlclose` behaves as expected, which is exactly
what the runtime gate below is for.

Gating the SQL drivers also made the host and worker themselves cross-checkable,
because the bundled SQLite C build no longer runs: both compile for Linux and
macOS from this machine.

```sh
cargo check -p host -p handlers --target x86_64-unknown-linux-gnu   # passes
cargo check -p host -p handlers --target x86_64-apple-darwin        # passes
```

That is still compile-time evidence, not a runtime result; it is also why the
no-driver configuration is a portability step, not only a faster link.

## Platform behavior that can change the design

These are the reasons the plan says "eventually" and not "done":

1. **Linux keeps worker images mapped when TLS destructors are live.** libloading's
   own documentation says `Library::close` "might be a no-op, depending on the
   flags with which the `Library` was opened, what library was opened or other
   platform specifics"
   ([libloading docs](https://docs.rs/libloading/latest/libloading/struct.Library.html#method.close)).
   Linux's `dlclose` unloads only when the reference count reaches zero and no
   other object still needs a symbol from it
   ([dlopen(3)](https://man7.org/linux/man-pages/man3/dlopen.3.html)).
   The 2026-12-17 CI run showed 14 mapped worker `.so` images at the end and
   RSS growth of about 1.0 MiB per reload. glibc also refuses to unload a DSO
   while a live thread holds a TLS destructor registered by it; Iron's view
   engine initializes `thread_local!` `RefCell` values in
   `view/assets.rs` (`ROOTS`) and `view/engine.rs` (`CAPTURES`) on the Tokio
   request threads on every render. Those threads outlive generations, so the
   old image cannot leave the address space. The Linux policy run records
   this; it is not a pass of the unload gate. The host now bounds one process
   lifetime with `HOTSPIKE_MAX_GENERATIONS` (default 128 on Linux/macOS; 0
   disables; startup plus a 100-reload soak stays under the cap) and exits 75
   before loading past the cap, so `host-supervisor.sh`
   can restart it with generation 1. Old images still stay mapped within that
   lifetime; moving render state off TLS is required to prove unload and remove
   the cap.
2. **macOS keeps every generation mapped for the same TLS reason.** dyld
   refuses to unload images that use thread-local storage; the Rust
   unsafe-code-guidelines discussion puts it plainly: "macOS just blocks
   unloading libraries with TLS entirely"
   ([rust-lang/unsafe-code-guidelines#526](https://github.com/rust-lang/unsafe-code-guidelines/issues/526)).
   CI observed 17 mapped worker images at the end and RSS of 11.5 MiB after
   five reloads (5.1 MiB after startup). This is the recorded
   `--allow-unload-leak` policy, not a pass of the unload gate. The bounded
   generation policy is now implemented (`HOTSPIKE_MAX_GENERATIONS`, default
   128 on Linux/macOS, exit 75 at the cap, `host-supervisor.sh` restarts; the
   harness proves both the exit and the Unix restart). A much smaller release
   worker or view state moved off TLS remains work for a true unload proof.
3. **Windows cannot overwrite a loaded DLL.** The stage-copy design already
   handles this: each generation is a new file, and the old file is deleted only
   after the library is unmapped. FreeLibrary runs TLS destructors on the
   unloading thread; other threads leak, which is why worker-owned threads and
   timers are forbidden.
4. **Two statically linked copies of iron exist in one process.** The ABI
   fingerprint catches a source/feature/manifest disagreement, and it includes
   the compiler provenance (`rustc -vV`: release, commit, host) embedded by
   `crates/iron/build.rs`. A toolchain upgrade between host and worker builds is
   therefore refused at load, not called across a changed Rust ABI; the host
   still needs a restart to pick up the new compiler.

## Security posture

- The host defaults to `127.0.0.1:3111`. It **refuses a non-loopback bind** and
  rejects a non-loopback `Host` or `Origin` unless `HOTSPIKE_ALLOW_REMOTE=1` is
  set. This closes DNS-rebinding and cross-origin browser requests; it is still
  not authentication, and the dev host executes freshly built code.
- Worker code is trusted local source. There is no sandbox; reloading a
  malicious edit runs it in the host by design.
- `ABI_FINGERPRINT` covers the crate version, SQL driver features and the
  **compiler provenance** (`rustc -vV`: release, commit, host) embedded by a
  build script. A worker built by another toolchain is refused at load instead
  of being called across a Rust ABI change. This was exercised end to end: a
  stable host building the worker with nightly exited 1 with an ABI mismatch
  (`archive/measure-runs-2026-12-07/measure-toolchain-refusal-2026-12-07.txt`). Manifest, host, iron and
  lockfile changes force a restart through the framework fingerprint.
- `LoadLibrary` maps the image before the ABI value can be read. The host checks
  the fingerprint **before calling any exported worker code**, but the loader
  may already have run DllMain/TLS initializers; loading the user's own build
  output is the trust boundary. A hostile DLL is not isolated.
- Staged workers are copied to absolute paths under `target/hot` and loaded by
  full path; the loader never searches for the worker by name. Exactly one
  staged image remains at rest after a reload.
- A panic that the worker catches does not affect the host; a panic that escapes
  a worker entry point is a foreign exception and aborts the process, so worker
  request code must contain its own panics.
- There is no signature check on the DLL; the trust boundary is the user's own
  build output in the workspace.
- Idle cost before the native watcher: the host used 0.16 CPU-seconds per 10 s
  while idle (1.6% of one
  core) with a 20 ms source poll and a 500 ms framework check.

## The gate before starting `iron-hot`

Do not extract the loader into a crate, generate a host/worker split, or add
`iron dev` until:

1. **Linux (runtime gate met; unload gate open):** the 5-reload CI harness exits
   0 with `--allow-unload-leak`, including reload, session, DB, failure and
   load checks. The strict run without the flag still fails: the probe sees 14
   mapped images and RSS grows. The generation cap is implemented and exercised
   (host exits 75; Unix supervisor restarts; default cap 128), but the unload
   gate remains open until old images leave `/proc/<pid>/maps` and RSS is flat
   after the first generation; an unreadable probe is a failure, not a pass.
2. **macOS (runtime gate met; unload gate open):** the same 5-reload CI run
   passes with `--allow-unload-leak`; `vmmap`/`lsof` see the current library
   and the report records 17 images. Do not remove the flag or call unload
   proven until the image count is one and the RSS slope is measured over all
   20 reloads. The generation cap is implemented and harness-tested; before
   extraction, either move view state off TLS or measure the capped long-run
   memory slope on Linux/macOS.
3. **Windows:** three consecutive runs pass every check (174 at 20 reloads; the
   last 100-reload soak passed 492 checks before the two new limit checks), stay under 2 s (p50
   1.09 s, p95 1.11 s, max 1.24–1.26 s) and keep one mapping. A 100-reload
   tail run must also pass and report its p99 (here p99 1.19 s, max 1.24 s).
   Exact timings vary by a few hundredths, or by a few tenths when a build
   spikes; this is the reference, not a platform to re-litigate.

Any of these is a stop-and-fix, not a note: a request error during a swap, a
version other than the old or new one, a session/row reset, more than one old
mapping, a staged file leak, or a host that dies.

The <2 s reload target is **not** a portability gate. It is a performance target
that the same harness measures; it is met on this machine (p50 1.09 s, p95
1.11 s, max 1.24–1.26 s across three runs; 100-reload p99 1.19 s), and the
profile that achieves it is recorded above. The separate
**0.77 s** target is not met; the measured floor
and the architecture it would require are in `FEASIBILITY.md`. The 5-reload CI
runs measured p50 1.36 s on Linux and p50 0.71 s on macOS with their system
linkers; that is a short hosted-runner check, not a 20/100-reload parity claim.

## Limits of this evidence

- Windows performance is x86_64 only (development profile with debuginfo off
  and symbols stripped). CI adds 5-reload runtime checks on Linux x86_64 and
  macOS arm64 (hosted, noisy); no arm64 Windows, no Linux/macOS 20/100-reload
  soak, no release build.
- **0.77 s was not reached.** The measured floor is p50 1.09 s (minimum 1.05 s);
  the final hardening runs measure p50 1.03–1.09 s with a 40 ms settle.
  `FEASIBILITY.md`
  records the shared-dylib, Cranelift, same-path-cache and ASLR experiments,
  the 0.11 s `LoadLibrary` floor, and the cost of the architectures that could
  plausibly reach 0.77 s.
- `LoadLibrary` costs 0.11 s for the 4.0 MiB image and is the largest fixed cost
  after the build; it roughly scales with image size, plus a fixed
  handler/import component, not with the size of the edit.
- **Native watch on Windows**, with a polling fallback elsewhere. The native
  path content-hashes on notification and measured **0.00–0.03 CPU-seconds per
  10 s** at idle (≤0.3% of one core); the fallback pre-filters with a metadata
  stamp and measured **0.08–0.11** (0.8–1.1%), against 0.16 for the old
  metadata-only poll.
- The staged DLL costs **113–114 ms in `Library::new`** on every reload
  (draw/migrate/router <1 ms each); it is constant across the normal runs and
  the 100-reload soak. This is 10% of the cycle and the reason the micro-worker
  gate says ≤20 ms. The
  fallback still content-hashes before building, but it cannot see a same-size
  write that also preserves the timestamp; the native path can. The
  framework/lock fingerprint still runs every 500 ms on both paths, so idle cost
  is not zero.
- No successful *row-rewriting* migration. The `remove_column` failure is
  rejected before it changes anything (the migration API rebuilds the table);
  `add_column` was applied successfully in an earlier manual run.
- No SSE/WebSocket streaming through `GenerationBody`; no render-heavy
  controllers exercising worker TLS.
- The native watcher content-hashes every worker `.rs` file per notification.
  The polling fallback pre-filters with path + length + mtime; a same-size write
  that preserves the timestamp would be missed there.
- The worker is 4.0 MiB with the drivers gated, optimized and stripped; a worker
  that enables a SQL driver, and a release build, will differ and must be
  measured separately.
- The spike's host and worker disable SQLite/Postgres/MySQL. Those adapters are
  compile-checked with their features but not exercised in this configuration.
- The ORM test modules are gated behind `sqlite` as a whole, not test by test:
  `cargo test --no-default-features --lib` runs 377 tests, while the default run
  keeps 493 lib tests plus 873 doc tests. That means 116 ORM tests — including
  some memory/file cases that would not need a driver — do not run without
  defaults, so the no-default configuration is compile-checked and its core
  suite passes, but its memory/file ORM paths are not exercised. No-default
  doctests pass too (854 passed, 15 ignored); the gated modules take their
  examples with them.
- `strip = "symbols"` removes worker function names from backtraces; host log
  lines still carry host source positions.
- The fixture's `Counter` is a read-modify-write, so the load phase's session and
  row totals are not expected to equal the request count; only the clean-reload
  deltas are asserted.
- `/slow` blocks one host runtime thread for 8 s on purpose: a worker cannot own
  a timer, so this is the only in-flight fixture. It measures the swap, not
  request latency.
- The listener is evidenced by the same process and port plus zero connection
  errors, not by a socket-identity probe; a same-process rebind between
  requests would not be detected.
- The Linux/macOS leak proof is `/proc/<pid>/maps` or `vmmap`/`lsof` image
  names plus the RSS slope; the slope is the backstop if a probe cannot name an
  unlinked image, and it is skipped only when `--allow-unload-leak` asks for
  the TLS leak policy to be recorded.
- `rustc` provenance **is** part of `ABI_FINGERPRINT` via `crates/iron/build.rs`;
  the framework fingerprint separately covers source, lock and host changes.
  A toolchain mismatch is refused at load, not silently called.

## Reproduce

Windows (Git Bash), from `hotspike`:

```sh
cargo build -p measure
./target/debug/measure.exe
echo $?                    # 0 = every check passed
```

No linker export is needed: the harness and a hand-started host both select
rust-lld on Windows-GNU when `CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER` is
unset (~0.17 s off each link). Set that variable explicitly to force another
linker; without rust-lld the build still works with GNU ld, about 0.2 s slower
per reload.

Linux / macOS:

```sh
cargo build -p measure
./target/debug/measure
echo $?                    # 0 = every check passed
```

On Linux and macOS a leaking run exits non-zero by design; add
`--allow-unload-leak` (the old `--allow-macos-leak` spelling still works) only
when the point is to record the TLS policy and size a bound.

The harness leaves `target/measure/report.txt` and `target/measure/host.log`.
It restores `handlers/src/lib.rs`, `handlers/Cargo.toml` and the ERB on exit.
Run one harness at a time: it owns `target/hot` and its log.

## Sources

- [kampffrosch94 — hot reloading Rust](https://kampffrosch94.github.io/posts/hotreloading_rust/) — the host/worker cdylib split this spike follows.
- [johnaustin.io — hot reloading Rust](https://johnaustin.io/articles/2022/hot-reloading-rust) — Windows unload and TLS constraints.
- [libloading `Library`](https://docs.rs/libloading/latest/libloading/struct.Library.html) — close is allowed to be a no-op.
- [dlopen(3)](https://man7.org/linux/man-pages/man3/dlopen.3.html) — the Linux unload conditions.
- [rust-lang/unsafe-code-guidelines#526](https://github.com/rust-lang/unsafe-code-guidelines/issues/526) — macOS refuses to unload TLS images.
