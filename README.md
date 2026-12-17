# hotspike — development hot reload for iron

**Status: the development implementation is complete and measured on Windows;
the Linux, macOS and Windows CI matrix also runs the short harness. Linux and
macOS retain old worker images (TLS unload policy), and this is not a
production runtime.** A development-only
implementation (kept in a private repository beside an Iron checkout) proving
that an iron app can replace its code **in the running process** without
rebinding the listener or restarting the host. It is not a restart loop and not
a browser-refresh trick. See [ASSESSMENT.md](ASSESSMENT.md) for the measured
net-impact verdict and the current limits; current check counts and tail
measurements live there.

It applies the host/worker split from
[kampffrosch94](https://kampffrosch94.github.io/posts/hotreloading_rust/) and the
Windows/Linux unload rules from
[johnaustin.io](https://johnaustin.io/articles/2022/hot-reloading-rust).
The surveyed alternatives and a ranked roadmap are in
[RESEARCH.md](RESEARCH.md). The follow-up ranking and the observability
prototype now in this tree are in [FOLLOWUPS.md](FOLLOWUPS.md); its **Current
queue** records the only remaining maintenance work and why the rest is
deferred.

## Build from a private repo

Keep this repository next to an Iron checkout, both in the same parent folder:

```text
<workspace>/
  iron/       # git clone https://github.com/Bindles/iron.git
  hotspike/   # this private repository
```

Use the stable Rust toolchain. From the `hotspike/` folder:

```sh
cargo build --workspace
cargo test -p host -p shared -p measure
```

The host and the harness must run from the `hotspike/` root because they read
`handlers/`, `views/` and `target/` from the working directory:

```sh
cargo run -p host
bash scripts/verify.sh
```

On Linux and macOS, run the host as `bash scripts/host-supervisor.sh` (not bare
`cargo run -p host`) so the default 128-generation cap can restart it through
exit 75. A hand-started host exits at the cap and must be restarted by hand;
`HOTSPIKE_MAX_GENERATIONS=0` disables the cap for a short session.

On Windows PowerShell, run the same gate with
`powershell -NoProfile -ExecutionPolicy Bypass -File scripts/verify.ps1`.

`handlers/Cargo.toml` and `host/Cargo.toml` alias the Iron package
`iron-framework` as `iron` and point to `../../iron/crates/iron`. The host
watches the same crate at `../iron/crates/iron` so framework changes enter its
restart fingerprint. This expects a current Iron checkout where the package is
`iron-framework` and the library is `iron`, as on `main`. An older Iron
revision whose package is named `iron` needs the `package = "iron-framework"`
alias removed. If the Iron checkout has another folder name, update those three
paths. The paths are relative, so the two checkouts can live under any parent
folder; keep `Cargo.lock` beside `Cargo.toml`.

## Shape

- `handlers/` — a cdylib with iron controllers, a `Counter` model, two
  migrations, and `draw_routes(&mut Application)`. It never builds or serves an
  `Application`, and must not spawn Tokio tasks/threads/timers.
- `host/` — owns the listener, the Tokio runtime, and one `iron::AppServices`
  (`Config`, `Database`, `Arc<ViewEngine>`, `Arc<SessionStore>`, host
  migrations). Each generation gets a fresh host `Application` over those
  services; the worker draws routes and migrations into it; the host runs
  `migrate()` against the shared DB, then `build_router()`. `/status` and
  `/status.json` use the single `Status` contract in `shared/src/status.rs`:
  host serialization, the ordered text fields and the harness's dependency-free
  JSON parser all come from that one type.
- `shared/` — the host-owned counter used by `/hits`, the worker-linker policy
  both binaries use, and the `/__hot/status.json` contract shared by the host
  and harness.
- `measure/` — a harness with no external dependencies (it shares the small
  path-only `shared` crate) that drives every scenario below on a free port and
  prints comparable timings and checks. See `PORTABILITY.md` for
  the measured results, the CI short profile and the Linux/macOS unload limits.
- `host/src/bin/hotspike.rs` — a std-only CLI (`status`, `--url`, `--json`,
  `--watch`) over the same status surfaces; `host` also serves a small HTML
  dashboard at `/__hot/dashboard` and the applied-migration ledger at
  `/__hot/migrations`.

On a source change the host fingerprints `handlers/src`, builds the worker,
stages the DLL at a unique path, loads it, checks the worker's iron ABI, builds
and migrates a generation, and swaps. Requests pin their generation through the
response body; response headers and each body frame are copied into host-owned
memory while the generation is pinned, so hyper cannot hold a worker `Bytes`
with a drop vtable in the unloaded DLL. The old router, library and staged file
drop after the last frame. A second fingerprint covers the framework, host, shared state, every
`Cargo.toml` and `Cargo.lock`; any change there refuses to load and asks for a
host restart.

## Measure

```sh
cargo build -p measure
./target/debug/measure        # measure.exe on Windows
```

It starts a fresh host on a free loopback port, drives twenty clean reloads and
every failure path, restores the files it edited, and exits non-zero if an
invariant breaks. The current gate, its final checked-in reports
(`measure-run-2026-12-07-final-20.txt`, `...-final-100.txt`) and the measured
limits are maintained in [ASSESSMENT.md](ASSESSMENT.md); performance tables
elsewhere in this README are historical detail. It also selects the linker for
the whole run and reports it,
so a run cannot silently measure a different build configuration: rust-lld on
Windows-GNU when the toolchain ships it, otherwise the system default.

The current harness has **174 checks at the default 20 reloads on Windows**
and runs a 100-reload soak under the 128-generation Linux/macOS default (the
earlier 20/100-reload soaks ran 172 and 492 checks before the two
generation-limit checks were added). The 5-reload CI profile runs **110 checks
on Windows and 104 on Linux and macOS**: the Windows-only scenarios are
`#[cfg(windows)]`, and the Unix supervisor bounded-restart check is
`#[cfg(unix)]`. CI executes that short harness on Ubuntu, macOS and Windows;
Linux and macOS use polling and the `--allow-unload-leak` TLS policy (see
`PORTABILITY.md`). It covers the historical 132 plus native/polling watch mode,
content-hash skipping, a 20-edit burst, the health gate, a quarantine host, the
overflow path, a startup-edit scenario, the drain bound, the generation limit
(exit 75 before another image loads, plus the Unix supervisor restart at the
limit), four concurrent readers and one writer
across five live swaps, a real supervisor kill/restart plus drain-bound restart,
an unexpected self-exit restart, a hand-started host that must select rust-lld
itself and prove it reached the cargo command, a two-client canary
promote/rollback scenario, a destructive-migration refusal and its explicit
opt-in, the dashboard, the migration ledger, and the CLI's text and JSON output.
The latest clean performance run (`archive/measure-runs-2026-12-07/measure-run-2026-12-07-features-r6.txt`, 175
checks at the time) passed with **p50 1.11 s** (p95 1.32 s, max 1.37 s) and a
943 ms build median; the earlier hardening runs measured p50 1.03–1.20 s (final
1.09 s) with build medians 904–1001 ms. The 40 ms settle and the pre-promotion
health probe are inside those numbers.

The reliability gate is tail-relative: p95 ≤ 2× the run's own p50, p99 ≤ 3×
at 100 samples, plus a 15 s maximum-latency ceiling. CI enforces it with
widened budgets instead of skipping it. The current gate numbers, loaded-stress
result and final reports are maintained in [ASSESSMENT.md](ASSESSMENT.md); the
performance tables below are retained as historical evidence.

Two historical clean 100-reload soaks, run before the newest feature checks,
passed 476 checks each:

- native (`archive/measure-runs-2026-12-07/measure-soak-2026-12-07-native-final3.txt`): p50 1.07 s, p95 1.10 s,
p99 1.11 s, max 1.26 s; +0.0 KiB RSS over the last five reloads, +788 KiB
total; 408 real notifications, 0 overflows; 6,922 mixed read/write requests
during five swaps, 0 failed.
- forced polling (`archive/measure-runs-2026-12-07/measure-soak-2026-12-07-poll-final3.txt`): p50 1.05 s, p95
1.07 s, p99 1.09 s, max 1.26 s; +52 KiB over the last five, +720 KiB total;
6,937 requests, 0 failed. This soak caught a real bug: an edit made during a
polling build was folded into the next metadata baseline and lost until another
save. Polling now reconciles content after every build, and the burst serves
the last edit.

The harness is the acceptance gate; `bash scripts/verify.sh` (or
`scripts/verify.ps1`) runs the unit tests, builds both crates and runs it. The journal/canary runs first measured p50 1.24 s; the A/B
in `archive/measure-runs-2026-12-07/measure-linker-ab-2026-12-07.txt` found they had lost the rust-lld export
and were linking with GNU ld (1083 vs 944–947 ms build). That is the harness
configuration, not the code: both the harness and a hand-started host now select
the same linker automatically (see Run).
On Linux (glibc) and macOS (dyld) a run that keeps more than one generation
mapped fails unless `--allow-unload-leak` is passed (`--allow-macos-leak` is
kept as an alias); see `PORTABILITY.md` for the TLS cause, the CI results and
what remains unproven.

A detailed net-impact assessment for the framework is in
[`ASSESSMENT.md`](ASSESSMENT.md).

## Build profile

The reload is the worker build, so the worker is built with debug info off,
symbols stripped, size-first optimization (`opt-level = "z"`), 8 codegen units,
and iron without the three SQL drivers:

```toml
[profile.dev]
debug = 0
strip = "symbols"
opt-level = "z"
codegen-units = 8
```

`host` and `handlers` use `iron = { default-features = false }`. Iron's default
features still include SQLite, Postgres and MySQL, and configuring a gated
driver is a startup error. On Windows, rust-lld cuts another ~0.13–0.17 s from
the link; the harness now selects it automatically (see the A/B note in
`PORTABILITY.md`). Measured medians (full table in `PORTABILITY.md`): build 3.54 s /
122.4 MiB before, 3.02 s after `debug = 0`, 2.25 s after gating the drivers,
2.04 s after stripping, and **0.94 s** in the watcher with the final
opt-z/8-CGU profile; the image is 4.0 MiB and the reload is **4.51 → 1.09 s**
p50. The earlier opt0/4-CGU profile built slightly faster (0.90 s) but produced
an 8.1 MiB image that loaded in 0.34 s, so its reload was 1.27 s. That opt1
rejection came from the full-debuginfo, 17.6 MiB configuration, not from
optimization itself; comment-only probes are not evidence because incremental
compilation can skip codegen. With debug info off, size-first optimization
compiles a real edit in 0.94 s and halves the image.
The 8-CGU choice is also best at opt-z: 12 units matched p50 1.09 s but built
0.95 s and loaded 0.113 s; 16 units fell to 1.11 s. At opt1, 16 units built in
0.85 s but ballooned to 7.3 MiB and 0.31 s load (a checks-off probe), while
`opt-level = 2` took 1.12 s to build and loaded in 0.13 s. `opt-level = "s"`
measured 1.11–1.12 s and 4.1 MiB; `"z"` won. `codegen-units = 1` and
`incremental = false` were slower.
The ORM test modules are gated behind `sqlite` as a
whole, not test by test: the default suite keeps 493 lib tests, and `cargo test
--no-default-features --lib` runs 377, so 116 ORM tests (including some
memory/file ones) do not run without defaults.

## Watcher

`handlers/src` is watched natively on Windows with `ReadDirectoryChangesW`;
the polling fallback is used on other platforms or when the directory cannot be
opened, and `HOTSPIKE_WATCH=poll` forces it. The OS layer only reports "something
changed". The decision comes from a **content hash** of every `.rs` file, so a
save that writes identical bytes spends no build, while a same-size write with a
preserved timestamp is still detected on the native path. A 40 ms quiet period
(capped at 500 ms) folds a save burst into one build. Edits made during a build
stay queued and produce at most one follow-up build, which compiles the latest
content; a full notification buffer is answered by rescanning the tree, whether
Windows reports it as a successful zero-byte read or as
`ERROR_NOTIFY_ENUM_DIR`. Only other errors end the native watch and fall back
to polling. `HOTSPIKE_WATCH_FAULT=overflow` reports every notification as a lost
buffer so that path can be exercised; a dedicated harness host runs with it, so
the primary run stays on the real notification path. The polling fallback
reconciles content after every build, so an edit made while a build runs is
rebuilt instead of being folded into the next metadata baseline.

Counters in `/__hot/status.json`: `watch_mode`, `watch_events`,
`watch_overflows`, `watch_settles`, `watch_skipped`, `watch_coalesced`,
`watch_last_settle_ms`. Idle CPU is **0.00–0.03 CPU-seconds per 10 s** with
native events (≤0.3% of one core) versus **0.08–0.11** for the polling fallback
(0.8–1.1%); the fallback pre-filters with a metadata stamp so it does not
re-read files at idle. The old metadata poll measured 0.16.

## Canary and the migration fence

With `HOTSPIKE_CANARY=1`, a reload loads a candidate instead of replacing the
primary. Default traffic keeps the primary; a request with
`X-Hotspike-Canary: 1` uses the candidate, with its own session because the
cookie belongs to the client. `POST /__hot/canary/promote` makes the candidate
primary, and `POST /__hot/canary/rollback` drops it while the primary keeps
serving. The two-client path is automated: the harness requires the candidate to
serve only the opted-in client, the default to stay on the baseline, promotion
to change it without a restart, a second candidate to stay canary-only, and
rollback to return to one live / zero pinned generations. The health gate runs
before a candidate is offered; a quarantined candidate is never promoted. A
dedicated host fails the candidate's health probe and the harness requires
`canary_ready: false`, one recorded health failure, the failing route in the
error, and the primary page, generation, live/pinned counts and staged file
unchanged. Promotion re-probes the candidate immediately before the pointer
swap, so a candidate that went unhealthy while waiting cannot be promoted. The
harness arms a forced probe failure and requires HTTP 503, the candidate still
ready, the primary page unchanged, and the reason in `last_error`. A destructive
pending migration is fenced in canary mode too.

Pending migrations are dry-run into iron's pure `Schema` before
`migrate()` runs (when the fence is enforcing). `DropTable`, `RemoveColumn` and `ChangeColumn` are refused
unless `HOTSPIKE_ALLOW_DESTRUCTIVE_MIGRATIONS=1`, naming the version and every
operation, and the old generation keeps serving. Only pending versions are
checked, so an old destructive migration already in the ledger does not block
every later reload. This applies to the startup generation and to canaries; a
canary's additive migrations still run on load against the shared database,
before promotion. The harness proves both halves: a refuse host keeps its
generation and page, then an opt-in host applies the same create/drop migration
and serves. `/__hot/migrations` lists the applied version/name ledger.

## Status dashboard and CLI

`GET /__hot/dashboard` is a dependency-free HTML page that polls
`/__hot/status.json` once a second and shows generation, state, last error,
reload stage timings, live/pinned counts, watch counters, migrations and canary
state. `GET /__hot/migrations` returns
`{"migrations":[{"version":...,"name":...}]}` from iron's ledger table.

The CLI needs no runtime beyond the host's own build:

```sh
./target/debug/hotspike status
./target/debug/hotspike status --url 127.0.0.1:3111 --json
./target/debug/hotspike status --watch
```

It asks `/__hot/status` or `/__hot/status.json`, exits non-zero on a connection
or HTTP error, and has unit tests for argument and response parsing. The
harness runs its text and JSON forms against the live host.

## Generations: health gate, drain bound, supervisor

After a reload stages and loads a candidate, the host requests
`HOTSPIKE_HEALTH_PATH` (default `/db`, a read-only route) through the
**candidate's own router** before making it primary. A non-2xx response, a
transport error or a 2 s timeout quarantines it: the old generation keeps
serving, the candidate is dropped and its staged file removed, and the journal
records `quarantined`, the failing path and `health_failures`. The startup
generation is deliberately not gated, so a bad health path still starts the
host and can be fixed. `HOTSPIKE_HEALTH_TIMEOUT_MS`, `HOTSPIKE_DRAIN_WARN_MS`
and `HOTSPIKE_DRAIN_KILL_MS` (0 disables) tune the bounds;
`HOTSPIKE_STARTUP_HOLD_MS` opens a post-build window for the startup test
(default 0).

`HOTSPIKE_MAX_GENERATIONS` caps how many worker libraries one host process may
load (0 disables). The default is 128 on Linux and macOS, where old images
stay mapped (startup plus a 100-reload soak stays under it), and 0 on Windows.
When the cap is reached, the next reload exits
75 before loading another worker; the supervisor restarts the host, which
loads the latest source as generation 1. Startup counts as one image;
quarantined and canary candidates count because they were loaded too, and
failed load attempts count conservatively because they may map an image before
refusal. The
harness starts a host with a limit of 2, requires the first reload to serve,
and requires the next edit to exit 75 with a `worker generation limit 2` line.

A generation pinned by a long-lived body is reported after 10 s
(`drain_warnings`, `pinned_since_unix_ms`) and, if it is still pinned at 120 s,
the host exits with status 75 and a log line instead of leaking the image; the
supervisor restarts it. The harness proves that bound at 1.5 s with a 300 ms
warning: an 8 s request pins the old generation and the host exits 75 with a
`still pinned` log line. `scripts/host-supervisor.ps1` streams the log and
restarts after an unexpected exit with 250 ms → 5 s backoff; the harness kills
the supervised host and requires a new PID serving the same port and the page
with its row, then pins a request past the drain bound and requires the exit-75
branch to restart with the new page. `scripts/host-supervisor.sh` provides the
same restart loop and 250 ms → 5 s backoff on Unix; the harness runs it with
`HOTSPIKE_MAX_GENERATIONS=2` and requires exit 75 to restart the host and serve
the newly edited page. A third scenario makes the host exit by
itself with code 1 through a one-shot test hook
(`HOTSPIKE_TEST_CRASH_AFTER_MS` plus `HOTSPIKE_TEST_CRASH_MARKER`); the marker
makes the restarted host stay up, and the harness requires a new PID serving and
the supervisor's `host exited with code 1` line. A restart loses
in-memory host state and briefly drops the listener; it is the honest remedy for
a foreign worker panic or a stuck generation.

## The 0.77 s target (historical; deprioritized)

**0.77 s was the earlier hard target. It is deprioritized now:** the active
target is reliability and the 1% tail (`ASSESSMENT.md`), not a faster median.
Nothing below deletes the feasibility work; it is kept as a floor analysis.
The measured cycle after
the watcher hardening is 1.03–1.20 s p50 (p95 1.06–1.23); the final run is
1.09 s p50 / 1.13 s p95, and the two 100-reload soaks are 1.07 / 1.10 / 1.11 s
and 1.05 / 1.07 / 1.09 s (p50/p95/p99). The latest gate result and the separate
loaded-stress result are maintained only in `ASSESSMENT.md`. Build medians are
904–1001 ms, and
`Library::new` costs a stable 107–114 ms per reload (draw, migrate and router
are each under 1 ms). The settle and probe are inside those numbers, so the gap
is ~0.26–0.43 s. None of it is
watcher overhead: a 4.0 MiB cdylib build (0.90–1.00 s) plus 0.11 s
`LoadLibrary` is the floor, and profile/linker tuning cannot remove it (the
0.94 s build is already rust-lld's best). Reaching
0.77 s needs the **C-ABI micro-worker**: a worker DLL with a stable C ABI calling
a preloaded host runtime, estimated at 0.3–0.4 s end to end. That spike was
proposed and time-boxed in `FEASIBILITY.md`; it is not active work. Subsecond
and Wasm remain time-boxed experiments with automatic fallback to the cdylib
path. Do not advertise 0.77 s
until a spike measures it. The current gate enforces a relative tail (p95 ≤ 2×
the median, p99 ≤ 3× at 100 samples) plus a maximum-latency ceiling, both
locally and in CI.

## Earlier manual runs (superseded by the harness)

Windows 11, warm cargo target, two host runs:

- **Clean reload:** 5.1 s, 7.9 s and 8.8 s end-to-end; 5.2–5.8 s for the later
  one-migration/ABI rebuilds; 9.2 s observed while an 8 s request was in flight.
  No-op worker build 0.36 s; source rebuild 2.6 s on the earlier loader. The
  listener and host PID never changed.
- **State survives:** one cookie over one host run showed `v5 session 1 db 1`,
  `session 2 db 2`, `v6 session 3 db 26` after a controller reload, `session 4`
  after a template-only edit, `v7 session 5 db 52` after an in-flight swap,
  `session 6 db 53` during a compile failure, and `session 7 db 54` after
  recovery. A second run continued `1→9` for both session and DB row.
- **DB and migrations:** a worker `Counter` row and its `_iron_migrations`
  history live in the host-owned database. A second migration
  (`add_label_to_counters`) applied on a reload; `/db` then returned
  `{"count":5,"id":1,"label":null}` for the pre-existing row. The migration was
  skipped on later generations.
- **Templates hot:** editing the ERB changed the page with no rebuild and no
  generation change.
- **In-flight:** an 8 s request started before the edit returned `slow v2`; the
  next returned `slow v3`; the DB row and session continued.
- **Compile failure:** the old generation kept serving (v7/session 6/db 53), the
  status carried the compiler stderr, and removing it recovered to generation 4.
- **Failed migration:** generation 2 stayed up with the row untouched
  (`session 6/db 6`), the status carried the migration error, no staged file
  leaked, and removing it recovered to generation 3. The harness now triggers
  the current message and checks the row still advances.
- **ABI mismatch:** the worker exported `iron_abi_fingerprint ^ 1`; the host
  refused with both hashes, generation 3 kept serving (`session 8/db 8`), no
  reload or file leak; reverting recovered to generation 4 (`session 9/db 9`).
- **Manifest guard:** touching `handlers/Cargo.toml` set the restart error,
  generation 1 kept serving (`session 2/db 2`), and zero reloads occurred.
- **Panic:** a worker panic caught *inside* the worker returns 200 and the host
  stays alive. A panic crossing the dylib is a foreign exception the host
  cannot catch; that path aborts.
- **Disk:** in an early debuginfo-heavy run, one ~123 MB staged DLL after all
  reloads (the current artifact is 4.0 MiB), not one per generation.

## Run

```sh
cargo build -p host
cargo run -p host
```

```sh
curl -c cookies -b cookies http://127.0.0.1:3111/
curl http://127.0.0.1:3111/db
# edit handlers/src/lib.rs or views/hello/index.html.erb
curl -c cookies -b cookies http://127.0.0.1:3111/
curl http://127.0.0.1:3111/__hot/status
curl http://127.0.0.1:3111/__hot/status.json
```

For a preview of a reload before promoting it, start the host with
`HOTSPIKE_CANARY=1`; send canary traffic with
`X-Hotspike-Canary: 1`, then `POST /__hot/canary/promote` or
`POST /__hot/canary/rollback`. A destructive pending migration is refused
unless `HOTSPIKE_ALLOW_DESTRUCTIVE_MIGRATIONS=1` (reported as
`allow_destructive_migrations` in `/__hot/status.json`); inspect the applied
ledger at `/__hot/migrations` and the HTML panel at `/__hot/dashboard`, or run
`./target/debug/hotspike status --url 127.0.0.1:3111`. See `FOLLOWUPS.md` for the
semantics and remaining limits.

The worker is `handlers`; cargo names it `handlers.dll` on Windows,
`libhandlers.so` on Linux and `libhandlers.dylib` on macOS. The host stages it
under `target/hot` and reads `HOTSPIKE_ADDR` (default `127.0.0.1:3111`) for the
listener. A non-loopback address, `Host` or `Origin` is refused unless
`HOTSPIKE_ALLOW_REMOTE=1` is set: the dev host has no authentication and
executes the code you build.

The harness and a host started by hand share one policy. On Windows-GNU, when
`CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER` is unset, both select the active
toolchain's rust-lld; a plain `cargo run -p host` therefore builds with the
same linker configuration as a measured run, within probe noise, without any
shell setup. An explicit value still wins, so exporting a different linker
overrides the automatic choice.

The host applies the choice to every worker build and prints `worker linker …`
at startup; `/__hot/status.json` reports `worker_linker` as
`rust-lld (selected automatically)` or `<program> (from the environment)`. If
the toolchain ships no rust-lld the label is `system default (rust-lld not
found)` and the build still works with the WinLibs GNU ld, about 0.15 s slower
per reload. Linux and macOS use their system linker. Before/after numbers are in
`archive/measure-runs-2026-12-07/measure-manual-linker-2026-12-07.txt` (controlled manual median 1.26 -> 1.13 s;
the external probe for a plain `cargo run -p host` measured 1.16 s once warm,
with the host's own reload at 1.05 s; the older 1.54 s before-run used a probe
that inflated builds).

## Constraints found the hard way

1. **Do not build/serve iron inside the worker.** A cdylib carries its own
   statically linked Tokio. Iron's `tokio::time::timeout` in worker code panicked
   with "no reactor running" and aborted across the FFI boundary.
2. **No worker-owned threads or timers.** A `futures-timer` thread outlived the
   dylib and caused `0xc0000005` on unload. A blocking sleep also starves a host
   runtime thread.
3. **Drop order matters.** Router clone and generation body pin the generation;
   worker objects drop before the library; the staged file after the library.
4. **No cross-dylib panic catching.** Catch inside the worker, or let a
   supervisor restart the host.
5. **ABI drift is UB.** The worker/host handshake plus the framework fingerprint
   (manifests, lock, host, shared, iron) must refuse a mismatched load.
6. **TLS and unloading.** Windows runs TLS destructors on the unloading thread;
   other threads leak. Linux (glibc) and macOS (dyld) keep a library mapped
   while live runtime threads hold TLS destructors from it; Iron's view engine
   registers `thread_local!` values with `Drop`, so old worker images stay
   loaded there. `HOTSPIKE_MAX_GENERATIONS` bounds one process to 128 loaded
   worker libraries on Linux/macOS by default and exits 75 at the cap so the
   supervisor restarts the host; old images still stay mapped within that
   lifetime, so moving that view state off TLS is still the only way to prove
   unload. `PORTABILITY.md` records the measured CI policy.
7. **Host-level changes restart.** `Cargo.toml`, `Cargo.lock`, `host/src`, the
   shared layout and iron changes are supervisor work.
8. **Driver features are build-time.** The spike disables SQLite/Postgres/MySQL
   for link speed; an app that needs one must enable it in both host and worker,
   and the worker grows accordingly.

## Not yet proven

- A migration that rewrites existing rows, and a failure **mid-operation** (the
  failed migration here fails before changing anything). The destructive fence
  classifies declared `Schema` operations; it cannot see raw SQL run inside a
  migration function.
- SSE/WebSocket streaming through `GenerationBody`; ordinary and buffered bodies
  are exercised.
- **Unload on Linux and macOS.** CI run `50024613860` (commit `ee75c82`) builds
  the workspace, runs the unit tests and Iron's default and driver-free library
  tests, and runs the 5-reload harness on Ubuntu, macOS and Windows (104 checks
  on Linux and macOS, 110 on Windows, including the Unix supervisor restart at
  the generation limit). Linux and macOS pass the runtime checks with
  `--allow-unload-leak`, but old worker images stay mapped there: glibc and
  dyld keep a library while long-lived runtime threads hold TLS destructors,
  and Iron's view engine uses `thread_local!` values with `Drop`. Linux CI
  ended with 14 mapped worker images and RSS 7.2 -> 14.0 MiB over five reloads
  (about +1.0 MiB per reload); macOS ended with 17 images and RSS 5.1 -> 11.6
  MiB. The host now bounds
  this lifetime by default with `HOTSPIKE_MAX_GENERATIONS=128` (the next reload
  exits 75 for the supervisor to restart) and both supervisors restart at the
  limit; old images still stay mapped within one host lifetime, so unload
  remains unproven and moving Iron's view state off TLS is still needed for
  flat long-run memory. Windows still proves unload. See `PORTABILITY.md`.
- The Unix supervisor is exercised by the harness at the generation limit;
  the Windows PowerShell supervisor also covers killed and unexpected-exit
  restarts. The CLI's `--watch` loop is unit-tested and its one-shot forms
  run in the harness; the loop itself is not scripted.
- Render-heavy controllers (worker TLS) and the release profile.
- Worker panics outside the worker-side catch aborts (a supervisor restart is
  the intended answer).
- A host/worker build with different driver features has not been run end to
  end; the ABI fingerprint includes the three feature bits, so the host would
  refuse it, but that specific refusal is not in the harness.
- A worker built by a different toolchain is refused through the compiler
  provenance in the ABI fingerprint. This was exercised end to end: a stable
  host built the worker with nightly and exited 1 with an ABI mismatch
  (`archive/measure-runs-2026-12-07/measure-toolchain-refusal-2026-12-07.txt`). It is a manual check, not a
  harness scenario; the normal harness also exercises a forged ABI value.

## Toward `iron dev`

1. **Extract** the loader, `GenerationBody` and watcher into an `iron-hot` crate;
   add `iron dev` with a supervisor that restarts on framework changes/aborts;
   generate the host/worker split for an app. Shrink `host/src/main.rs` to
   composition. The harness helpers are already split out of
   `measure/src/main.rs` into `http`, `parse`, `process` and `probe` modules;
   `run()` still owns the scenario sequence.
2. **Boundary contract:** generate worker-side catch wrappers for every action,
   filter, stream poll, `draw_routes` and migration; keep the ABI/manifest
   fingerprint; test deliberate feature/manifest/ABI mismatches. Wrap
   application code so a bad worker cannot abort the dev host.
3. **Performance:** the measured reload is p50 1.03–1.09 s, p95 1.06–1.13 s
   and max 1.22–1.36 s after the native watcher (the earlier 119-check runs
   measured p50 1.09 s, p95 1.11 s, max 1.24–1.30 s; 100-reload p99 1.10 s),
   down from 4.5–4.9 s. The journal/canary runs' 1.24 s p50 was a lost rust-lld export,
   not a code regression: the A/B measured GNU ld 1083 ms vs rust-lld 944–947 ms
   build, and with the harness selecting rust-lld the final two runs measured
   p50 1.09 s again (p95 1.11–1.13 s). `[profile.dev]` (no debuginfo, stripped, size-first opt-level,
   8 CGUs), that linker choice and gating the DB drivers did the work; the
   worker is 4.0 MiB. The <2 s target is met on Windows.
   **The 0.77 s target is deprioritized, not met** (see `FEASIBILITY.md`); the
   active target is the relative tail in `ASSESSMENT.md`. CI adds a short
   5-reload Linux/macOS runtime check (not a 20/100-reload soak), and a worker
   that actually uses a SQL driver will be larger.
4. **Migrate a real app:** after the Linux/macOS unload limit in
   `PORTABILITY.md` is handled (the bounded-generation restart is now
   implemented; moving Iron's view state off TLS remains open for unload
   proof and flat long-run memory), convert the blog example, run its
   controller tests, exercise a new and a failed migration, sessions, views and
   the DB adapter (memory/file/SQLite), then add CI coverage and the
   release-static path.
5. **Decide the commit:** the iron `AppServices.migrations`/
   `Application::migrations()` and `ABI_FINGERPRINT` changes are uncommitted;
   the spike is outside the repo.

## Repo change

Uncommitted in `crates/iron/Cargo.toml`, `build.rs`, `application.rs`, `config.rs`,
`lib.rs`, `prelude.rs`, `orm/{callbacks,database,migrations,mod,query}.rs` and
`tests/{mysql,postgres}.rs`:

- `AppServices` carries host-owned `migrations`; `from_services`/`services`
  preserve them; the lib test `from_services_keeps_host_owned_migrations`
  passes.
- `ABI_FINGERPRINT` is the worker/host handshake value; it hashes the crate
  version, SQL driver bits and the compiler provenance emitted by `build.rs`.
- The SQL drivers are behind default-on `sqlite`, `postgres` and `mysql`
  features; `Database::sqlite`/`sqlite_memory`/`postgres`/`mysql` and their
  modules are gated, and configuring a disabled driver returns an error.
