# Does hot reload help iron? A net-impact assessment

**This is the canonical current-metrics document.** Other markdown files keep
historical detail and link here for current gate numbers.

**Verdict: net positive for the development loop, neutral for normal iron
users, and not a production runtime.** The framework changes are additive and
default-on; the reload path buys a roughly 3.9–4.3× faster edit-to-serve loop
while preserving sessions and database state. The costs are real: runtime
checks now run on Linux, macOS and Windows through CI, but unload is proven
only on Windows (Linux/macOS retain old worker images under the TLS policy,
now bounded by a default 128-generation cap with supervised restart), an
unsafe dylib boundary, compiler/ABI coupling, and a large host. None of those
costs changes iron's default behavior, and the framework's tests pass in the
default build (full suite) and the driver-free lib build.

## 1. Did the framework change hurt?

The iron working tree contains 12 modified files plus a new `build.rs`
(307 insertions, 49 deletions). They fall into three groups:

| Change | User-visible effect |
|---|---|
| `sqlite` / `postgres` / `mysql` cargo features, default on | A default build is unchanged; a driver-free build is now possible and rejects a disabled database at startup instead of silently falling back. |
| `AppServices`, `Application::from_services`, `Application::services`, `Application::migrations` | New API. `Application::new`/`with_config` keep their old signatures and behavior. |
| `ABI_FINGERPRINT` and compiler provenance | A new constant; unused by normal applications. It lets a hot host refuse a worker built against a different iron/toolchain. |

Measured framework tests:

```text
cargo test -p iron                          -> 493 lib + 8 integration + 873 doc tests, 0 failed (16 ignored)
cargo test -p iron --lib --no-default-features -> 377 passed, 0 failed
```

The default-feature count is one higher than before because this pass added a
test for the new `services()` boundary. The no-driver build loses the
SQLite-gated ORM tests by design (documented in the README); it is not a
regression in default behavior.

**A real hazard found and fixed:** `Application::services()` used to clone
*all* registered migrations, including migrations a reloadable generation had
just added. Those function pointers live in the generation's dylib and can
dangle once that generation unloads. `Application` now remembers how many
migrations came from host-owned services, and `services()` returns only those.
The new test `services_returns_only_host_owned_migrations` covers it. This is
the kind of framework damage the hot-reload experiment could have caused; it is
now closed rather than merely documented.

## 2. What the reload loop buys

| Metric | Before the hot path | Current |
|---|---|---|
| Edit → first response | 4.51–4.9 s manual, 4.5 s p50 before the split | **1.09–1.20 s p50** in the final clean gates; latest 100-reload p50 1.15 s with p99 1.06× |
| Session / row across a reload | resets on restart | advance by the same positive delta every reload |
| Failure containment | restart loses in-memory state | compile, migration, ABI and health failures keep the old generation serving; supervisor handles a dead host |
| Recovery | manual restart | next edit recovers; failed state is cleared when the restored source matches the serving generation |
| Disposable preview | none | canary candidate with promote/rollback, health-gated |
| Data safety | none | pending destructive migrations are refused unless explicitly allowed |

The clean evidence remains `archive/measure-runs-2026-12-07/measure-run-2026-12-07-features-r6.txt`
(20 reloads, 175 checks at the time), plus the earlier clean 100-reload soaks
with p99 1.09–1.11 s. The last enforced reports passed 172/172 at 20 reloads
and 492/492 at 100, the latter at p50 1.15 s with p99 1.06×, 7,202 swap
requests and zero failures (`measure-run-2026-12-07-final-100.txt`). The
harness now has 174 checks at 20 reloads; the new Windows 20-reload run passed
174/174 with the two generation-limit checks and zero failures. A separate loaded stress run still held p99 to
1.73× the median with 20,116 requests at zero failures.

On 2026-12-17, GitHub Actions run `50024613860` (commit `ee75c82`) passed on
Ubuntu x86_64 (2 vCPU), macOS arm64 (5 vCPU) and Windows: workspace build, unit
tests, Iron library tests with default and no default features, and the
5-reload harness (104 checks on Linux/macOS, 110 on Windows). Hosted CI
measured p50 1.11 s / p95 1.12 s on Linux and p50 0.78 s / p95 0.81 s on
macOS, with the CI-widened tail budgets. Both Unix jobs passed the
generation-limit exit and Unix supervisor restart checks; Windows also passed
the native 5-reload harness with its unload and supervisor checks. These are
short 5-reload checks, not 20/100-reload soaks or a performance-parity claim.

## 3. Reliability work in this pass

The target is no longer 0.77 s. It is predictable behavior at the tail and
under failure:

- **Tail-relative budget, enforced everywhere.** The harness checks p95 ≤ 2×
  the run's own p50 and, at 100 samples, p99 ≤ 3× p50, plus an absolute
  maximum-latency ceiling so a single hung reload (or a uniformly hung build)
  cannot pass on percentile ratios alone.
  CI widens the ratios (3×/5×) and ceiling (30 s) for noisy hosted runners
  instead of disabling the assertion. Absolute speed varies with the machine;
  the 1% low relative to the median is the reliability signal.
- **Stale failure reconciliation.** If a failed edit is followed by a save that
  scans back to the tree the serving generation was built from, the journal now
  returns to `serving` and clears `last_error` instead of staying `failed`.
  A focused host test covers the three cases (matching failed source, different
  source, non-failed state) so the fix does not depend on a loaded end-to-end
  run.
- **Recovery waits on state, not a counter.** The harness waits for `serving`
  plus the expected page after compile, migration and ABI recovery. A queued
  build from an earlier edit can advance the generation during a failure; that
  is supersession, not a failed reload, and the old counter assertion was
  wrong.
- **Deterministic drain test.** The standalone and supervisor pinned-request
  tests wait on a test-only in-flight file (`HOTSPIKE_TEST_IN_FLIGHT_FILE`)
  until `/slow` is running before editing, instead of sleeping 300 ms or reading
  a log line that current Iron writes only when the request finishes. A file
  probe also cannot stall behind the blocking handler on a small runner.
- **Promotion re-probe.** A canary that becomes unhealthy while waiting is
  refused at promotion (503, candidate kept, reason recorded).
- **Supervisor log wait.** The unexpected-exit check waits for the supervisor's
  log line rather than racing its write.
- **Bounded generations on unload-leak platforms.** `HOTSPIKE_MAX_GENERATIONS`
  defaults to 128 on Linux/macOS (startup plus a 100-reload soak stays under it)
  and 0 on Windows. Every loaded image counts:
  startup, canary, quarantined candidates and conservatively each failed load
  attempt. At the cap the next reload exits
  75 before loading another image, and the supervisor restarts the host with
  the latest source as generation 1. The harness proves the host exit on all
  platforms and the Unix supervisor restart at the limit. This bounds memory
  without claiming unload: old images still stay mapped inside a host lifetime.
- **Smaller harness modules.** The HTTP client/parser, page/status parsing,
  host process/source guards and platform probes moved out of
  `measure/src/main.rs` into `http.rs`, `parse.rs`, `process.rs` and
  `probe.rs`; `run()` still owns the scenario sequence.

### Clean and loaded runs are separate rows

**Do not compare absolute times across this table.** The loaded rows ran with
a game client saturating the CPU; only their relative tails are meaningful.

| Run | p50 | p95 | p99 | max | checks | swap requests |
|---|---:|---:|---:|---:|---:|---:|
| clean baseline (`features-r6`, 20) | 1.11 s | 1.32 s | 1.37 s (p99 = max) | 1.37 s | 175 at the time | 0 failed |
| clean historical soak (100) | 1.09 s | 1.11 s | 1.19 s | 1.24 s | 476 at the time | 0 failed |
| **clean final soak (100, enforced)** | **1.15 s** | **1.19 s (1.04×)** | **1.22 s (1.06×)** | **1.33 s** | **492/492** | **7,202, 0 failed** |
| clean default (20, enforced) | 1.20 s | 1.29 s (1.07×) | 1.36 s (1.13×) | 1.36 s | 172/172 | 7,465, 0 failed |
| loaded stress soak (100, older gate) | 4.63 s | 5.89 s (1.27×) | 7.99 s (1.73×) | 9.60 s | 491 at the time | 20,116, 0 failed |
| loaded stress default (20, older gate) | 4.64 s | 5.36 s (1.15×) | 5.66 s (1.22×) | 5.66 s | 171 at the time | 0 failed |

The clean final soak also held RSS flat (+32 KiB over the last five reloads,
+804 KiB total). This is the 1%-low result: 99% of clean reloads stayed within
1.06× the median. The separate loaded stress rows show the ratio still held
(1.73×) while every request succeeded, even though the absolute machine was
roughly four times slower; do not compare their absolute times to the clean
rows.

## 4. Costs and remaining risks

- **Runtime evidence is cross-platform; unload is Windows-only.** CI now runs
  the 5-reload harness on Linux (x86_64) and macOS (arm64), both with polling
  and `--allow-unload-leak`; old worker images stay mapped there because
  glibc/dyld retain libraries while live runtime threads hold TLS destructors
  from Iron's view-engine `thread_local!` state. Linux ended with 14 mapped
  images and RSS 7.2 -> 14.0 MiB over five reloads (about +1.0 MiB per reload);
  macOS ended with 17 images and RSS 5.1 -> 11.5 MiB over five reloads. Windows
  proves unload. No Linux/macOS 20/100-reload soak has run.
- **Unsafe boundary.** `libloading`, generation pinning and manual drop order
  are sound only under the documented contract; a foreign panic still aborts
  the host and relies on the supervisor. Response headers and each body frame
  are copied into host-owned memory before hyper sees them, so a large streamed
  body pays one copy per frame, but worker `Bytes` cannot outlive the DLL.
- **Compiler/ABI coupling.** Host and worker must use the same toolchain and
  iron feature set; the fingerprint refuses mismatches but cannot make them
  safe. The new `crates/iron/build.rs` is currently untracked: any commit must
  include it, or `env!("IRON_RUSTC_PROVENANCE")` fails and iron does not build.
- **Migration purity.** When the fence is enforcing, additive migration
  functions are dry-run and then executed by `migrate()`, so they must be pure.
  The ledger read can create `_iron_migrations`; the fence itself runs no
  migration. Raw SQL inside a migration is invisible to the operation
  classifier.
- **Not proven:** unload and long-run memory stability on Linux/macOS,
  startup destructive-migration fencing, a real promotion-time route failure
  (the test hook forces the failure), CLI `--watch`, and sustained
  cross-platform runs.
- **Complexity.** The host and harness are large; extracting a reusable
  `iron-hot` crate is the right follow-up before this ships in `iron dev`.

## 5. Maintenance pass

- `/status` and `/status.json` share one `Status` snapshot in
  `shared/src/status.rs`; the serializer, ordered text fields and text renderer
  all come from that type. The two surfaces can no longer format the same value
  differently, and the status surface no longer lives inside the host loop.
- The host enables the optional `serde` feature on `shared`; `measure` uses the
  same type's dependency-free parser, so the harness cannot drift from the host
  JSON. The host contract test round-trips all 42 fields (with two views for
  the booleans) and rejects a missing field; `shared` asserts text field order.
- Worker responses are sanitized at the host boundary: `Hot::handle` rebuilds
  the header map and copies every body and trailer frame into host-owned memory
  before hyper sees them, while the generation still pins the worker library.
  This fixes a use-after-unload crash in `Bytes::drop` after a pinned `/slow`
  response finished during a reload. `host_owned_headers` and
  `host_owned_frame` have focused tests for repeated headers, sensitivity, data
  frames and trailers.
- Drain waits use the host's test-only worker-in-flight file
  (`HOTSPIKE_TEST_IN_FLIGHT_FILE`) instead of the `Started GET` log line, which
  current Iron buffers until the request completes; the HTTP test-hook route
  was removed so there is only one probe surface.
- Removed the dead generation assignments left behind when the false
  generation-equality checks were deleted; `cargo fmt --all --check` is clean
  and the harness has no compiler warnings.
- CI runs the iron library suite in both default and driver-free builds, not
  only the host consumers.
- The host now uses Iron's Tokio feature set instead of `full`; `full` enabled
  `parking_lot`, and worker-only builds did not see the host feature, which
  changed shared dylib layouts on Linux (deadlock releasing a write lock) and
  macOS (crash reading `Context`). Host and worker Tokio features must stay
  identical.
- Windows source edits in `measure` normalize CRLF before matching anchors and
  restore the original line endings, so the harness passes on a CRLF checkout.
  The polling watcher now waits for the 40 ms quiet period before a follow-up
  build, so a burst that outlasts one fast build still coalesces.
- The harness waits for a stable serving window after the 20-edit burst, so a
  trailing native event cannot change the generation during the template check.
  The supervisor drain wait reads a test-only in-flight file instead of polling
  an HTTP hook that can stall behind the blocking `/slow` handler on a small
  runner. The host serializes those file writes, and focused unit tests cover
  the file parser and settle transition. CI pins Iron at `17f3512` so a run is
  reproducible.
- The final evidence is checked in as
  `measure-run-2026-12-07-final-20.txt` (20 reloads),
  `measure-run-2026-12-07-final-100.txt` (100 reloads), and
  `measure-short-2026-12-07-final.txt` (5 reloads), so the documented numbers
  and the tree move together. All three were regenerated after the module
  extraction; their file timestamps are the provenance record.

## 6. Recommendation

Keep the work, but keep the claims narrow:

1. Treat hot reload as a **development-only** feature, not an iron production
   runtime.
2. Keep the framework changes additive and default-on; do not make a reloadable
   worker the default way to build an iron app.
3. Keep CI green on Linux/macOS/Windows, with the Linux/macOS TLS unload
   policy recorded honestly; address the unload limit (move view state off TLS
   or add a measured bounded-generation restart) before calling portability
   proven.
4. Extract the loader/watch/journal/fence/dashboard into `iron-hot`; shrink the
   host to composition and keep the ABI/manifest contract.
5. Keep the new tail and recovery checks as the reliability gate; do not
   re-introduce absolute speed assertions that fail when the machine is busy.

The feature does not "hurt the framework" in its current default path: the
framework tests pass, the public behavior is unchanged unless a host opts into
`AppServices`, and the one dangerous API leak found in this pass is fixed. It is
a net positive for developer iteration with explicit, measurable costs.
