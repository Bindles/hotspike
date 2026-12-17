# Iron hot reload: ranked follow-ups

This is the short, decision-oriented companion to [`RESEARCH.md`](RESEARCH.md).
The research report surveys the field and argues for the current in-process
cdylib boundary. This file answers a narrower question:

> Once the watcher, generation swap and C-ABI plan are accepted, what is worth
> doing next, what did we actually build, and what should wait?

The reference is **Windows x86_64** for a full edit → build → load → serve
cycle: p50 1.09 s / p95 1.11 s in the 119-check runs, and p50 1.03–1.09 s
(p95 1.06–1.12) in the final 2026-12-07 hardening runs and soaks, where the
40 ms settle is inside the number. The verification runs made while adding the
journal first measured **p50 1.22–1.24 s**, but that was not a code regression:
an A/B showed those shells had lost the rust-lld export and were linking with
GNU ld (1083 vs 944–947 ms build). The host and harness now share one policy
that selects rust-lld when the variable is unset; the harness asserts that the
host inherited it and reports it; the final two runs measured
p50 1.09 s again (p95 1.11–1.13 s). The extra time was entirely the build, never
the status path. The work below is about making the cycle observable, recoverable and
cheaper to operate, not about replacing it with a different loader.

## Scoring

Each idea is scored on four axes:

- **Value**: development speed, safety, or evidence gained.
- **Cost**: implementation and maintenance effort (S / M / L).
- **Risk**: chance of making the proven path worse.
- **Gate**: what must be true before it is safe to ship.

The ranking is value-first, with cost and risk used to break ties. A high-value
idea that needs a new framework policy comes after a slightly lower-value idea
that can be built without one.

## The ranked list

| # | Follow-up | Value | Cost | Risk | State |
|---|-----------|:-----:|:----:|:----:|-------|
| 1 | **Reload journal + machine-readable status** | 5 | S | low | **Implemented** |
| 2 | **Live and pinned generation telemetry** | 5 | S | low | **Implemented** |
| 3 | **Route fingerprint + migration telemetry** | 4 | S | low | **Implemented** |
| 4 | **Harness assertions for the journal** | 5 | S | low | **Implemented** |
| 5 | **Canary generation with promote/rollback** | 5 | M | medium | **Implemented + automated** |
| 6 | **Migration safety ledger and destructive-change fence** | 5 | M | medium | **Implemented + automated** |
| 7 | **Build supersession and one-slot queue** | 4 | M | medium | **Implemented** |
| 8 | **Health-gated swap and bad-generation quarantine** | 4 | M | medium | **Implemented** |
| 9 | **Crash/framework-change supervisor** | 4 | S | medium | **Restart + unexpected exit exercised on Windows; Unix supervisor at generation limit; no listener handoff** |
| 10 | **Cross-platform CI and unload gate** | 4 | S/M | low | **CI green on Linux/macOS/Windows; Linux/macOS stay mapped, bounded restart implemented** |
| 11 | **Status dashboard / `hotspike status` CLI** | 3 | S/M | low | **Implemented + automated** |
| 12 | **Route allowlist / breaking-route preflight** | 3 | M | medium | Deferred — needs stable route identity |
| 13 | **Worker-facing reload API and drain barrier** | 3 | M | medium | Deferred — ABI surface, no measured need |
| 14 | **Reload SLO metrics and budget report** | 3 | S | low | Deferred — harness already reports tails |
| 15 | **Cold-start prewarm and first-request smoothing** | 2 | M | low | Deferred — measure first |
| 16 | **Restart continuity / listener handoff** | 4 | L | high | Out of scope — production feature |
| 17 | **Multiple independently reloadable libraries** | 2 | L | high | Rejected for now |
| 18 | **Direct compiler / build-server replacement** | 2 | L | high | Rejected |

"Implemented" means code exists in this tree and is exercised by the harness or
a manual smoke test. It does not mean production-ready. "Prototype" means the
code exists and its main path was exercised manually, but it is not yet part of
the automated harness or covered across platforms.

## Current queue

The Windows development product is complete and measured, and the CI short
profile runs on Linux, macOS and Windows. Items 12–16 are not required for that
claim and stay deferred for the reasons in the table. What remains is
maintenance, in this order:

1. **Bound the Linux/macOS unload leak.** Windows proves unload. On Linux and
   macOS, glibc and dyld retain old worker images while long-lived runtime
   threads hold TLS destructors from them; Iron's view engine registers
   `thread_local!` values with `Drop`. The bounded-generation restart is now
   implemented: `HOTSPIKE_MAX_GENERATIONS` defaults to 128 on Linux/macOS
   (0 disables; Windows defaults to 0; startup plus a 100-reload soak stays
   under 128), counts startup, canary, quarantined
   and failed load attempts, and exits 75 before loading past the cap. `scripts/host-supervisor.sh`
   provides the Unix restart loop and is exercised at the cap by the harness;
   the PowerShell supervisor already handles exit 75 on Windows. Old images
   still stay mapped within one process lifetime, so unload is not proven;
   moving Iron's view state off TLS is still needed for that proof and flat
   memory beyond the cap.
2. **Split `measure/src/main.rs` into named scenarios.** The HTTP client and
   response parser, page/status parsing, host process/source guards and platform
   probes are now in `http.rs`, `parse.rs`, `process.rs` and `probe.rs`;
   `run()` still owns every scenario inline. This is a maintenance change, not
   a reliability gate.
3. **Expose the generation cap and loaded count in the status contract.**
   `/__hot/status.json`, the CLI and the dashboard cannot yet show how close a
   host is to `HOTSPIKE_MAX_GENERATIONS`; add the two fields through
   `shared/src/status.rs` and test them.

Do these only when they are the next measured bottleneck; none blocks use of
the current tree on Windows.

The 2026-12-17 `/slow` failure is fixed. A worker response can carry `Bytes`
header values and body frames whose drop vtable lives in the worker DLL; hyper
kept them after the body future dropped, so unloading the old generation
crashed in `Bytes::drop`. `Hot::handle` now rebuilds response headers and
copies every body and trailer frame into host-owned memory while the generation
is still pinned. The drain checks also wait on a test-only worker in-flight
file (`HOTSPIKE_TEST_IN_FLIGHT_FILE`) instead of the `Started GET` log line,
because current Iron writes a request's log lines only at completion and an
HTTP probe can stall behind the blocking handler on a small runner. Drain
scenarios set `HOTSPIKE_TEST_SLOW_SECS=25` so a slow runner cannot let `/slow`
finish before the reload completes; the default hold stays 8 s.

## What was built in this pass

### 1. Reload journal and `/__hot/status.json`

`host/src/main.rs` now keeps a `Journal` covering the last transaction:

- `generation`, `state`, `reloads`, `failures`, `last_error`;
- per-stage durations: total reload, build, stage, load;
- source and framework stamps, ABI fingerprint, last success time;
- route count and route fingerprint;
- migrations applied by the last load;
- live and pinned generation counts;
- the linker that built the running generation (`worker_linker`).

The text endpoint keeps the exact lines the measurement harness already parsed
(`generation:` and a trailing `last_error:`), and puts the new fields before
`last_error`. It is deliberately trailing because `last_error` is a multi-line
compiler diagnostic: the parser treats everything after that label as the
diagnostic, so putting fields after it would swallow them. The JSON endpoint is
the machine contract:

```text
GET /__hot/status.json   (illustrative; values vary)
{
  "generation": 7,
  "state": "serving",
  "reloads": 6,
  "failures": 0,
  "last_error": null,
  "last_reload_ms": 1087,
  "last_build_ms": 942,
  "last_stage_ms": 2,
  "last_load_ms": 112,
  "live_generations": 1,
  "pinned_generations": 0,
  "route_count": 4,
  "route_fingerprint": "…",
  "route_changed": false,
  "migrations_applied": 0,
  "worker_linker": "rust-lld (selected automatically)",
  "…": "stamps, ABI, workspace, last_success_unix_ms"
}
```

Why this is first: every later item needs a reliable answer to "what actually
happened?" Without the journal, canary, rollback and migration guards are
guesses. It is also cheap: the status lock is never taken on the request path,
and the route fingerprint is computed during load, not per request.

### 2. Live and pinned generation telemetry

`Generation` owns an `Arc<AtomicU64>` and decrements it in `Drop`. A successful
load increments it only after the router is built, so a failed library never
inflates the count. `live_generations` includes the current generation;
`pinned_generations` is `live - 1`.

This is the direct observable for the dangerous part of the design: an old
generation must stay mapped while a request body still points into its worker.
The harness now proves all three states:

- fresh host: 1 live, 0 pinned;
- `/slow` in flight across a reload: at least 2 live, at least 1 pinned;
- after the body drains: back to 1 live, 0 pinned.

It is also the signal a future canary and drain barrier should use. A count is
better than RSS or a staged-file check for this purpose because it is exact and
does not depend on allocator behavior.

### 3. Route fingerprint and migration telemetry

The loader takes `Application::route_table().listing()` after the worker draws
its routes and before `build_router()` consumes the application. It hashes the
helper, method and path triples into a fingerprint that is stable within this
running host and records the route count. It is not a persisted or
cross-toolchain identity. A successful reload compares the fingerprint with the previous one and
sets `route_changed`; the host also prints one warning when it changes.

This was not in the original plan. It catches a real hot-reload failure mode:
the host reloads "successfully" but a route disappeared, changed method, or was
renamed. The fingerprint is intentionally a **signal, not a gate**: changing a
route is often the point of the edit. The next step (item 12) is to turn it into
an explicit allowlist/breaking-change check.

`migrate()` now returns the versions applied by this load, and the journal
records `migrations_applied`. This is deliberately weaker than a migration
ledger: it says "this load ran N migrations", not "this migration is
destructive". It is the right first step because it needs no new worker API.

### 4. Harness assertions

`measure` now checks the journal independently of the page text:

- `/__hot/status.json` is 200 and parseable without a JSON dependency;
- initial generation 1, `serving`, 1 live / 0 pinned;
- after a clean reload: generation advanced, `serving`, drained to 1 / 0;
- during the existing 8 s `/slow` request: ≥2 live and ≥1 pinned, then 1 / 0;
- after a compile failure: `failed`, failures increased, generation unchanged,
  `last_error` contains the type error; recovery returns to `serving`.

The harness also adds a route and restores it: the first reload must report
`route_changed: true` and a route count of `initial + 1`; the restore must
report the reverse change. This is the positive control for the fingerprint,
not just a field-presence check.

This is the evidence that makes the journal more than a pretty endpoint. The
checks use the same raw HTTP client and string parser style as the rest of the
harness, so they do not add a dependency to the measurement binary.

### 9. Crash/framework-change supervisor (prototype)

`scripts/host-supervisor.ps1` starts `target/debug/host.exe`, streams output to
the console and `scripts/host-supervisor.log`, and restarts after an unexpected
exit with 250 ms → 5 s bounded backoff. It resets the backoff after a run of at
least 10 s, treats Ctrl+C as intentional, and has a `-Once` smoke-test mode.
It never elevates and never kills by name.

`scripts/host-supervisor.sh` is the Unix counterpart: it starts
`target/debug/host`, restarts after an unexpected exit or exit 75 with the same
250 ms → 5 s bounded backoff and resets the backoff after a 10 s run. The CI
harness runs it with `HOTSPIKE_MAX_GENERATIONS=2`, requires the host to exit
75 at the cap, and requires the restarted process to serve the new page.

This is **not** hot reload. It covers the failures the in-process loader cannot:
a foreign worker panic that aborts the process, a framework/host/lock change
that requires a fresh process, and the generation drain bound or generation
cap (exit code 75 is logged as a restart request). The restart loop is now exercised by the harness
on every Windows run: it starts the supervisor, reads the host PID from
`/__hot/status.json`, kills that process and requires a new PID serving the
same port, then pins a request past the drain bound and requires the exit-75
branch to restart with the new page. A separate scenario has the host exit by
itself with code 1 through a one-shot `HOTSPIKE_TEST_CRASH_AFTER_MS` hook and a
marker file; the restarted host must serve and the supervisor must log
`host exited with code 1`. Testing the drain branch found a real script
bug: under `$ErrorActionPreference = 'Stop'`, the host's own stderr warning
aborted the pipeline and exit 75 was misreported as code 1, so the
restart-request branch never ran. The loop now uses `Continue` for the native
pipeline and restores `Stop` after it. It was first checked by hand on
2026-12-07 (250 ms restart). It does **not** re-attach the old
listener: the new process rebinds it, so in-memory host state is lost and there
is a short gap. That is the trade-off, not an implementation detail to hide.

## The canary prototype, then the next four

### 5. Canary generation with promote/rollback (prototype)

**Why now:** the ordinary swap is all-or-nothing. A bad but compiling worker can
serve traffic before anyone notices. A canary keeps the old primary mapped while
a candidate serves only requests that opt in; promotion is a pointer swap, and
rollback is dropping the candidate.

**Implemented shape** (`HOTSPIKE_CANARY=1`):

1. Every reload loads a candidate into `ArcSwapOption<Generation>` instead of
   replacing the primary. The journal state is `canary_ready`; the primary
   generation and default traffic are untouched.
2. A request with `X-Hotspike-Canary: 1` (or `true`) uses the candidate. Without
   a candidate the header is ignored and the primary serves.
3. `POST /__hot/canary/promote` swaps the candidate into the primary and
   advances the generation.
4. `POST /__hot/canary/rollback` drops the candidate; the primary keeps serving.
5. Status exposes `canary_mode`, `canary_ready`, `canary_generation`, the
   candidate's route shape and migrations, plus live/pinned counts. A detached
   candidate counts as live; a request pinning a rolled-back candidate counts as
   pinned until it drains.

**Verified by the harness:** two clients share one host; only the client that
sends `X-Hotspike-Canary: 1` sees the candidate, and its own session starts at
1 while the default client's advances. Promotion changes the default page
without a restart, a second candidate remains canary-only, rollback leaves the
promoted primary serving, and the live/pinned counts return to 1 / 0. A
canary `/slow` request pinned across rollback was measured manually before the
automation (2 live / 1 pinned, then 1 / 0); the automated scenario covers
promotion, rollback, session separation, a load-time health failure (the
candidate stays unoffered) and a promotion-time probe failure (503, candidate
kept, primary page and generation unchanged), but not that in-flight case.

**Costs and traps:** one extra generation is resident (about 4.2 MB image plus
its router/DB handles); migrations run when the candidate loads, before
promotion, so they already affect the shared database; the pre-promotion health
gate now runs before a candidate is offered, but it probes one route and is not
a deep check. Promotion while a canary request is in flight is safe by Arc
lifetime, but the old primary may stay pinned until that request drains.

**Acceptance for the automated version:** two clients, one canary-only; promotion
changes the default without restarting; rollback restores the old page; live
count returns to 1/0; p50 for the primary path does not regress beyond noise.

### 6. Migration safety ledger and destructive-change fence

**Why now:** `migrations_applied` tells you a migration ran; it does not tell
you a `drop_table` or `remove_column` ran. A hot reload that silently destroys
development data is worse than a failed reload.

**Smallest useful shape:** record the applied version/name pairs in the
journal, and require migrations to declare whether they are additive or
destructive. Block destructive migrations unless
`HOTSPIKE_ALLOW_DESTRUCTIVE_MIGRATIONS=1`; display the reason and the version in
the failure. This is a policy feature, so it needs agreement before code.

**Implemented:** iron's `Migration` still stores an opaque `run` function, so
the host dry-runs every **pending** migration into a pure `Schema` before
`migrate()`. `DropTable`, `RemoveColumn` and `ChangeColumn` are destructive;
the reload is refused with the version and each operation unless
`HOTSPIKE_ALLOW_DESTRUCTIVE_MIGRATIONS=1`. Only pending versions are checked,
so a historical destructive migration in `_iron_migrations` does not block every
later reload. `Application::migrations()` exposes the host and worker lists.
The applied ledger is served at `/__hot/migrations` by reading iron's history
table; `migrations_applied` still counts this load's work. Raw SQL inside a
migration function is invisible to the fence.

**Verified:** the refusing host runs with `HOTSPIKE_CANARY=1`, so the fence is
proven on the canary path: `canary_ready` stays false, state is `failed`, the
generation and page are unchanged. A second host with the opt-in applies the
same migration, serves, and shows version `20261207000011` in
`/__hot/migrations`. The failed-migration scenario uses an opt-in host so it
still reaches the database's own `remove_column` error. When the fence is
enforcing, additive migration functions are dry-run once and then run by
`migrate()`, so they must be pure; with the opt-in the fence skips the dry-run
and each function runs once. The fence's ledger read may create
`_iron_migrations` but runs no migration.

### 7. Build supersession and one-slot queue

**Why now:** the watcher awaits each reload, so it does not currently build in
parallel, but an edit made during a build is only noticed after that build
finishes. A rapid save sequence can still spend a full build on a version no
one wants.

**Smallest useful shape:** coalesce source stamps while a build is running;
keep at most one pending build; when it starts, use the latest stamp. Add a
cancellation check before staging and before load. Do not cancel `cargo` itself
in the first version; let the current build finish, then skip the stale load.

**Acceptance:** a 20-edit burst produces at most one queued reload after the
in-flight one; the final page is the latest version; no stale generation is
loaded; p95 under a burst is no worse than serial.

**Implemented 2026-12-07:** the watcher scans content after a 40 ms settle and
records the tree the running build started from, so every edit made during that
build collapses into at most one follow-up build with the latest content. The
harness starts `v300`, waits for `state: building`, writes `v301`–`v319` at
5 ms intervals, and requires generation `+1..+2`, the page at `v319`, and a
rising `watch_coalesced` counter. The polling fallback now also waits for the
40 ms quiet period before a follow-up build, so a burst that outlasts one build
still collapses into one queued build. Observed: 23 → 25, page `v319`, coalesced
69 → 135 (`archive/measure-runs-2026-12-07/measure-run-2026-12-07-watcher-r1.txt`).

### 8. Health-gated swap and quarantine

**Why now:** "loaded and serving" is not "healthy". A worker can load, answer
`/` and still fail its first database route. A cheap post-load smoke test can
keep a bad generation from becoming primary.

**Smallest useful shape:** after load and before swap, issue an in-process
request to a small configured set of routes (for example `/` and `/db`); on
failure, keep the old generation and journal a `quarantined` result. Make the
route list opt-in; a smoke test that writes data is not acceptable by default.

**Acceptance:** a deliberately broken route is quarantined; the old page still
serves; the journal names the failing route; the skipped generation is unloaded
and its staged file removed.

**Implemented 2026-12-07:** `HOTSPIKE_HEALTH_PATH` (default `/db`, read-only)
is requested through the **candidate's own router** after load and before the
swap, with a 2 s timeout (`HOTSPIKE_HEALTH_TIMEOUT_MS`). Non-2xx, transport
errors and timeouts quarantine. The startup generation is deliberately not
gated. The harness starts a second host with
`HOTSPIKE_HEALTH_PATH=/__measure_missing` and `HOTSPIKE_WATCH=poll`; the reload
reports state `quarantined`, the generation stays at 1, one health check fails,
the old page still serves `v400`, one staged library remains, and the journal
names the route. That run also exercises the polling fallback end to end.

### 10. Cross-platform CI and unload gate

**Why now:** Windows is proven; Linux/macOS are not. The dangerous difference is
unload: a library with a live `Arc` body must not disappear from underneath it.
The generation body should make that safe, but only a real platform run proves
it.

**Added:** the repository-root `.github/workflows/hotspike.yml` runs a matrix of Ubuntu, macOS and
Windows. Each job fetches public Iron at pinned commit `17f3512` beside the
workspace, builds the workspace, runs `cargo test -p host -p shared -p measure`,
runs Iron's library suite in default and driver-free builds, and runs the
harness with
`HOTSPIKE_RELOADS=5` (its minimum; polling on Linux/macOS, native on Windows)
with CI-widened tail budgets (`HOTSPIKE_TAIL_P95_RATIO=3`,
`HOTSPIKE_TAIL_P99_RATIO=5`, `HOTSPIKE_TAIL_MAX_MS=30000`). Linux and macOS
pass `--allow-unload-leak` because old workers stay mapped there; Windows still
proves unload. Failed runs upload `target/measure/`.

**Executed:** run `50024613860` (commit `ee75c82`, 2026-12-17) is green on
Linux x86_64 (2 vCPU), macOS arm64 (5 vCPU) and Windows. The short CI runs
measured p50 1.11 s / p95 1.12 s on Linux and p50 0.78 s / p95 0.81 s on macOS
(5 samples; not a parity claim). Linux and macOS ran 104 checks each and
Windows 110; both Unix jobs passed the new generation-limit exit and Unix
supervisor restart checks. The CI iterations also found and fixed the
host/worker Tokio feature mismatch (`full` enabled `parking_lot`, changing
shared dylib layouts), CRLF source-anchor edits on the Windows checkout,
polling-burst builds spanning more than one build, a native burst trailing
event that could change the generation during the template check, and the
supervisor in-flight probe stalling behind a blocking `/slow` handler on a
small runner. Linux ended with 14 mapped worker images (RSS 7.2 -> 14.0 MiB
over five reloads) and macOS with 17 (RSS 5.1 -> 11.6 MiB); their unload and
long-run memory gate remain unproven. **Acceptance:** each platform green; no
p50 parity claim from CI.

## Lower-value or premature

### 11. Dashboard / CLI

**Implemented:** `/__hot/dashboard` is a small HTML panel that polls the JSON
contract once a second; `/__hot/migrations` exposes the applied ledger.
`host/src/bin/hotspike.rs` is a std-only client with `status`, `--url`, `--json`
and `--watch`, plus unit tests for argument and response parsing. The harness
runs the text and JSON forms against a live host, so a broken route or CLI exit
status fails the gate. `--watch` is not scripted.

### 12. Route allowlist / breaking-route preflight

The route fingerprint is recorded; the next step is a policy: compare the
listing with a checked-in allowlist, or refuse a reload that removes a route
unless explicitly allowed. This overlaps item 6's policy decision and needs a
stable route identity (helper names can be renamed). Do the fingerprint first;
do not turn every route change into a failure yet.

### 13. Worker-facing reload API / drain barrier

A worker could expose `on_reload`/`on_unload` hooks and a drain barrier. This is
valuable for connection pools and background jobs, but it adds ABI surface and
new failure modes to the one boundary the current design keeps small. Start
with host-side observation (this pass), then add hooks only for a measured need.

### 14. Reload SLO metrics / budget report

The harness already reports p50/p95 and stage durations. A small trend writer
(JSONL per run, p95 budget, regression alert) is cheap and useful, but it is
evidence infrastructure, not a reload capability. Add it once the journal
fields are stable.

### 15. Cold-start prewarm

The first request after reload pays lazy initialization. Warming a route after
load would improve first-request latency but adds work to every reload and can
hide a broken route. Measure first; do not prewarm by default.

### 16. Restart continuity / listener handoff

Keeping the listener and host state across a process restart is a production
feature, not a dev-loop one. It requires a second process, socket handoff and a
state transfer story. The supervisor is the honest dev answer; do not pretend
it is seamless.

### 17. Multiple independently reloadable libraries

Splitting the worker into several dylibs could shorten builds, but it multiplies
the ABI/unload surface and the route ownership problem. The single worker's
build is 0.94–0.95 s with rust-lld (1.08 s with GNU ld; see the A/B in
`PORTABILITY.md`). Optimize the boundary before adding more of them.

### 18. Direct compiler / build-server replacement

A custom compiler pipeline or a persistent build server could beat `cargo`, but
it would abandon the dependency resolution, feature unification and link
behavior that make the current build trustworthy. Rejected unless a measured
build profile shows `cargo` is the dominant remaining cost after item 7.

## What is deliberately not claimed

- The journal does not make a worker panic catchable. A foreign panic still
  aborts the process; the supervisor only restarts it.
- The route fingerprint detects a changed listing, not a semantic break. A
  renamed helper can change the fingerprint without changing behavior, and a
  handler body change does not change it at all.
- `migrations_applied` is a count for the current load. It does not prove the
  migration was safe or reversible.
- The supervisor restarts a dead host, but it does not hand the listener over:
  the port is rebound after a short gap and in-memory host state is lost. The
  restart loop and its 250 ms backoff are exercised by the harness, as is the
  exit-75 drain path; Ctrl+C behavior was only observed manually.
- The 1.09 s p50 is measured with rust-lld. A host started by hand now selects
  rust-lld itself: measured edit -> served was 1.13 s median (build 908 ms)
  against 1.26 s (build 1103 ms) when GNU ld is forced, and a plain
  `cargo run -p host` measured 1.16 s once warm. The external probe adds tens
  of ms; the host's own `last_reload_ms` was 1.04–1.05 s. The A/B attributes
  the difference to the linker, and `worker_linker` makes the choice visible
  in status; see `archive/measure-runs-2026-12-07/measure-manual-linker-2026-12-07.txt`.
- The 40 ms settle is inside the measured reload. It buys coalescing and a
  content gate, but it is not a speedup: the hardening runs measure p50
  1.03–1.09 s, within build variance of the 1.09 s before. The current gate
  judges the tail relative to the run's median (p95 ≤ 2×, p99 ≤ 3× at 100
  samples), not an absolute speed.
- A failed build can be followed by a queued successful build; the harness no
  longer assumes a failure freezes the generation counter. If the restored
  source matches the serving generation, the journal clears the stale failure
  and returns to `serving`.
- The health gate probes one configured route. It proves that route answers
  2xx, not that the whole generation is semantically healthy, and it runs after
  the candidate's migrations have already touched the shared database.
- The drain bound is exercised by the harness at a 1.5 s kill with a 300 ms
  warning: an 8 s request pins the old generation and the host exits 75 with
  `still pinned ... restarting the host` in its log. The default 120 s bound is
  the same watchdog with larger numbers, not a separately exercised path.
- Canary promotion is an operator action, not an automatic percentage rollout
  or a latency/error comparison. A canary's additive migrations still run on
  load against the shared database, before promotion; a destructive pending one
  is now refused by the fence, and the health gate runs before a candidate is
  offered. The automated scenario covers two clients, promotion, rollback,
  session separation and drain to one generation; a canary request pinned
  across rollback is still a manual check.
- Linux/macOS have only a 5-reload CI short profile; they have no 20/100-reload
  soak and do not prove unload. The Windows number is the only measured
  performance baseline.

## Verification commands

From `hotspike/`:

```bash
cargo test -p host                     # 26 tests: 21 host + 5 CLI
cargo test -p shared                   # 5 tests
cargo test -p measure                  # 6 tests: 3 gate + 3 harness
cargo build --workspace                # also builds the CLI used by the harness
./target/debug/measure                 # default 20 reloads
HOTSPIKE_RELOADS=100 ./target/debug/measure
```

Watcher and health-gate probes by hand:

```bash
HOTSPIKE_WATCH=poll ./target/debug/host.exe             # force the fallback
HOTSPIKE_HEALTH_PATH=/__missing ./target/debug/host.exe # next edit is quarantined
# Git Bash rewrites a lone leading slash into a Windows path; use //__missing there.
```

The harness has 174 checks at the default 20 reloads on Windows (the earlier
soaks ran 172/492 checks before the two generation-limit checks were added;
a 100-reload soak fits under the 128-generation Linux/macOS default)
and checks the native mode (or polling
off Windows), a content-identical save, the 20-edit burst, the health probe on
every reload, the quarantine host, the polling fallback, an edit inside a 1.5 s
post-build hold, the drain bound (an 8 s request pinned past 1.5 s must exit
75), the generation limit (a host with limit 2 must serve the first reload,
then exit 75 instead of loading a third image; the Unix supervisor must
restart at that limit), three readers and one writer across five live swaps, a real supervisor
kill/restart whose new PID must serve the page and its row, and an unexpected
self-exit (code 1) that the supervisor must log and restart. The supervisor is
then driven into the drain bound again: it must log exit 75, take its
restart-request branch, and serve the newly built page. The same run also
requires a destructive migration to be refused, the opt-in host to apply it,
the two-client canary path to promote/rollback correctly, and the dashboard,
ledger and CLI surfaces to answer. The primary host runs **without**
fault injection, so the clean reloads and both 100-reload soaks exercise the real
native Changed path (408 real events, 0 overflows in the native soak). A
dedicated host injects overflow (4 overflows of 4 events, generation 1 -> 2);
the kernel's own zero-byte full-buffer return is not forced, because a 64 KiB
buffer is far larger than this tree's event stream. The polling soak
(`HOTSPIKE_WATCH=poll`) covers the fallback's build window; it found an edit
lost when the post-build metadata baseline was taken, now fixed by reconciling
content against the tree the build started from.

Canary smoke test (start the host with `HOTSPIKE_CANARY=1`, then edit the
worker source):

```bash
curl -s http://127.0.0.1:3111/__hot/status.json
curl -H 'X-Hotspike-Canary: 1' http://127.0.0.1:3111/
curl -X POST http://127.0.0.1:3111/__hot/canary/promote
curl -X POST http://127.0.0.1:3111/__hot/canary/rollback
```

From `hotspike/scripts/`:

```powershell
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\host-supervisor.ps1
```

```bash
bash ./host-supervisor.sh
```

Run either supervisor with `HOTSPIKE_MAX_GENERATIONS=2` to exercise the bounded
restart in a couple of edits on a desktop checkout; the harness does this for
the Unix script on every CI run.

The default measurement writes the text report; the status checks are part of
the same run and fail the run if the journal contract regresses.
