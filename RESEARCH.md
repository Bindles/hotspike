# Hot reload research: simpler, more solid, faster, lighter

Date: 2026-12-07. Scope: the `hotspike` Windows x86_64 proof, with portability
notes for Linux/macOS. This is a research and design record, not a change to the
loader.

## Contents

- [Executive answer](#executive-answer)
- [The measured baseline](#the-measured-baseline)
- [What is out there](#what-is-out-there)
- [Ranked options for iron](#ranked-options-for-iron)
- [Recommended roadmap](#recommended-roadmap)
- [Design rules](#design-rules-to-keep-it-simple-and-solid)
- [What not to spend time on](#what-not-to-spend-time-on)
- [Sources](#sources)

## Executive answer

The current whole-library swap is still the best **practical** design for iron:
one host process, one worker cdylib, host-owned state, an atomic router swap,
and a 4.0 MiB image. Nothing off the shelf is both faster and safe enough to
replace it today.

There are three useful conclusions:

1. **The next safe win is hardening, not a speed breakthrough: replace polling
   with native events.** Reading in the event callback failed **11–12 of 20**
   writes because the file was still locked or partially written. Retrying until
   the file was readable fixed that: **5.80–5.99 ms p50 / 6.33–7.56 ms p95**,
   zero failures. A requested 5 ms timer debounce still became **~16.4 ms p50**
   and 20 ms became **~32.4 ms p50**, both worse than the current ~10 ms average
   poll. That raw path lacks a quiet period, however; a correct settle rule can
   consume the whole few-millisecond edge. Treat the p50 as neutral, not faster.
   The real gains are removing the 20 ms source-tree walk, getting explicit paths
   for content hashing, and recovering cleanly from overflow. The 500 ms
   framework fingerprint remains unless it too moves to events, so idle CPU does
   not go to zero by default.
2. **The only credible route to 0.77 s is a boundary change, not more linker
   tuning.** A micro-worker with a hand-written C ABI is estimated at
   0.3–0.4 s end to end, but it means redesigning controllers, context, DB and
   views, with months of work. Subsecond-style function patching is the other
   fast route; it is experimental, its docs still describe tip-crate-only
   patching (a newer workspace-replay report is unverified), and external
   measurements do not consistently beat one second.
3. **Do not trade safety or portability for another 20 ms.** Thin LTO, Cranelift,
   `panic = "abort"`, manual PE mapping, and process-per-reload are all worse
   fits here. Keep debug assertions and overflow checks on.

The practical recommendation was: **keep the cdylib design, add a native
watcher plus content-hash fingerprinting, bound/supervise generations, then
spike a C-ABI micro-worker only if sub-second is a hard requirement.** The
watcher, one-slot queue, settle rule, content hashes, overflow rescan and the
health-gated swap are now implemented and measured (p50 1.03–1.09 s in the
final runs; the 40 ms settle is inside that number). The hard target was then set to **≤ 0.77 s**, so
the C-ABI micro-worker spike is funded and time-boxed in `FEASIBILITY.md`.
Subsecond and Wasm remain time-boxed experiments with automatic fallback to the
cdylib path, not an alternate default.

## The measured baseline

Final profile: `opt-level = "z"`, 8 codegen units, debug info off, symbols
stripped, checks enabled. Three 20-reload runs and a 100-reload tail:

| Metric | Value |
|---|---|
| clean reload p50 / p95 / max | 1.09 s / 1.11 s / 1.24–1.26 s |
| 100-reload tail | p99 1.19 s, max 1.24 s |
| worker build in watcher | 0.94 s median |
| `LoadLibrary` / total load | 0.112 s / 0.113 s |
| worker image | 4.0 MiB (4,186,624 B) |
| requests during each swap | 237, all 200 |
| idle cost | 0.16 CPU-seconds per 10 s total (20 ms source poll plus 500 ms framework poll; host split not measured) |
| checks | 119/119 x3, 439/439 tail, host tests 3/3 |

The composed floor is about **1.07 s**: 0.94 build + 0.11 load + ~0.02
staging/poll/swap. The observed minimum is 1.05 s. A 0.77 s target leaves only
~0.64 s for the entire build, so it cannot be met by a linker or profile tweak.
The detection component is too small to move the headline; the watcher work is
about solidity and idle cost, not about reaching 0.77 s. The native watcher
removed the 20 ms source walk from the idle path (0.00–0.03 vs 0.16 CPU-seconds
per 10 s), but its 40 ms settle adds roughly that much latency to every reload. Details and
rejected profiles are in `PORTABILITY.md` and `FEASIBILITY.md`.

### Evidence status

- **Measured on this machine:** 1.09 s p50 / 1.11 s p95, 0.94 s build, 0.112 s
  load, 4.0 MiB image, 237 in-flight requests per reload, host tests 3/3, and
  the watcher probe in `experiments/`.
- **Measured but synthetic:** the idle probe uses 200 tiny files and a SHA-256
  framework hash; it shows shape, not the host's exact CPU split.
- **External/vendor claims, not reproduced here:** hot-lib-reloader, Subsecond,
  Live++/Unreal, .NET EnC, Erlang, abi_stable/stabby, Wasmtime, Wasmer, Envoy,
  Cranelift and ORC.
- **Not measured here:** a C-ABI micro-worker, a Subsecond iron route, a Wasm
  iron worker, and Linux/macOS runtime behavior. The host-integrated watcher is
  now measured (native plus polling fallback, idle CPU and acceptance checks).

## Evaluation criteria

Every option is scored against four things the request names:

- **Simple:** small conceptual surface, no new language/runtime/toolchain in the
  daily loop, no IDL or generated RPC layer unless it buys something large.
- **Solid:** state survives; in-flight requests finish; failures keep the old
  generation; one image at rest; no undefined behavior; no silent stale code.
- **Practical:** works with the existing iron/axum/tokio stack, on stable Rust,
  with a clear fallback when a patch cannot be applied.
- **Fast/light:** reduces build, load, detection, or idle cost without moving
  the cost into request latency or memory.

## What is out there

### 1. Whole-library reload (the current design)

The current host is close to the canonical Rust approach described by
[Robert Krahn](https://robert.kra.hn/posts/hot-reloading-rust) and
[Kampffrosch](https://kampffrosch94.github.io/posts/hotreloading_rust/):
put reloadable code in a dylib, load it with `libloading`, keep state in the
host, and swap. `hot-lib-reloader` packages the same idea with a macro that
generates proxy functions, shadow library names and a file watcher
([docs](https://docs.rs/hot-lib-reloader/latest/hot_lib_reloader)). A newer,
very small `axum-hotreload` crate advertises the same cdylib/router-swap model
for axum ([lib.rs](https://lib.rs/crates/axum-hotreload)).

**What it teaches:** the boundary and staging rules are not accidental; unique
shadow copies, host-owned state and no signature/layout changes are required.
`hot-lib-reloader` defaults to a 500 ms debounce and treats signature changes,
generic hot functions and arbitrary struct-layout changes as unsupported /
undefined behavior, rather than reload-safe edits; it also documents a `tracing`
callsite crash after reload
([docs](https://docs.rs/hot-lib-reloader/latest/hot_lib_reloader)).

**Fit:** this is what `hotspike` already does, with a narrower entry point
(`draw_routes`) and an ABI fingerprint. Adopting `hot-lib-reloader` would add a
macro dependency and a second watcher, not make the load or build faster. Its
most useful idea is a *reload observer* (serialize/flush before swap); iron's
generation pinning already covers in-flight responses, but an observer could
help with future background work.

Splitting hot code into several independently reloaded dylibs is superficially
attractive: only the changed module is built, so a small route could load in
milliseconds. In practice each dylib still pays its own build/link step, and the
split duplicates or shares iron/axum, the allocator, TLS and unwinding state,
multiplies the ABI and generation surface, and turns routing into a dynamic
dispatch problem. It makes the common edit slower and the system less simple;
not a shortcut to 0.77 s.

### 2. Function-level patching: Subsecond, ThinLink, detours

[Subsecond](https://docs.rs/subsecond/latest/subsecond) is the most relevant
cutting-edge Rust project. Calls go through a jump table; an external compiler
tool builds a patch, links fresh code against symbols already in the running
process, and updates the jump table. It explicitly does **not** rewrite process
memory like a detour. It supports Windows x86_64/arm64, Linux, macOS, Wasm,
Android and the iOS simulator; physical iOS devices are not supported. It is
used by Dioxus 0.7 with `dx serve --hotpatch`.

The important caveats are in its own docs:

- The official docs still say it patches only the **tip crate** (the crate
  containing `main.rs`) and that changes in workspace dependencies are ignored;
  a `main.rs` that imports a library does not patch sensibly. A 2026 source
  inspection in Rune reports a `compile_workspace_hotpatch` path that replays
  changed workspace crates in dependency order; that is not independently
  verified here, so treat workspace replay as unproven rather than impossible.
  The tip-crate/protocol constraints are still the documented behavior.
- Struct layout/alignment changes require re-instancing or unwinding; Dioxus
  throws old state away. Statics are tracked but not destructed; thread-locals
  in the tip crate can reset and "sufficiently complex setups might crash or
  even segfault."
- It is experimental and needs a third-party compiler/protocol integration
  (currently the Dioxus CLI). The ThinLink claim is "less than 500 ms" for an
  incremental build on a development profile
  ([docs](https://docs.rs/subsecond/latest/subsecond)); that is an author claim,
  not a server benchmark.
- An independent Rune spike measured **989 ms median / 1,150 ms p95** from save
  to the first output from a patched function, even though patch application
  itself was faster; a conventional incremental body edit took 1.846 s
  ([spike](https://github.com/anomalyco/rune/blob/dev/research/08-spike-hot-patch.md)).
  Subsecond is fast, but not automatically sub-second in a real workflow.

[detour](https://github.com/darfink/detour-rs) and `hotpatch`-style crates patch
function prologues directly. They can redirect a known function with very low
latency, but they suspend/patch threads, need executable memory, and do not
solve Rust codegen, monomorphization, unwinding, or safe state migration. They
are a research tool, not a foundation for arbitrary iron routes.

**Fit:** a hybrid is conceivable: keep the cdylib as the fallback, and add a
Subsecond fast path for edits that only change a wrapped handler body. But iron
routes are closures registered into axum, and a patch that changes types,
routes, middleware, migrations or shared state must fall back to a full reload.
That is a large integration for a body-only optimization, and the external
numbers are not reliably below the current 1.09 s. **Do not make it the
foundation.** A time-boxed spike is now funded because the hard target is
≤ 0.77 s; it is three days and must fall back automatically.

### 3. Production native hot reload: Live++, Unreal, .NET EnC

Live++ (integrated into Unreal Engine Live Coding) rebuilds C++ and patches the
running binary; it is the closest production analogue to a native function-level
patcher. The old UE4 limitation ("reflected header changes are not supported")
is out of date: UE5 Live Coding includes **Object Reinstancing**, enabled by
default, which replaces existing UObject instances so UCLASS/UFUNCTION/USTRUCT/
UENUM/UDELEGATE changes, new functions, new variables and larger refactors can
take effect while running. It is not free: cached raw pointers to reinstanced
objects go stale, pointer cleanup via `ReloadReinstancingCompleteDelegate` and
`ReloadCompleteDelegate` is required, and independent reports document
Blueprint/asset corruption after a bad reinstate. Epic itself says disabling
reinstancing is not recommended because large changes can become unstable
([Epic Live Coding](https://dev.epicgames.com/documentation/unreal-engine/using-live-coding-to-recompile-unreal-engine-applications-at-runtime),
[independent caveat](https://blog.nstar.dev/unreal-engine/live-coding)).
The honest lesson is "structural changes need re-instancing and pointer repair,
not that they are impossible."

.NET Hot Reload has two paths. With the debugger, it uses Edit-and-Continue/JIT
(`ICorDebugModule2::ApplyChanges`); without the debugger, .NET 6+ uses the
Roslyn metadata-updater API (`MetadataUpdater.ApplyUpdate`). Both restrict
startup logic, middleware/service registration, route creation and some
type/interface changes, and both require a Debug build
([JetBrains](https://blog.jetbrains.com/dotnet/2021/12/02/how-rider-hot-reload-works-under-the-hood/),
[Visual Studio Hot Reload](https://learn.microsoft.com/en-us/visualstudio/debugger/hot-reload?view=vs-2022),
[MetadataUpdateHandler](https://learn.microsoft.com/en-us/visualstudio/debugger/hot-reload-metadataupdatehandler?view=vs-2022)).

**What it teaches:** even Live++/UE, with reinstancing, requires pointer repair
and has asset-corruption failure modes; .NET still restricts startup, service,
route and some type edits. Mature tools offer a fast path plus a restart/repair
fallback and invest heavily in validation. A whole-library reload is simpler to
reason about than partial patching and is a perfectly respectable first version.

### 4. Stable ABI micro-workers

Rust has no stable ABI, which is why the current host refuses a worker from a
different compiler. Crates such as
[abi_stable](https://docs.rs/abi_stable/latest/abi_stable/) provide Rust-to-Rust
FFI with load-time type checks and claim compatibility across compiler
versions; [stabby](https://github.com/ZettaScaleLabs/stabby) offers a stable
layout for a subset of types, with caveats around trait objects;
[savefile-abi](https://docs.rs/savefile-abi) takes a serialization-oriented
approach. None of them makes arbitrary Rust types, generics, traits and
unwinding safe across a hot-swapped boundary by magic, and `abi_stable`
explicitly targets plugins "without support for unloading."

The stronger design is deliberately smaller: a **micro-worker with a
hand-written C ABI**. Host owns axum/iron, Tokio, database, sessions, views and
the router. Worker exports a versioned `#[repr(C)]` vtable of pure handler
functions over opaque request/response buffers and host callbacks. No Rust
traits, no generics, no `String`/`Vec` ownership across the boundary, no
unwinding across it. The worker links a tiny API crate instead of iron, axum and
Tokio.

**Fit:** this is the only design with a credible 0.3–0.4 s reload and a stable
compiler boundary. It is also a different framework: controllers, context,
models, views and error handling all need a C-friendly projection. Months, not
days. The hard target of ≤ 0.77 s is that product requirement; the spike is
funded for ten days and its go/no-go gate is below.

A sane go/no-go gate for that project: one real route, host-owned state, a
versioned C vtable, build **≤ 350 ms**, load **≤ 20 ms**, end-to-end p50
**≤ 0.45 s**, and request overhead **≤ 5%** on this harness. Time-box the proof
to 2–3 weeks; if the boundary work cannot hit those numbers, stop rather than
carry a second ABI into the product.

### 5. Wasm / Wasmtime component swap

Wasmtime can AOT-compile a module once and instantiate it repeatedly in
microseconds with `InstancePre`, a pooling allocator and copy-on-write memory
([fast instantiation](https://docs.wasmtime.dev/examples-fast-instantiation.html),
[performance](https://bytecodealliance.org/articles/wasmtime-10-performance)).
Dropping an instance is safe; there is no `dlclose`/TLS/macOS-unload problem, and
the sandbox is a real security boundary. Components compile synchronously and
can be serialized/deserialized as precompiled artifacts
([Component](https://docs.wasmtime.dev/api/wasmtime/component/struct.Component.html)).

The costs are on the other side: a component boundary/IDL, host imports for
DB/views/sessions, a single-threaded Wasm execution model (or threads proposal),
and runtime overhead. One Wasmer study measured a 5–10x penalty for
general-purpose Wasm versus native
([paper](https://dl.acm.org/doi/10.1145/3491204.3527477)); that is not iron's
workload, but it is a warning. Rust's axum/tokio stack does not compile to Wasm
unchanged.

**Fit:** the most interesting option for **sandboxing and portability**, and it
could remove the 0.11 s load entirely. It is not a quick speed win: build time
may stay near 1 s, and the boundary is a rewrite comparable to the C-ABI
micro-worker. Spike only if "safe untrusted worker" or "runs everywhere without
dlclose" becomes a requirement.

### 6. Two-version code servers: Erlang/OTP

Erlang keeps at most two versions of a module: current and old. New calls go to
current; processes already in old code keep running it; loading a third version
purges old and kills processes still there
([Erlang code server](https://www.erlang.org/doc/apps/kernel/code.html),
[code loading](https://www.erlang.org/doc/system/code_loading.html)).

**Fit:** `hotspike` already has the important half: `ArcSwap` publishes a new
generation, and in-flight response bodies pin the old generation until their
last frame. What it lacks is the **bound**: a slow/streaming body can pin an
arbitrary number of generations. Erlang's answer is a hard two-version limit
plus a purge with a defined consequence (kill lingering processes). For iron,
the safe analogue is a generation count/age watchdog with a loud log and a
supervised host restart, not forcibly unmapping memory that a response still
uses. This does not make reload faster, but it makes it more solid and easier to
operate.

### 7. Process isolation / blue-green restart

A supervisor can build a new host, start it on a duplicate listener
(`WSADuplicateSocket` on Windows) or a shared port (`SO_REUSEPORT` on Linux),
then drain the old process. Envoy's hot restart is a mature version of this, and
its documentation explicitly says it is not supported on Windows
([Envoy](https://www.envoyproxy.io/docs/envoy/latest/intro/arch_overview/operations/hot_restart));
Windows socket duplication exists but adds keep-alive/drain complexity. The new
process must rebuild and initialize (build 0.94 s + host ready ~0.5 s), so this
is ~1.4 s at best, with state serialization or shared storage.

**Fit:** simpler failure containment and no unload quirks, but slower and less
transparent to in-flight state. Good as a **fallback/supervisor**, not as the
fast path.

### 8. Build and link tooling

The profile search is genuinely near its floor: `opt-level = "z"` + 8 CGUs beat
`s`, `1`, `2`, 12 and 16 units; thin LTO cut load to 42 ms but took 4.4 s to
build and failed the under-2 s check. Cranelift is not a shortcut for this
worker: a prior probe built in 866 ms but produced a 10.5 MiB artifact, and the
2026 rustc Cranelift goal itself reports only ~10–15% average compile gains
([goal](https://goals.rust-lang.org/2026/improve-cg_clif-performance.html)).
Custom fast build systems (e.g. [Blaze](https://github.com/indexable-inc/blaze))
target other platforms and are not a drop-in for a Cargo workspace.

Cargo itself is not the main cost: the no-op build is 0.16 s, while a real edit
is 0.94 s. Direct rustc might shave process/scheduling overhead, but it means
reconstructing Cargo's exact invocation, dep-info, fingerprints and linker
environment; the Rust compiler survey notes that incremental single-crate
rebuilds remain a known pain point, not a solved one
([2025 survey](https://blog.rust-lang.org/2025/09/10/rust-compiler-performance-survey-2025-results)).
No direct-rustc number has been measured here; the plausible gain is unproven
and small, not worth the fragility. Nightly parallel frontend/daemon work helps
large crates, but this worker is small, the features are unstable, and there is
no measured Windows gain for this harness.

A JIT linker (LLVM ORC) can load relocatable COFF objects and resolve symbols at
runtime ([ORCv2](https://llvm.org/docs/ORCv2.html)), but rustc does not expose a
supported "emit relocatable object, link into the live process" pipeline, and
the Rust ABI, monomorphization, unwinding and std/iron symbol resolution remain
unsolved. ORC is interesting for a future custom codegen path, not a drop-in
replacement for `cargo build` + `LoadLibrary`.

### 9. File watching

Windows `ReadDirectoryChangesW` is the native notification API
([Microsoft](https://learn.microsoft.com/en-us/windows/win32/fileio/obtaining-directory-change-notifications)).
Its fixed buffer can overflow; the correct recovery is a full rescan, not
treating an empty event as success
([Trail of Bits](https://blog.trailofbits.com/2020/03/16/real-time-file-monitoring-on-windows-with-osquery),
[2026 notes](https://danielcosenza.com/posts/win-directory-change-notifications)).
The `notify` crate uses it on Windows and provides a `PollWatcher` fallback for
filesystems/networks where notifications are unreliable.

**Pinned local probe (2026-12-07):** `experiments/watch_probe.ps1` uses .NET
`FileSystemWatcher` (backed by `ReadDirectoryChangesW` on Windows), 20 writes per
mode, and measures from `WriteAllText` through the event, optional timer
debounce, file read and SHA-256. Results are in
`experiments/watch_probe_results.txt` and `..._results_2.txt` (two runs; exact
numbers are noisy samples, not a stable envelope):

| Mode | p50 | p95 | failures |
|---|---:|---:|---:|
| immediate read in event callback | not meaningful | not meaningful | **11–12 / 20** |
| retry until readable + SHA-256 | 5.80–5.99 ms | 6.33–7.56 ms | 0 / 20 |
| timer 0 ms + read + SHA-256 | 5.91–5.96 ms | 6.56–7.12 ms | 0 / 20 |
| timer 5 ms + read + SHA-256 | 16.37–16.48 ms | 18.82–21.32 ms | 0 / 20 |
| timer 20 ms + read + SHA-256 | 32.34–32.35 ms | 32.58–33.40 ms | 0 / 20 |

The immediate-read row is the important negative result: a `Changed` event does
not mean the bytes are available. The retry row is a realistic lower bound for
event-to-readable, not proof that the writer has finished; a writer can make a
valid but partial file readable and then pause. The 5 ms and 20 ms rows are
dominated by Windows timer quantization, not by the event. Do not use a clock
debounce; settle with an event epoch and a quiet interval, then hash. Measure
that quiet interval on the real host; do not assume `sleep(5ms)` means 5 ms.

A second synthetic idle probe (200 small `.rs` files, 3 s, framework hash every
500 ms) measured source poll only **265–609 ms CPU**, native watcher only
**0–15 ms**, framework only **93–109 ms**, poll+framework **703–796 ms**, and
watch+framework **62–109 ms** in the two checked-in runs. This is not the host
and the file count is arbitrary; earlier reruns reached 781 ms for poll-only, so
the idle numbers are noisy. It shows the shape: the source walk is the dominant
idle cost in that setup, while the 500 ms framework hash still costs CPU on its
own.
The host's 0.16 CPU-s/10 s was not split, so do not attribute all of it to the
source walk; move both paths to events or measure the split before claiming
near-zero idle.

**Safe to build is not "an event arrived."** A `Changed` event can fire while
an editor is still writing, and an atomic save is often a temp file plus a
rename over the target. The watcher must watch the directory (not one file),
include Created/Renamed/Deleted, and apply this rule before marking a build:

1. Record the changed path as dirty; do not build inline.
2. Read the file; if it is missing or open fails, keep it dirty and retry.
3. Work from an event epoch. After the first successful read/hash at epoch E,
   wait for a quiet interval with no new event for that path, then read/hash
   again. Publish only if the epoch is unchanged and the two hashes are equal.
   Start with 5 ms and measure the actual elapsed time; Windows timer
   quantization may turn that into ~16 ms. Size + mtime stability is necessary
   but not sufficient: a writer can pause with both unchanged, and immediate
   double reads can both see the same partial prefix. If the real quiet period
   pushes detection to the poll's ~10 ms, accept neutral latency and keep the
   watcher for idle/solidity.
4. If the epoch changes or the hashes differ, keep the path dirty and retry
   from step 2. A writer that pauses longer than the quiet interval is
   indistinguishable from a finished write; document that residual risk and
   prefer editors that save atomically via rename.
5. On rename/delete/recreate, re-stat the target and mark a full source rescan
   when the old path disappears or the watcher reports overflow.
6. Only then publish the path/hash to the build-pending state.

This settle rule is the missing piece in the probe: the immediate-read row
failed most of the time, and the retry row can still read a valid-but-partial
file, so it is a lower bound, not a safe-to-build measurement.

**Fit:** high-value low-risk hardening. Use a native watcher, settle then hash,
coalesce through a one-slot build queue, rescan on overflow/error, and keep a
slow poll as a fallback. Keep watching only `.rs` under `handlers/src`;
templates already render hot without a reload. Do not add a 20–50 ms debounce:
at the measured timer resolution it costs more latency than the current poll.
The expected p50 change is neutral; any raw detection edge can be consumed by
the settle rule. The defensible benefits are lower idle work and fewer missed
writes.

### 10. Fingerprinting and persistence

The pre-watcher fingerprint was path + length + mtime, intentionally cheap. It
could miss a same-size write that preserved the timestamp, and it hashed the
whole source tree every 20 ms. The implemented native watcher makes a **content
hash on events** affordable: it hashes the tree after a settle and compares a
map; the polling fallback keeps the metadata prefilter. This is not a speed
feature; it removes a known correctness hole and makes the watcher's debounce/rescan logic
easier to test.

## Ranked options for iron

Expected p50 is an estimate against the measured 1.09 s baseline, not a claim
until implemented on this harness. Entries marked "estimate" are guesses, not
measurements.

| Rank | Option | Expected p50 | Simplicity | Solidity | Effort | Verdict |
|---|---|---|---|---|---|---|
| 1 | Native watcher + event hash + overflow rescan | measured p50 1.03–1.09 s (settle included); idle 0.00–0.03 vs 0.08–0.11 CPU-s/10 s | high | high | 3–5 days | **Implemented 2026-12-07** |
| 2 | Content hash on events + watcher fallback | no build for identical content | high | higher | 1 day | **Implemented with 1** |
| 3 | Generation observability, supervisor, rollback | health gate and drain bound added | medium | higher | 6–11 days total | **Implemented in stages** |
| 4 | Stable C-ABI micro-worker | estimate ~0.3–0.45 s | low | medium | 10-day spike | **Funded against ≤ 0.77 s** |
| 5 | Subsecond body-patch fast path | estimate ~0.5–1.0 s, uncertain | low | low | 3-day spike | **Time-boxed, opt-in, auto-fallback** |
| 6 | Wasm component worker | unmeasured; no reliable estimate | low | high (sandbox) | months | Research if sandbox/portability matters |
| 7 | Process blue-green restart | estimate ~1.4 s | medium | high | weeks | Supervisor fallback, not speed |
| 8 | Detour/inline function patch | potentially fast, unmeasured | very low | very low | weeks | Do not build on it |
| 9 | Direct rustc / custom build system | unmeasured; maybe −0.05–0.1 s | low | low | weeks | Not worth the fragility |
| 10 | Thin LTO, Cranelift, panic=abort | worse (measured/rejected) | — | lower | — | Do not revisit |

### Why native watcher is ranked first

It is the only option that improves idle work (partially) and operational
behavior without touching the reload boundary, and it may shave raw detection
latency before the settle check:

- retry-until-readable + SHA-256 is 5.80–5.99 ms p50, versus ~10 ms average
  poll, but that has no quiet period; a correct settle check can bring the path
  back to the poll's range. Expect neutral p50, not a headline;
- it removes the 20 ms source-tree metadata walk from the idle path; the 500 ms
  framework fingerprint stays, and the synthetic probe showed that timer alone
  still costs CPU, so "idle near zero" requires moving both to events and
  measuring the host;
- it gives explicit event paths, so content hashing and rescan-on-overflow
  become practical, closing the same-size/same-mtime hole;
- it has a clear fallback (slow poll) and a clear recovery path (full rescan);
- it does not change the worker ABI, staging, state or tests.

The honest framing is **lighter and more solid, with no demonstrated safe p50
gain**. The raw event path is a few milliseconds below the poll only before the
quiet-period check; after it, expect the same range. Build + load are the
bottleneck, not detection.

### Why not a function-level fast path now

Subsecond is impressive, but Dioxus itself calls it experimental, the official
docs still describe tip-crate-only patching (the newer workspace-replay report
is unverified), and its state rules require throwing state away or
re-instancing. Iron's handlers are generic, closure-based axum routes with
shared `Application` state and migrations; a body-only patch would need a
parallel integration and a fallback for every shape change. The external Rune
spike's ~1 s save-to-output is close to the current reload, so the expected win
is not large enough to justify making the main path depend on an experimental
patch protocol.

If this is pursued, do it as a **hybrid experiment**:

1. Keep the cdylib as the only supported path.
2. Move one simple, pure route body into a tip crate and wrap it in
   `subsecond::call`/`HotFn::current`.
3. Measure save → new body output, patch failure, state preservation and
   rollback on this machine.
4. Adopt only if it is reliably below ~0.8 s and the fallback is automatic.

### Why not a micro-worker immediately

The micro-worker is the honest answer to 0.77 s, but it is not a tuning change.
The current worker benefits from iron's types, extractors, views and DB API;
those are exactly what a C boundary cannot carry. The host would need a stable
request/response envelope, host callbacks for sessions/DB/views, a route
descriptor format, panic containment, and a compatibility/versioning story.
That is a new framework layer. Estimate: build 0.25–0.35 s, load 5–20 ms,
request overhead unknown; months of work and a new class of ABI bugs.

A useful intermediate is a **worker API crate** that hides iron internals behind
a narrower, versioned surface while keeping Rust on both sides. It does not
reach 0.77 s, but it makes the current boundary easier to test and is the right
preparation for a future C ABI.

### Why Wasm is interesting but not first

Wasm gives safe instantiation/unload (no `dlclose`, no TLS unload quirk) and
strong sandboxing, and Wasmtime can instantiate precompiled components very
quickly. But the worker still has to be compiled from Rust, the boundary becomes
an IDL/component contract, Tokio/axum/iron do not fit unchanged, and request
overhead is real. It is a multi-month rewrite whose main payoff is safety and
portability, not a guaranteed 0.77 s.

## Recommended roadmap

### Phase 1 — lighter and more solid (rough 3–5 days, no ABI change)

**Status 2026-12-07: implemented.** Native `ReadDirectoryChangesW` plus the
polling fallback, a 40 ms settle (500 ms cap), content hashes, one-slot
follow-up builds and overflow rescans are in `host/src/watch.rs` and the watcher
task. Measured idle: 0.00–0.03 CPU-seconds per 10 s native, 0.08–0.11 polling. The
harness covers a content-identical save and a 20-edit burst (one queued build).
p50 is 1.03–1.09 s with the settle, versus 1.09 s before; this is solidity, not
a speedup.

1. **Native watcher plus a one-slot build queue.** The current `spawn_watcher`
   sleeps 20 ms, fingerprints and `await`s `reload()` inline; there is no
   pending flag or event queue. Add one:
   - state: `HashSet<PathBuf> dirty`, `AtomicU64 event_epoch`, a `Notify` and one
     build worker;
   - watcher task: `ReadDirectoryChangesW` on Windows, `notify`/inotify/FSEvents
     elsewhere, polling fallback; watch the directory, include
     Created/Modified/Renamed/Deleted; insert the path, increment the epoch and
     notify; never build inline;
   - worker: wait, capture epoch E, drain the dirty set, settle/hash (rule
     above), and retry if E changed; if the source stamp is unchanged, clear and
     wait; otherwise build once. Events during `cargo build` leave dirty set for
     one follow-up build, never an unbounded queue;
   - failure: record the failed hash/error and wait for the next event before
     retrying the same content, so a compile error does not hot-loop;
   - overflow/error: full rescan. Do not add a 20–50 ms timer debounce: the probe
     shows Windows timers quantize 5 ms to ~16 ms and 20 ms to ~32 ms.
2. **Content fingerprints on events.** Keep the metadata fast path for the
   fallback poll, but hash changed files and compare a stored map. This closes
   the same-size/same-mtime hole and lets the watcher own correctness instead
   of the 20 ms scan.
3. **Framework fingerprint.** Measure the 500 ms framework path separately. If
   it dominates idle CPU, watch the framework tree too; otherwise leave it and
   do not claim near-zero idle.
4. **Instrumentation.** Log event latency, settle time, hash time, rescan count,
   build queue depth and generation age. Add a status line for the last event
   and number of pending builds.
5. **Tests and acceptance.** Atomic-save/rename, rapid saves, editor temp files,
   same-size/same-mtime writes, watcher overflow, deleted/recreated directory,
   network/fallback path. Accept only if: one build per save burst; no build of
   a partial file; no missed atomic save; p50 within run-to-run noise; measured
   idle split; 119/119 and the 100-reload tail still pass.

### Phase 2a — generation observability (1–2 days)

**Status: implemented** (live/pinned counts, per-stage journal, `pinned_since`,
`drain_warnings`).

1. Track the age and count of live generations. Warn if an old generation is
   pinned beyond a threshold (streaming body, stuck request); expose it on
   `/status`.
2. Keep the two-version invariant visible; do not force-unload a generation that
   a response still holds. Erlang purges and kills; a Rust host must not.

### Phase 2b — supervisor (3–5 days)

Add a supervisor mode: if the host aborts on a foreign worker panic or a failed
load, restart it and re-attach the listener; keep the last error. This is a
separate mechanism from generation accounting and needs its own Windows
listener/restart test.

**Status: restart path exercised 2026-12-07.** `scripts/host-supervisor.ps1`
streams the log and restarts after an unexpected exit (250 ms → 5 s backoff).
Killing the host produced `host exited with code 1`, a 250 ms wait and a new host
on the same port. It does **not** re-attach the old listener: the new process
rebinds it, so in-memory host state is lost and there is a short gap. Exit 75
from the drain bound is logged as a restart request; the harness now triggers it
at a 1.5 s bound (exit 75 with an 8 s request pinned). The harness also starts
the supervisor, kills its host, and requires a new PID on the same port serving
the page, and then again through the drain bound's exit-75 branch. A native
100-reload soak passes with p99 1.10 s and a polling soak with p99 1.09 s, both
with flat RSS; the polling soak found and forced a fix for an edit made during
a polling build being folded into the next metadata baseline, and the drain test
found a supervisor bug where a stderr warning masked exit 75 as code 1 (now
fixed and asserted).

### Phase 2c — health probe and rollback (2–4 days)

Add a pre-promotion health probe (stricter than a post-swap check: the candidate
is probed through its own router before it can receive traffic) and keep the
old generation serving when it fails. Do not run user handlers twice.
This depends on 2a's generation tracking and is not a 2–3 day add-on to it.

**Status: implemented.** The probe requests `HOTSPIKE_HEALTH_PATH` (default
`/db`) through the **candidate's** router after load, before the swap; non-2xx,
transport errors and timeouts quarantine it (old generation keeps serving, staged
file removed). The harness proves it with a missing-route host. The startup
generation is not gated. The probe is one configured route, not a deep check, and
runs after the candidate's migrations.

### Phase 3 — the hard target is ≤ 0.77 s (funded, time-boxed)

1. **C-ABI micro-worker spike (ten days):** one route, host-owned state, opaque
   buffers, `#[repr(C)]` vtable, version field, panic caught inside the worker.
   Benchmark build, load, p50/p95 and request latency against the current
   harness. Gates: build ≤ 0.35 s, load ≤ 20 ms, reload p50 ≤ 0.60 s; stop and
   keep the cdylib if the C boundary cannot hold or 0.60 s is missed.
2. **Subsecond spike:** one pure route body, automatic fallback to the cdylib,
   measure save → output and failure modes. Do not ship it as the default.
3. **Wasm spike:** only if sandboxing/portability is a product requirement;
   measure component build and instantiation, not just a toy module.

## Design rules to keep it simple and solid

- Keep state in the host; the worker registers routes/migrations and does not
  own the listener, runtime, DB, sessions or view engine.
- Keep one exported registration entry point and one ABI fingerprint; add
  versions only when a second boundary exists.
- Never call worker code after its generation is unpinned; pin through the
  response body, as `GenerationBody` does.
- Never hot-swap a change to the framework, host, shared state, manifest or
  `Cargo.lock`; ask for a restart.
- Stage to a unique file; load by absolute path; keep exactly one image at rest.
- Catch worker panics inside the worker; a foreign exception crossing the dylib
  is not catchable by the host.
- Prefer a slow correct fallback (full reload or restart) over a clever partial
  patch with undefined behavior.
- Measure on the real harness; comment-only builds are not evidence.

## What not to spend time on

- **Thin LTO:** 4.4 s builds, p95 4.49 s, 118/119; measured and rejected.
- **Cranelift:** prior probe 866 ms build but 10.5 MiB artifact; compiler goal
  itself reports only ~10–15% average compile gains.
- **`panic = "abort"`:** breaks the worker panic-containment model.
- **Manual PE mapping / section patching:** reimplements relocations, TLS,
  unwind/SEH and import resolution, and creates a RWX/JIT surface.
- **Inline detours as the main path:** thread suspension, executable memory,
  monomorphization and state migration are unsolved for arbitrary Rust.
- **Process-per-reload as the speed path:** build + startup is ≥1.4 s and state
  handoff is harder than the current in-process swap.
- **Direct rustc/custom build system:** an unmeasured ~0.05–0.1 s at best, for a
  brittle reimplementation of Cargo's environment.
- **Replacing the whole design with `hot-lib-reloader`:** same dylib/load model;
  no load or build win, and its macro adds restrictions without iron's router
  boundary.

## Sources

Primary sources used above:

- [Subsecond crate documentation](https://docs.rs/subsecond/latest/subsecond) —
  jump table, tip-crate limit, state/TLS limits, ThinLink claim, platforms.
- [Dioxus 0.7 release](https://dioxuslabs.com/blog/release-070) and
  [hot-reload architecture](https://github.com/DioxusLabs/dioxus/blob/main/notes/architecture/07-HOTRELOAD.md).
- [Rune Subsecond spike](https://github.com/anomalyco/rune/blob/dev/research/08-spike-hot-patch.md)
  — independent save-to-output measurements and limitations.
- [Rune hot-reload source inspection](https://github.com/anomalyco/rune/blob/dev/research/07-hot-reload.md)
  — pinned Dioxus/Subsecond revision, workspace replay and physical-iOS caveat.
- [hot-lib-reloader documentation](https://docs.rs/hot-lib-reloader/latest/hot_lib_reloader)
  — proxy/dylib model, debounce, signature/generic/type limits, tracing issue.
- [Robert Krahn, Hot Reloading Rust](https://robert.kra.hn/posts/hot-reloading-rust)
  and [Kampffrosch, I hotreload Rust](https://kampffrosch94.github.io/posts/hotreloading_rust/).
- [Epic Live Coding](https://dev.epicgames.com/documentation/unreal-engine/using-live-coding-to-recompile-unreal-engine-applications-at-runtime)
  and [independent Live Coding caveat](https://blog.nstar.dev/unreal-engine/live-coding).
- [Rider: how Hot Reload works](https://blog.jetbrains.com/dotnet/2021/12/02/how-rider-hot-reload-works-under-the-hood/),
  [Visual Studio Hot Reload](https://learn.microsoft.com/en-us/visualstudio/debugger/hot-reload?view=vs-2022)
  and [MetadataUpdateHandler](https://learn.microsoft.com/en-us/visualstudio/debugger/hot-reload-metadataupdatehandler?view=vs-2022).
- [Erlang code server](https://www.erlang.org/doc/apps/kernel/code.html) and
  [compilation/code loading](https://www.erlang.org/doc/system/code_loading.html).
- [abi_stable](https://docs.rs/abi_stable/latest/abi_stable/),
  [stabby](https://github.com/ZettaScaleLabs/stabby) and
  [savefile-abi](https://docs.rs/savefile-abi).
- [Wasmtime fast instantiation](https://docs.wasmtime.dev/examples-fast-instantiation.html),
  [Wasmtime 1.0 performance](https://bytecodealliance.org/articles/wasmtime-10-performance)
  and [Component API](https://docs.wasmtime.dev/api/wasmtime/component/struct.Component.html).
- [Wasmer Wasm/native benchmark](https://dl.acm.org/doi/10.1145/3491204.3527477).
- [detour-rs](https://github.com/darfink/detour-rs) and
  [LLVM ORC](https://llvm.org/docs/ORCv2.html).
- [rustc Cranelift 2026 goal](https://goals.rust-lang.org/2026/improve-cg_clif-performance.html)
  and [Rust compiler performance survey 2025](https://blog.rust-lang.org/2025/09/10/rust-compiler-performance-survey-2025-results).
- [Microsoft directory change notifications](https://learn.microsoft.com/en-us/windows/win32/fileio/obtaining-directory-change-notifications),
  [ReadDirectoryChangesW](https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-readdirectorychangesw),
  [notify crate](https://docs.rs/notify/latest/notify/),
  [Trail of Bits file monitoring](https://blog.trailofbits.com/2020/03/16/real-time-file-monitoring-on-windows-with-osquery)
  and [2026 overflow notes](https://danielcosenza.com/posts/win-directory-change-notifications).
- [Pinned watcher probe](experiments/watch_probe.ps1),
  [probe results](experiments/watch_probe_results.txt),
  [probe results 2](experiments/watch_probe_results_2.txt),
  [probe notes](experiments/README.md),
  [axum-hotreload](https://lib.rs/crates/axum-hotreload) and
  [Blaze](https://github.com/indexable-inc/blaze).
- [Envoy hot restart](https://www.envoyproxy.io/docs/envoy/latest/intro/arch_overview/operations/hot_restart)
  and [Windows socket duplication](https://learn.microsoft.com/en-us/windows-hardware/drivers/network/duplicating-socket-handles-for-a-san).
- [David Lattimore, speeding up the Rust edit-build-run cycle](https://davidlattimore.github.io/working-on-rust-iteration-time.html)
  and [Cargo/rustc overhead discussion](https://davidlattimore.github.io/posts/2024/02/04/speeding-up-the-rust-edit-build-run-cycle.html).

## Bottom line

The current 1.09 s reload is not an accident of a bad profile; it is close to
the floor of the whole-library approach. Make it **lighter and more solid**
first with a native watcher, event-time content hashes, and staged generation
observability/supervision. Keep the 1.09 s path as the default; do not sell the
watcher as a 10 ms speedup, because the measured event path is neutral-to-a-few-
milliseconds and timer debounce makes it worse. If the product truly needs 0.7
s, fund a C-ABI micro-worker spike; treat Subsecond and Wasm as experiments with
explicit fallbacks, not as replacements for the proven path.
