//! Cross-platform measurement harness for the iron hot-reload spike.
//!
//! Run it from the `hotspike` root:
//!
//! ```sh
//! cargo build -p measure
//! ./target/debug/measure        # measure.exe on Windows
//! ```
//!
//! It builds a fresh host, starts it on a free loopback port and drives the
//! scenarios that matter for an in-process reload: twenty clean reloads (set
//! `HOTSPIKE_RELOADS=100` for a tail run), a template edit, an in-flight
//! request, a compile failure, a failed migration, an ABI
//! mismatch, a manifest edit, a worker panic, and continuous load across a
//! swap. Every timing is measured from the source edit to the first response
//! from the new generation, so the numbers are end to end and comparable on
//! every OS.
//!
//! It fails (non-zero exit) when an invariant breaks: a request error during a
//! swap, a lost session or row, a stale generation serving, more than one
//! staged library, or a host that died. The platform-specific unload proof is
//! read from the OS: on Windows a still-mapped DLL cannot be deleted, on Linux
//! the old path must leave `/proc/<pid>/maps`, and on macOS `lsof` reports what
//! dyld actually unloaded (it is allowed to refuse).
//!
//! Source edits are restored when the process exits, including on failure.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

mod metrics;
mod report;

use metrics::{fmt_bytes, fmt_ms, fmt_s, pct, pct_u128, tail_is_within};
use report::Report;
use shared::status::Status as JsonStatus;

const HOST_READY_TIMEOUT: Duration = Duration::from_secs(240);
const RELOAD_TIMEOUT: Duration = Duration::from_secs(180);
const QUIET: Duration = Duration::from_millis(400);
const SETTLE: Duration = Duration::from_millis(800);
const WORKER_SRC: &str = "handlers/src/lib.rs";
const VIEW_PATH: &str = "views/hello/index.html.erb";
const MANIFEST: &str = "handlers/Cargo.toml";

const EMPTY_MIGRATIONS: &str = "fn measure_migrations() -> Vec<Migration> {\n    Vec::new()\n}";

/// A migration that creates a scratch table and drops it: genuinely
/// destructive, but harmless when explicitly allowed because it leaves no
/// schema behind.
const DESTRUCTIVE_MIGRATIONS: &str = "fn measure_migrations() -> Vec<Migration> {\n    vec![\n        Migration::new(\"20261207000011\", \"measure_destructive\", measure_destructive_migration),\n    ]\n}\n\nfn measure_destructive_migration(schema: &mut Schema) {\n    schema.create_table(\"measure_scratch\", |table| {\n        table.integer(\"n\");\n    });\n    schema.drop_table(\"measure_scratch\");\n}";

const BAD_MIGRATIONS: &str = "fn measure_migrations() -> Vec<Migration> {\n    vec![\n        Migration::new(\"20261207000009\", \"measure_bad_migration\", measure_bad_migration),\n    ]\n}\n\nfn measure_bad_migration(schema: &mut Schema) {\n    schema.remove_column(\"counters\", \"missing_column\");\n}";

const GOOD_ABI: &str =
    "pub extern \"Rust\" fn iron_abi_fingerprint() -> u64 {\n    iron::ABI_FINGERPRINT\n}";
const BAD_ABI: &str =
    "pub extern \"Rust\" fn iron_abi_fingerprint() -> u64 {\n    iron::ABI_FINGERPRINT ^ 1\n}";

fn main() {
    match run() {
        Ok(()) => println!("\nMEASURE OK"),
        Err(error) => {
            eprintln!("\nMEASURE FAILED: {error}");
            std::process::exit(1);
        }
    }
}

fn run() -> Result<(), String> {
    let root = std::env::current_dir().map_err(|error| format!("current directory: {error}"))?;
    // Linux (glibc) and macOS (dyld) keep a worker mapped while long-lived
    // runtime threads hold TLS destructors from it (iron's view engine uses
    // thread_local values with Drop). On those platforms the flag records the
    // leak policy instead of pretending the unload gate passed. The old
    // macOS-only spelling stays accepted.
    let allow_unload_leak =
        std::env::args().any(|arg| arg == "--allow-unload-leak" || arg == "--allow-macos-leak");
    if !root.join(WORKER_SRC).is_file() {
        return Err(format!(
            "run this from the hotspike root; {} is missing in {}",
            WORKER_SRC,
            root.display()
        ));
    }

    let mut report = Report::default();
    report.metric(
        "platform",
        format!("{} {}", std::env::consts::OS, std::env::consts::ARCH),
    );
    report.metric("rustc", rustc_version());
    report.metric(
        "logical cpus",
        thread::available_parallelism()
            .map(|count| count.get().to_string())
            .unwrap_or_else(|_| "?".to_string()),
    );

    // The same policy the host applies to its own worker builds. The harness
    // owns every cargo invocation in a run, so it exports one choice before
    // any child starts; the host sees it as an explicit setting and reports
    // the same linker it builds with.
    let linker = shared::linker::choose_worker_linker();
    linker.export();
    report.metric("worker linker", linker.label());
    // The host reports the same policy: either its own automatic choice or the
    // explicit value this process exported. The shared name is stable across
    // both, so rewording the display label cannot change what is compared.
    let expected_linker = linker.name().to_string();

    let host_build = cargo_build(&root, "host")?;
    report.metric("cargo build -p host", fmt_s(host_build));
    let worker_build = cargo_build(&root, "handlers")?;
    report.metric(
        "cargo build -p handlers (first warm build)",
        fmt_s(worker_build),
    );
    let worker_noop = cargo_build(&root, "handlers")?;
    report.metric("cargo build -p handlers (no changes)", fmt_s(worker_noop));

    // These guards own the original source. They are dropped after the host
    // (declaration order below), so a failed run leaves the tree as it was.
    let worker = SourceFile::open(root.join(WORKER_SRC))?;
    let view = SourceFile::open(root.join(VIEW_PATH))?;
    let manifest = SourceFile::open(root.join(MANIFEST))?;

    // A previous host (or a parallel run) can hold the staged DLL open. Clear
    // it now so a stale lock fails with a clear message instead of looking like
    // a generation leak later.
    clean_staging(&root)?;

    let port = free_port()?;
    // No fault injection here: the primary run must exercise the normal native
    // notification path. The injected-overflow host below covers the overflow
    // consumer separately.
    // The failed-migration scenario below uses a destructive remove_column and
    // expects the database to reject it. The fence has its own dedicated hosts,
    // so this primary host opts in explicitly to reach the database error.
    let mut host = HostProcess::start_with(
        &root,
        port,
        &[("HOTSPIKE_ALLOW_DESTRUCTIVE_MIGRATIONS", "1")],
        "host",
    )?;
    let startup = Instant::now();
    let client = Client::new(port);
    wait_ready(&client, HOST_READY_TIMEOUT).map_err(|error| {
        format!(
            "host did not become ready: {error}\nhost log:\n{}",
            host.log_tail(40)
        )
    })?;
    report.metric("host ready (load + migrations)", fmt_s(startup.elapsed()));
    report.metric("host pid", host.pid().to_string());

    let first = client.get("/").map_err(|error| {
        format!(
            "GET / failed: {error}\nhost alive: {}\nhost log:\n{}",
            host.alive(),
            host.log_tail(40)
        )
    })?;
    report.check(
        "GET / answers 200",
        first.status == 200,
        format!("status {}", first.status),
    );
    let base = page(&first.body)
        .ok_or_else(|| format!("could not parse the page body: {:?}", first.body))?;
    report.check(
        "a fresh database starts at one row",
        base.db == 1,
        format!("db {}", base.db),
    );
    report.check(
        "a fresh session starts at one",
        base.session == 1,
        format!("session {}", base.session),
    );
    report.metric("initial version", base.version.clone());
    let startup_rss = rss_bytes(host.pid());
    report.metric(
        "host RSS after startup",
        startup_rss
            .map(fmt_bytes)
            .unwrap_or_else(|| "?".to_string()),
    );

    let mut current = base;
    let initial_text = client.status()?;
    let mut generation = initial_text.generation;
    report.check(
        "the first generation is 1",
        generation == 1,
        format!("generation {generation}"),
    );
    report.check(
        "text status keeps last_error last",
        initial_text.last_error == "<none>",
        format!("last_error {:?}", initial_text.last_error),
    );

    // The journal is deliberately checked independently of the text status:
    // the contract is machine-readable, and this catches a JSON field/routing
    // regression without adding a serde dependency to the harness.
    let initial_json = client.status_json()?;
    report.check(
        "status.json is serving the first generation",
        initial_json.generation == 1
            && initial_json.state == "serving"
            && initial_json.live_generations == 1
            && initial_json.pinned_generations == 0
            && initial_json.pid > 0
            && initial_json.route_count > 0
            && initial_json.migrations_applied > 0,
        format!(
            "generation {}, state {}, live {}, pinned {}",
            initial_json.generation,
            initial_json.state,
            initial_json.live_generations,
            initial_json.pinned_generations
        ),
    );
    // This proves the setting reached the host, which is the assumption that
    // failed for the journal-era runs. The build A/B in `PORTABILITY.md`
    // proves the linker is what changes the build time.
    report.check(
        "the host inherited the linker the harness selected",
        linker_name(&initial_json.worker_linker) == expected_linker,
        format!(
            "host reports {:?}, expected {:?}",
            initial_json.worker_linker, expected_linker
        ),
    );
    report.check(
        "the watcher picks a mode and reports it",
        if std::env::var("HOTSPIKE_WATCH").as_deref() == Ok("poll") {
            initial_json.watch_mode.starts_with("polling")
        } else if cfg!(windows) {
            initial_json.watch_mode == "native"
        } else {
            initial_json.watch_mode.starts_with("polling")
        },
        format!("watch mode {:?}", initial_json.watch_mode),
    );
    report.check(
        "the startup generation is not health-gated",
        initial_json.health_checks == 0 && initial_json.health_failures == 0,
        format!(
            "{} check(s), {} failure(s) at startup",
            initial_json.health_checks, initial_json.health_failures
        ),
    );
    let dashboard = client.get("/__hot/dashboard")?;
    report.check(
        "the dashboard route serves a status panel",
        dashboard.status == 200
            && dashboard.body.contains("hotspike dashboard")
            && dashboard.body.contains("/__hot/status.json")
            && dashboard.body.contains("setInterval"),
        format!("HTTP {}, {} bytes", dashboard.status, dashboard.body.len()),
    );
    let ledger = client.get("/__hot/migrations")?;
    report.check(
        "the migration ledger endpoint lists applied versions",
        ledger.status == 200
            && ledger.body.contains("\"version\"")
            && ledger.body.contains("20261207000001")
            && ledger.body.contains("20261207000002")
            && ledger.body.contains("create_counters")
            && ledger.body.contains("add_label_to_counters"),
        format!("HTTP {}, body {:?}", ledger.status, ledger.body),
    );
    let cli = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|directory| directory.to_path_buf()))
        .map(|directory| {
            directory.join(if cfg!(windows) {
                "hotspike.exe"
            } else {
                "hotspike"
            })
        })
        .ok_or_else(|| "could not locate the harness directory".to_string())?;
    let cli_url = format!("127.0.0.1:{port}");
    let cli_text = Command::new(&cli)
        .args(["status", "--url", &cli_url])
        .output()
        .map_err(|error| format!("could not run {}: {error}", cli.display()))?;
    let cli_text_out = String::from_utf8_lossy(&cli_text.stdout).to_string();
    report.check(
        "the status CLI prints the text surface",
        cli_text.status.success() && cli_text_out.starts_with("generation:"),
        format!(
            "exit {:?}, stdout {:?}, stderr {:?}",
            cli_text.status.code(),
            cli_text_out.chars().take(120).collect::<String>(),
            String::from_utf8_lossy(&cli_text.stderr)
                .chars()
                .take(120)
                .collect::<String>()
        ),
    );
    let cli_json = Command::new(&cli)
        .args(["status", "--url", &cli_url, "--json"])
        .output()
        .map_err(|error| format!("could not run {}: {error}", cli.display()))?;
    let cli_json_out = String::from_utf8_lossy(&cli_json.stdout).to_string();
    report.check(
        "the status CLI prints JSON on request",
        cli_json.status.success() && cli_json_out.contains("\"state\":\"serving\""),
        format!(
            "exit {:?}, stdout {:?}",
            cli_json.status.code(),
            cli_json_out.chars().take(120).collect::<String>()
        ),
    );
    report.check(
        "status.json reports the route shape and startup migrations",
        initial_json.route_count > 0
            && initial_json.route_fingerprint.is_some()
            && initial_json.migrations_applied > 0,
        format!(
            "{} route(s), fingerprint {:?}, {} migration(s) applied",
            initial_json.route_count,
            initial_json.route_fingerprint,
            initial_json.migrations_applied
        ),
    );

    // A route addition is the positive control for the route fingerprint. It
    // is not enough for the field to exist; a reload must actually report the
    // shape change and the restore must report the reverse change.
    let initial_route_count = initial_json.route_count;
    let route_anchor = "    app.routes().get::<Db>(\"/db\", \"index\");\n";
    let route_probe =
        format!("{route_anchor}    app.routes().get::<Hello>(\"/route-probe\", \"show\");\n");
    worker.replace(route_anchor, &route_probe)?;
    wait_generation(&client, generation + 1, RELOAD_TIMEOUT)?;
    generation += 1;
    let route_added = client.status_json()?;
    report.check(
        "a reload reports an added route",
        route_added.route_changed && route_added.route_count == initial_route_count + 1,
        format!(
            "route_changed {}, route_count {} -> {}",
            route_added.route_changed, initial_route_count, route_added.route_count
        ),
    );
    let route_log =
        std::fs::read_to_string(root.join("target/measure/host.log")).unwrap_or_default();
    report.check(
        "a route change is logged for the developer",
        route_log.contains("worker route table changed"),
        "host log has the route-change warning".to_string(),
    );
    worker.replace(&route_probe, route_anchor)?;
    wait_generation(&client, generation + 1, RELOAD_TIMEOUT)?;
    generation += 1;
    let route_restored = client.status_json()?;
    report.check(
        "restoring a route reports the reverse change",
        route_restored.route_changed && route_restored.route_count == initial_route_count,
        format!(
            "route_changed {}, route_count {} (expected {})",
            route_restored.route_changed, route_restored.route_count, initial_route_count
        ),
    );

    let db_probe = client.get("/db")?;
    report.check(
        "/db reads the same row the page counted",
        db_probe.body.contains(&format!("\"count\":{}", current.db)),
        db_probe.body.trim().to_string(),
    );

    let mut latencies = Vec::new();
    for _ in 0..50 {
        let started = Instant::now();
        let response = client.get("/")?;
        if response.status != 200 {
            return Err(format!("baseline GET / returned {}", response.status));
        }
        latencies.push(started.elapsed());
        current = page(&response.body)
            .ok_or_else(|| format!("could not parse the page body: {:?}", response.body))?;
    }
    report.metric(
        "GET / p50 (50 sequential)",
        fmt_ms(pct(latencies.clone(), 0.50)),
    );
    report.metric("GET / p95 (50 sequential)", fmt_ms(pct(latencies, 0.95)));

    // ----- clean reloads --------------------------------------------------
    // Twenty is the default: enough for a p95 and a max without making every
    // run slow. `HOTSPIKE_RELOADS=100` gives a p99 for the 1%-low question;
    // with only 20 samples a p99 is just the maximum, so it is labeled as
    // such. The working set takes a one-time step while the image is first
    // faulted in; the last five are steady state and are what the leak check
    // below compares.
    let reloads: u64 = std::env::var("HOTSPIKE_RELOADS")
        .ok()
        .and_then(|value| value.parse().ok())
        .filter(|count| *count >= 5)
        .unwrap_or(20);
    let mut clean = Vec::new();
    let mut reload_rss: Vec<Option<u64>> = Vec::new();
    for step in 1..=reloads {
        let version = format!("v{}", 100 + step);
        let started = Instant::now();
        worker.set_const("VERSION", &version)?;
        wait_generation(&client, generation + 1, RELOAD_TIMEOUT)
            .map_err(|error| format!("reload {step}: {error}"))?;
        let elapsed = started.elapsed();
        let page = wait_page_version(&client, &version, Duration::from_secs(10))
            .map_err(|error| format!("reload {step}: {error}"))?;
        clean.push(elapsed);
        generation += 1;

        report.check(
            format!("reload {step} serves {version}"),
            page.version == version,
            format!("version {}", page.version),
        );
        // Session and row both advance once per GET. Comparing their deltas
        // keeps the check exact if a poll had to retry, instead of assuming
        // exactly one request reached the new generation.
        let session_delta = page.session - current.session;
        let row_delta = page.db - current.db;
        report.check(
            format!("reload {step} keeps the session"),
            session_delta >= 1,
            format!("{} -> {} (+{session_delta})", current.session, page.session),
        );
        report.check(
            format!("reload {step} keeps the row"),
            row_delta == session_delta,
            format!("{} -> {} (+{row_delta})", current.db, page.db),
        );
        current = page;

        thread::sleep(QUIET);
        reload_rss.push(rss_bytes(host.pid()));
        let staged = staged(&root);
        report.check(
            format!("reload {step} leaves one worker library on disk"),
            staged.names.len() == 1,
            format!(
                "{} file(s), {}",
                staged.names.len(),
                fmt_bytes(staged.bytes)
            ),
        );
    }
    let reload_p50 = pct(clean.clone(), 0.50);
    let reload_p95 = pct(clean.clone(), 0.95);
    let reload_p99 = pct(clean.clone(), 0.99);
    // With fewer than 100 samples, the p99 index is the last sample: it is the
    // maximum, not a resolved 1% tail. Say so instead of implying otherwise.
    let p99_note = if clean.len() < 100 {
        "; p99 = max below 100 samples"
    } else {
        ""
    };
    report.metric(
        "clean reload p50 / p95 / p99 / max",
        format!(
            "{} / {} / {} / {} (min {}, {} samples{})",
            fmt_s(reload_p50),
            fmt_s(reload_p95),
            fmt_s(reload_p99),
            fmt_s(*clean.iter().max().unwrap()),
            fmt_s(*clean.iter().min().unwrap()),
            clean.len(),
            p99_note
        ),
    );
    // Reliability is relative to this machine's own median, not an absolute
    // speed target: a slow runner can still have a tight tail, and a fast one
    // can have a bad 1% low. p99 is only a resolved percentile at 100 samples.
    // The ratio alone cannot catch a uniformly hung build, so there is also an
    // absolute liveness ceiling. Both are enforced in every run, including CI;
    // hosted jobs may widen the numbers, never remove the assertion.
    let ratio = |name: &str, default: f64| {
        std::env::var(name)
            .ok()
            .and_then(|value| value.parse::<f64>().ok())
            .filter(|value| *value >= 1.0)
            .unwrap_or(default)
    };
    let p95_budget = ratio("HOTSPIKE_TAIL_P95_RATIO", 2.0);
    let p99_budget = ratio("HOTSPIKE_TAIL_P99_RATIO", 3.0);
    let max_budget = Duration::from_millis(
        std::env::var("HOTSPIKE_TAIL_MAX_MS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .filter(|value| *value > 0)
            .unwrap_or(15_000),
    );
    let tail_ok = tail_is_within(
        &clean, reload_p50, reload_p95, reload_p99, p95_budget, p99_budget, max_budget,
    );
    let tail = format!(
        "p50 {}, p95 {} ({:.2}x, budget {p95_budget:.1}x), p99 {} ({:.2}x, budget {p99_budget:.1}x), max {} (liveness ceiling {})",
        fmt_s(reload_p50),
        fmt_s(reload_p95),
        reload_p95.as_secs_f64() / reload_p50.as_secs_f64().max(f64::EPSILON),
        fmt_s(reload_p99),
        reload_p99.as_secs_f64() / reload_p50.as_secs_f64().max(f64::EPSILON),
        fmt_s(*clean.iter().max().unwrap()),
        fmt_s(max_budget)
    );
    report.check(
        "the reload tail stays within the relative budget and liveness ceiling",
        tail_ok,
        tail,
    );
    report.metric(
        format!("host RSS after {reloads} reloads"),
        rss_bytes(host.pid())
            .map(fmt_bytes)
            .unwrap_or_else(|| "?".to_string()),
    );

    // A quiet window after the last reload should leave only the current
    // generation alive. This is the harness's view of the same Arc pinning that
    // RSS and the staged-file checks measure independently.
    let drained = wait_live(&client, 1, Duration::from_secs(5))?;
    report.check(
        "the reload journal has one live generation after clean reloads",
        drained.state == "serving"
            && drained.generation == generation
            && drained.live_generations == 1
            && drained.pinned_generations == 0,
        format!(
            "generation {}, state {}, live {}, pinned {}",
            drained.generation, drained.state, drained.live_generations, drained.pinned_generations
        ),
    );
    report.check(
        "every reload passed the pre-promotion health probe",
        drained.health_checks >= reloads && drained.health_failures == 0,
        format!(
            "{} health check(s) for {} clean reload(s), {} failure(s)",
            drained.health_checks, reloads, drained.health_failures
        ),
    );
    // The real Windows path: notifications with content behind them. No fault
    // injection here, so a broken Changed/drain path cannot hide behind the
    // overflow branch. A forced polling run skips this native-only check.
    if cfg!(windows) {
        let forced_poll = std::env::var("HOTSPIKE_WATCH").as_deref() == Ok("poll");
        report.check(
            if forced_poll {
                "the polling watcher reports its mode"
            } else {
                "the native watch handles real changes"
            },
            if forced_poll {
                drained.watch_mode.starts_with("polling")
            } else {
                // A legitimate kernel overflow is fine here; the dedicated host
                // below covers the overflow accounting. This check is only that
                // the primary run saw real notifications, not a faulted stream.
                drained.watch_events > 0
            },
            format!(
                "{} event(s), {} overflow(s), mode {:?}, generation {}",
                drained.watch_events,
                drained.watch_overflows,
                drained.watch_mode,
                drained.generation
            ),
        );
    }

    // ----- a save that changes no content --------------------------------
    // Content hashes are the gate, not timestamps: an editor's save, a `touch`
    // or a formatter that changes nothing must not spend a build.
    {
        let before = client.status_json()?;
        worker.write(&worker.read()?)?;
        thread::sleep(Duration::from_millis(800));
        let after = client.status_json()?;
        report.check(
            "a content-identical save does not reload",
            after.generation == before.generation && after.reloads == before.reloads,
            format!(
                "generation {} -> {}, reloads {} -> {}",
                before.generation, after.generation, before.reloads, after.reloads
            ),
        );
        report.check(
            "the watcher skips the unchanged content explicitly",
            after.watch_skipped > before.watch_skipped,
            format!(
                "skipped {} -> {} after {} event(s)",
                before.watch_skipped, after.watch_skipped, after.watch_events
            ),
        );
    }

    // ----- a 20-edit burst ------------------------------------------------
    // The first edit starts a build; the other nineteen land while it runs.
    // A one-slot queue allows at most one follow-up build, and that build must
    // compile the last edit, never an intermediate one.
    {
        let before = client.status_json()?;
        let first = "v300";
        let last = "v319";
        worker.set_const("VERSION", first)?;
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(10) {
            if client
                .status_json()
                .map(|status| status.state == "building")
                .unwrap_or(false)
            {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        for step in 1..20 {
            worker.set_const("VERSION", &format!("v{}", 300 + step))?;
            thread::sleep(Duration::from_millis(5));
        }
        wait_generation(&client, before.generation + 1, RELOAD_TIMEOUT)?;
        let page = wait_page_version(&client, last, Duration::from_secs(60))?;
        // A native watcher can deliver a trailing event after the page already
        // shows the last edit; let that bounded follow-up build finish before
        // recording the generation later checks compare against.
        let after = wait_settled(&client, Duration::from_secs(60))?;
        report.check(
            "a 20-edit burst serves the last edit",
            page.version == last,
            format!("version {}", page.version),
        );
        report.check(
            "a 20-edit burst costs at most one queued build",
            after.generation >= before.generation + 1 && after.generation <= before.generation + 2,
            format!(
                "generation {} -> {} for 20 edits",
                before.generation, after.generation
            ),
        );
        let forced_poll = std::env::var("HOTSPIKE_WATCH").as_deref() == Ok("poll");
        report.check(
            if forced_poll {
                "the polling watcher bounded the burst"
            } else {
                "the watcher coalesced the burst"
            },
            if forced_poll {
                after.generation <= before.generation + 2
            } else {
                after.watch_coalesced > before.watch_coalesced
            },
            format!(
                "coalesced {} -> {}, generation {} -> {}",
                before.watch_coalesced, after.watch_coalesced, before.generation, after.generation
            ),
        );
        generation = after.generation;
        thread::sleep(QUIET);
    }

    // ----- template edit -------------------------------------------------
    let marker = format!("<!-- measure {} -->", unique_stamp());
    let template_elapsed = {
        view.write(&format!("{}{}", view.original, marker))?;
        wait_page_contains(&client, "/", &marker, Duration::from_secs(10))?
    };
    report.metric("ERB edit -> rendered page", fmt_ms(template_elapsed));
    report.check(
        "a template edit does not reload code",
        client.status()?.generation == generation,
        format!("generation {}", client.status()?.generation),
    );
    view.write(&view.original)?;

    // ----- in-flight request --------------------------------------------
    {
        let slow_client = client.clone();
        let slow = thread::spawn(move || slow_client.get_with("/slow", Duration::from_secs(40)));
        thread::sleep(Duration::from_millis(300));
        let version = format!("v{}", 200);
        let started = Instant::now();
        worker.set_const("VERSION", &version)?;
        wait_generation(&client, generation + 1, RELOAD_TIMEOUT)?;
        let elapsed = started.elapsed();

        // The /slow request started before the swap and still holds the old
        // generation through its response body. While it is in flight, the
        // journal must expose both generations and at least one pinned one.
        let pinned = client.status_json()?;
        report.check(
            "the journal sees the in-flight old generation",
            pinned.state == "serving"
                && pinned.live_generations >= 2
                && pinned.pinned_generations >= 1,
            format!(
                "generation {}, state {}, live {}, pinned {}",
                pinned.generation, pinned.state, pinned.live_generations, pinned.pinned_generations
            ),
        );

        let response = slow
            .join()
            .map_err(|_| "the /slow thread panicked".to_string())??;
        report.check(
            "an in-flight request finishes on the old generation",
            response.body.trim() == "slow v3",
            format!("body {:?}", response.body),
        );
        let drained = wait_live(&client, 1, Duration::from_secs(5))?;
        report.check(
            "the old generation drains after the in-flight request",
            drained.state == "serving"
                && drained.live_generations == 1
                && drained.pinned_generations == 0,
            format!(
                "state {}, live {}, pinned {}",
                drained.state, drained.live_generations, drained.pinned_generations
            ),
        );
        let page = wait_page_version(&client, &version, Duration::from_secs(10))?;
        report.metric("reload with an 8 s request in flight", fmt_s(elapsed));
        report.check(
            "the next request uses the new generation",
            page.version == version,
            format!("version {}", page.version),
        );
        current = page;
    }

    // ----- compile failure ----------------------------------------------
    {
        let broken = "\nfn measure_broken() -> i32 { \"not an integer\" }\n";
        let version_before = current.version.clone();
        worker.write(&format!("{}{}", worker.read()?, broken))?;
        let (elapsed, status) = wait_error(&client, "E0308", Duration::from_secs(90))
            .map_err(|error| format!("compile failure: {error}"))?;
        report.check(
            "a compile failure reports the type error",
            status.last_error.contains("mismatched types"),
            status
                .last_error
                .lines()
                .find(|line| line.contains("E0308"))
                .unwrap_or_default()
                .to_string(),
        );
        report.check(
            "text status does not append fields to last_error",
            !status.last_error.contains("\nstate:") && !status.last_error.contains("\nreloads:"),
            format!("last_error {:?}", status.last_error),
        );
        let failed_json = client.status_json()?;
        report.check(
            "the journal records the compile failure",
            failed_json.state == "failed"
                && failed_json.failures > 0
                && client
                    .status_json_body()
                    .map(|body| body.contains("mismatched types"))
                    .unwrap_or(false),
            format!(
                "generation {}, state {}, failures {}",
                failed_json.generation, failed_json.state, failed_json.failures
            ),
        );
        report.metric("source edit -> compiler error visible", fmt_s(elapsed));
        // A queued build of an earlier edit may have landed while this build
        // failed; that is supersession, not a failure. Recovery is judged by
        // the serving state, not a stale counter.
        let response = client.get("/")?;
        let page = page(&response.body)
            .ok_or_else(|| format!("could not parse the page body: {:?}", response.body))?;
        report.check(
            "a compile failure keeps serving",
            page.version == version_before,
            format!("version {}", page.version),
        );
        let staged = staged(&root);
        report.check(
            "a compile failure stages no library",
            staged.names.len() == 1,
            format!("{} file(s)", staged.names.len()),
        );
        worker.replace(broken, "")?;
        let started = Instant::now();
        let (recovered, recovered_json) = wait_serving(&client, &version_before, RELOAD_TIMEOUT)?;
        report.metric(
            "compile failure -> recovered generation",
            fmt_s(started.elapsed()),
        );
        report.check(
            "the journal returns to serving after compile recovery",
            recovered_json.state == "serving" && recovered_json.last_error.is_none(),
            format!(
                "generation {}, state {}, last_error {:?}",
                recovered_json.generation, recovered_json.state, recovered_json.last_error
            ),
        );
        report.check(
            "a compile failure recovers to the same version",
            recovered.version == version_before,
            format!("version {}", recovered.version),
        );
        current = recovered;
    }

    // ----- failed migration ---------------------------------------------
    {
        let version_before = current.version.clone();
        worker.replace(EMPTY_MIGRATIONS, BAD_MIGRATIONS)?;
        let (elapsed, status) = wait_error(&client, "has no such column", Duration::from_secs(90))
            .map_err(|error| format!("failed migration: {error}"))?;
        report.metric("source edit -> failed migration reported", fmt_s(elapsed));
        report.check(
            "a failed migration names the column",
            status.last_error.contains("missing_column"),
            status.last_error.clone(),
        );
        let response = client.get("/")?;
        let page = page(&response.body)
            .ok_or_else(|| format!("could not parse the page body: {:?}", response.body))?;
        report.check(
            "a failed migration keeps serving",
            page.version == version_before && page.db > current.db,
            format!("version {} db {}", page.version, page.db),
        );
        let staged = staged(&root);
        report.check(
            "a failed migration leaves no staged library",
            staged.names.len() == 1,
            format!("{} file(s)", staged.names.len()),
        );

        worker.replace(BAD_MIGRATIONS, EMPTY_MIGRATIONS)?;
        let started = Instant::now();
        let (recovered, recovered_json) = wait_serving(&client, &version_before, RELOAD_TIMEOUT)?;
        report.metric(
            "failed migration -> recovered generation",
            fmt_s(started.elapsed()),
        );
        report.check(
            "a failed migration recovers to the same version and clears the error",
            recovered.version == version_before
                && recovered_json.state == "serving"
                && recovered_json.last_error.is_none(),
            format!(
                "version {}, state {}, last_error {:?}",
                recovered.version, recovered_json.state, recovered_json.last_error
            ),
        );
        current = recovered;
    }

    // ----- ABI mismatch ---------------------------------------------------
    {
        let version_before = current.version.clone();
        worker.replace(GOOD_ABI, BAD_ABI)?;
        let (elapsed, status) = wait_error(&client, "ABI mismatch", Duration::from_secs(90))
            .map_err(|error| format!("ABI refusal: {error}"))?;
        report.metric("source edit -> ABI refusal", fmt_s(elapsed));
        report.check(
            "an ABI mismatch reports both fingerprints",
            status.last_error.matches("0x").count() >= 2,
            status.last_error.clone(),
        );
        let response = client.get("/")?;
        let page = page(&response.body)
            .ok_or_else(|| format!("could not parse the page body: {:?}", response.body))?;
        report.check(
            "an ABI mismatch keeps serving",
            page.version == version_before,
            format!("version {}", page.version),
        );
        worker.replace(BAD_ABI, GOOD_ABI)?;
        let started = Instant::now();
        let (recovered, recovered_json) = wait_serving(&client, &version_before, RELOAD_TIMEOUT)?;
        report.metric(
            "ABI refusal -> recovered generation",
            fmt_s(started.elapsed()),
        );
        generation = recovered_json.generation;
        report.check(
            "an ABI refusal recovers to the same version and clears the error",
            recovered.version == version_before
                && recovered_json.state == "serving"
                && recovered_json.last_error.is_none(),
            format!(
                "version {}, state {}, last_error {:?}",
                recovered.version, recovered_json.state, recovered_json.last_error
            ),
        );
        current = recovered;
    }

    // ----- worker panic ---------------------------------------------------
    {
        let response = client.get("/boom")?;
        report.check(
            "a worker panic is caught inside the worker",
            response.status == 200
                && response
                    .body
                    .contains("worker panic caught inside the worker"),
            format!("status {} body {:?}", response.status, response.body),
        );
        let after = client.get("/")?;
        report.check(
            "the host still serves after a worker panic",
            after.status == 200,
            format!("status {}", after.status),
        );
        let after_page = page(&after.body)
            .ok_or_else(|| format!("could not parse the page body: {:?}", after.body))?;
        report.check(
            "a worker panic does not change the generation's version",
            after_page.version == current.version,
            format!("version {}", after_page.version),
        );
        current = after_page;
    }

    // ----- continuous load across a swap ---------------------------------
    {
        let stop = Arc::new(AtomicBool::new(false));
        let stats = Arc::new(Mutex::new(LoadStats::default()));
        let mut loaders = Vec::new();
        for _ in 0..3 {
            let client = client.clone();
            let stop = stop.clone();
            let stats = stats.clone();
            loaders.push(thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let started = Instant::now();
                    match client.get("/") {
                        Ok(response) => {
                            let mut stats = stats.lock().unwrap();
                            stats.requests += 1;
                            stats.latencies.push(started.elapsed());
                            if response.status == 200 {
                                stats.ok += 1;
                            } else {
                                stats.bad_status += 1;
                            }
                            match page(&response.body) {
                                Some(page) => {
                                    stats.versions.insert(page.version);
                                }
                                None => stats.unparsable += 1,
                            }
                        }
                        Err(_) => stats.lock().unwrap().errors += 1,
                    }
                    thread::sleep(Duration::from_millis(25));
                }
            }));
        }
        thread::sleep(Duration::from_millis(500));
        let version = format!("v{}", 400);
        let old_version = current.version.clone();
        let started = Instant::now();
        worker.set_const("VERSION", &version)?;
        wait_generation(&client, generation + 1, RELOAD_TIMEOUT)?;
        let elapsed = started.elapsed();
        thread::sleep(Duration::from_millis(500));
        stop.store(true, Ordering::Relaxed);
        for loader in loaders {
            let _ = loader.join();
        }
        let stats = stats.lock().unwrap().clone();
        report.metric("reload under load (3 clients)", fmt_s(elapsed));
        report.metric(
            "requests during that reload",
            format!("{} ({} ok)", stats.requests, stats.ok),
        );
        report.metric(
            "GET / p95 / p99 during that reload",
            format!(
                "{} / {} ({} samples)",
                fmt_ms(pct(stats.latencies.clone(), 0.95)),
                fmt_ms(pct(stats.latencies.clone(), 0.99)),
                stats.latencies.len()
            ),
        );
        report.check(
            "no request failed during the swap",
            stats.errors == 0 && stats.bad_status == 0,
            format!(
                "{} transport error(s), {} non-200 of {}",
                stats.errors, stats.bad_status, stats.requests
            ),
        );
        report.check(
            "every response came from a loaded generation",
            stats.unparsable == 0,
            format!("{} unparsable", stats.unparsable),
        );
        report.check(
            "only the old and the new version answered",
            stats
                .versions
                .iter()
                .all(|seen| seen == &old_version || seen == &version),
            format!("{:?}", stats.versions),
        );
        generation += 1;
        current = wait_page_version(&client, &version, Duration::from_secs(10))?;
    }

    // ----- manifest guard -------------------------------------------------
    // Last, because this guard is sticky by design: a changed manifest needs a
    // process restart, so no later scenario may expect another generation.
    {
        let generation_before = generation;
        let page_before = current.version.clone();
        manifest.write(&format!("{}# measure guard\n", manifest.original))?;
        let (elapsed, status) = wait_error(&client, "restart the host", Duration::from_secs(20))
            .map_err(|error| format!("manifest guard: {error}"))?;
        report.metric("manifest edit -> restart required", fmt_s(elapsed));
        report.check(
            "a manifest edit changes no generation",
            client.status()?.generation == generation_before,
            format!("generation {}", client.status()?.generation),
        );
        let response = client.get("/")?;
        let served = page(&response.body)
            .ok_or_else(|| format!("could not parse the page body: {:?}", response.body))?;
        report.check(
            "a manifest edit keeps serving the old generation",
            served.version == page_before,
            format!("version {}", served.version),
        );
        report.check(
            "a manifest edit tells the developer to restart",
            status.last_error.contains("restart the host"),
            status.last_error.clone(),
        );
        current = served;
    }

    // ----- final state ----------------------------------------------------
    thread::sleep(QUIET);
    let staged = staged(&root);
    report.metric(
        "worker libraries on disk at rest",
        format!("{}, {}", staged.names.len(), fmt_bytes(staged.bytes)),
    );
    report.check(
        "one worker library remains at rest",
        staged.names.len() == 1,
        format!("{} file(s)", staged.names.len()),
    );
    if let Some(rss) = rss_bytes(host.pid()) {
        report.metric("host RSS at end", fmt_bytes(rss));
    }
    report.check(
        "the host process stayed alive",
        host.alive(),
        format!("pid {}", host.pid()),
    );
    // Panic locations print with the platform separator (`host\\src` on
    // Windows), so normalize before deciding whose panic it was.
    let host_log = host.log_text().replace('\\', "/");
    let mut watcher_builds = build_times(&host_log);
    if !watcher_builds.is_empty() {
        watcher_builds.sort_unstable();
        report.metric(
            format!(
                "worker build inside the watcher (median of {} successful)",
                watcher_builds.len()
            ),
            format!("{} ms", watcher_builds[watcher_builds.len() / 2]),
        );
        report.metric(
            "worker build p95 / max",
            format!(
                "{} / {} ms",
                pct_u128(&watcher_builds, 0.95),
                watcher_builds[watcher_builds.len() - 1]
            ),
        );
    }
    for (label, prefix) in [
        ("stage", "worker stage "),
        ("library load", "worker library "),
        ("total load", "worker load "),
    ] {
        let mut times: Vec<u128> = host_log
            .lines()
            .filter_map(|line| {
                let rest = line.strip_prefix(prefix)?;
                rest.strip_suffix(" ms")?.parse().ok()
            })
            .collect();
        if !times.is_empty() {
            times.sort_unstable();
            report.metric(
                format!("{label} p50 / p95 ({} samples)", times.len()),
                format!("{} / {} ms", pct_u128(&times, 0.50), pct_u128(&times, 0.95)),
            );
        }
    }
    let host_panic = host_log
        .lines()
        .any(|line| line.contains("panicked at") && line.contains("host/src"));
    report.check(
        "the host log has no host-side panic",
        !host_panic,
        if host_panic {
            "found a panic in host/src".to_string()
        } else {
            "worker panics are the only ones".to_string()
        },
    );

    // RSS is the second, probe-independent leak proof: a generation dyld or
    // dlclose kept mapped adds roughly one image of resident memory. The first
    // reloads fault the image in and grow the working set once (observed: flat,
    // one step at reload 5, then flat), so only the last five are steady state.
    // A leak keeps adding about one image per reload and cannot plateau.
    let samples: Vec<u64> = reload_rss.iter().flatten().copied().collect();
    let steady = samples.len().saturating_sub(5);
    let baseline = samples.get(steady).copied();
    let last = samples.last().copied();
    let growth = baseline
        .zip(last)
        .map(|(baseline, last)| last.saturating_sub(baseline))
        .unwrap_or(0);
    // Total growth is bounded by one image: a one-time warm-up step is allowed,
    // a leak that keeps adding images is not. The last-five bound above keeps a
    // small leak from hiding inside that one-image allowance.
    let total_growth = startup_rss
        .zip(last)
        .map(|(startup, last)| last.saturating_sub(startup))
        .unwrap_or(0);
    let half_image = staged.bytes / 2;
    let enough_rss_samples = samples.len() >= 10;
    let leak_policy = matches!(std::env::consts::OS, "linux" | "macos") && allow_unload_leak;
    let slope_ok = if leak_policy {
        true
    } else {
        enough_rss_samples && growth <= half_image && total_growth <= staged.bytes
    };
    report.metric(
        "reload RSS samples",
        samples
            .iter()
            .map(|bytes| fmt_bytes(*bytes))
            .collect::<Vec<_>>()
            .join(" -> "),
    );
    if enough_rss_samples {
        report.check(
            "host RSS stays flat across the clean reloads",
            slope_ok,
            format!(
                "+{} across the last five reloads (half an image is {}), +{} total (one image is {})",
                fmt_bytes(growth),
                fmt_bytes(half_image),
                fmt_bytes(total_growth),
                fmt_bytes(staged.bytes)
            ),
        );
    } else {
        report.metric(
            "host RSS check",
            format!(
                "skipped: {} samples, at least 10 are needed for a last-five slope",
                samples.len()
            ),
        );
    }

    // The unload probe fails closed on Linux and macOS: a missing or empty
    // probe is no evidence, and those are the platforms where deleting a
    // mapped library is legal and therefore proves nothing. Windows keeps the
    // staged-file proof even if PowerShell cannot list modules.
    let current_library = match staged.names.as_slice() {
        [only] => Some(only.clone()),
        _ => None,
    };
    match mapped_staged(&root, host.pid()) {
        Some(paths) => {
            let sees_current = current_library
                .as_ref()
                .map(|name| paths.iter().any(|path| path == name))
                .unwrap_or(false);
            report.check(
                "the unload probe sees the current generation",
                sees_current,
                format!(
                    "current {:?}, {} image(s): {:?}",
                    current_library,
                    paths.len(),
                    paths
                ),
            );
            if cfg!(target_os = "macos") {
                let leaked = paths.len() > 1;
                report.check(
                    "macOS did not keep an old generation mapped",
                    !leaked || allow_unload_leak,
                    if leaked {
                        format!(
                            "dyld kept {} images; {} records the TLS policy run",
                            paths.len(),
                            if allow_unload_leak {
                                "--allow-unload-leak"
                            } else {
                                "pass --allow-unload-leak to"
                            }
                        )
                    } else {
                        "one image".to_string()
                    },
                );
                report.metric(
                    "macOS unload",
                    format!(
                        "dyld kept {} image(s) including the current one",
                        paths.len()
                    ),
                );
            } else if cfg!(target_os = "linux") {
                let leaked = paths.len() > 1;
                report.check(
                    "the old generation left the address space",
                    !leaked || allow_unload_leak,
                    if leaked {
                        format!(
                            "glibc kept {} mapping(s) of target/hot; {} records the TLS policy run",
                            paths.len(),
                            if allow_unload_leak {
                                "--allow-unload-leak"
                            } else {
                                "pass --allow-unload-leak to"
                            }
                        )
                    } else {
                        format!("{} mapping(s) of target/hot", paths.len())
                    },
                );
                report.metric(
                    "Linux unload",
                    format!(
                        "glibc kept {} image(s) including the current one",
                        paths.len()
                    ),
                );
            } else {
                report.check(
                    "the old generation left the address space",
                    paths.len() == 1,
                    format!("{} mapping(s) of target/hot: {:?}", paths.len(), paths),
                );
            }
        }
        None if cfg!(target_os = "linux") => report.check(
            "the Linux unload probe ran",
            false,
            "/proc/<pid>/maps was unreadable; the gate cannot pass without it".to_string(),
        ),
        None if cfg!(target_os = "macos") => report.check(
            "the macOS unload probe ran",
            false,
            "lsof produced no result; the gate cannot pass without it".to_string(),
        ),
        None => report.metric(
            "address-space unload check",
            "module list unavailable; Windows still proves unload by deleting the mapped DLL"
                .to_string(),
        ),
    }

    let db_probe = client.get("/db")?;
    report.check(
        "/db still reads one row at the end",
        db_probe.body.contains("\"count\":"),
        db_probe.body.trim().to_string(),
    );

    // Stop the main host: the remaining scenarios own the listener and staging.
    drop(host);
    thread::sleep(Duration::from_millis(300));

    // ----- canary: two clients, promote, rollback -------------------------
    // One client opts in with the header, one never does. The candidate must
    // stay off the default path until promotion, promotion must not restart
    // the host, and rollback must leave the promoted primary serving. The two
    // cookies also prove the canary path carries its own session.
    {
        clean_staging(&root)?;
        let port = free_port()?;
        let canary_host =
            HostProcess::start_with(&root, port, &[("HOTSPIKE_CANARY", "1")], "host-canary")?;
        let primary = Client::new(port);
        let candidate = Client::new(port);
        wait_ready(&primary, HOST_READY_TIMEOUT)
            .map_err(|error| format!("canary host did not become ready: {error}"))?;
        let baseline = page(&primary.get("/")?.body)
            .ok_or_else(|| "canary baseline page did not parse".to_string())?
            .version;
        let _ = primary.get("/")?;

        worker.set_const("VERSION", "vC1")?;
        let ready = wait_canary(&primary, true, Duration::from_secs(60))?;
        let canary_page = page(
            &candidate
                .get_with_header("/", "X-Hotspike-Canary", "1")?
                .body,
        )
        .ok_or_else(|| "canary page did not parse".to_string())?;
        let default_page = page(&primary.get("/")?.body)
            .ok_or_else(|| "canary default page did not parse".to_string())?;
        report.check(
            "the canary serves only opted-in traffic",
            ready.canary_mode
                && ready.canary_ready
                && canary_page.version == "vC1"
                && default_page.version == baseline,
            format!(
                "canary {:?}, default {:?}, baseline {:?}",
                canary_page.version, default_page.version, baseline
            ),
        );
        report.check(
            "the canary client has its own session",
            canary_page.session == 1 && default_page.session > 1,
            format!(
                "canary session {}, default session {}",
                canary_page.session, default_page.session
            ),
        );

        let generation_before = ready.generation;
        let promoted = primary.post("/__hot/canary/promote")?;
        let after_promote = wait_canary(&primary, false, Duration::from_secs(30))?;
        let promoted_page = page(&primary.get("/")?.body)
            .ok_or_else(|| "promoted page did not parse".to_string())?;
        report.check(
            "promotion changes the default without a restart",
            promoted.status == 200
                && promoted_page.version == "vC1"
                && after_promote.generation > generation_before,
            format!(
                "HTTP {}, page {}, generation {}",
                promoted.status, promoted_page.version, after_promote.generation
            ),
        );

        worker.set_const("VERSION", "vC2")?;
        let second = wait_canary(&primary, true, Duration::from_secs(60))?;
        let candidate2 = page(
            &candidate
                .get_with_header("/", "X-Hotspike-Canary", "1")?
                .body,
        )
        .ok_or_else(|| "second canary page did not parse".to_string())?;
        let still_primary = page(&primary.get("/")?.body)
            .ok_or_else(|| "primary page did not parse".to_string())?;
        report.check(
            "the second candidate serves only the canary header",
            second.canary_ready && candidate2.version == "vC2" && still_primary.version == "vC1",
            format!(
                "canary {:?}, default {:?}",
                candidate2.version, still_primary.version
            ),
        );

        let rolled = primary.post("/__hot/canary/rollback")?;
        let after_rollback = wait_canary(&primary, false, Duration::from_secs(30))?;
        let default_after = page(&primary.get("/")?.body)
            .ok_or_else(|| "page after rollback did not parse".to_string())?;
        let header_after = page(
            &candidate
                .get_with_header("/", "X-Hotspike-Canary", "1")?
                .body,
        )
        .ok_or_else(|| "canary page after rollback did not parse".to_string())?;
        report.check(
            "rollback drops the candidate and keeps the primary",
            rolled.status == 200
                && !after_rollback.canary_ready
                && default_after.version == "vC1"
                && header_after.version == "vC1",
            format!(
                "HTTP {}, ready {}, default {:?}, header {:?}",
                rolled.status,
                after_rollback.canary_ready,
                default_after.version,
                header_after.version
            ),
        );
        let drained = wait_live(&primary, 1, Duration::from_secs(10))?;
        report.check(
            "the canary path returns to one live generation",
            drained.live_generations == 1 && drained.pinned_generations == 0,
            format!(
                "live {}, pinned {}",
                drained.live_generations, drained.pinned_generations
            ),
        );
        drop(canary_host);
        clean_staging(&root)?;
    }

    // ----- a failed promotion probe keeps the candidate ------------------
    // The candidate is healthy when offered, then a test hook forces the
    // promotion-time probe to fail. Promotion must 503, keep the candidate,
    // leave the primary serving, and record the reason.
    {
        clean_staging(&root)?;
        let port = free_port()?;
        let probe_host = HostProcess::start_with(
            &root,
            port,
            &[
                ("HOTSPIKE_CANARY", "1"),
                ("HOTSPIKE_TEST_HOOKS", "1"),
                ("HOTSPIKE_WATCH", "poll"),
            ],
            "host-promote-health",
        )?;
        let client = Client::new(port);
        wait_ready(&client, HOST_READY_TIMEOUT)
            .map_err(|error| format!("promotion probe host did not become ready: {error}"))?;
        let baseline = page(&client.get("/")?.body)
            .ok_or_else(|| "promotion baseline did not parse".to_string())?
            .version;
        let before = client.status_json()?;
        worker.set_const("VERSION", "vCP")?;
        wait_canary(&client, true, Duration::from_secs(60))?;
        let armed = client.post("/__hot/__test/health-fail")?;
        let rejected = client.post("/__hot/canary/promote")?;
        let after = client.status_json()?;
        let candidate = page(&client.get_with_header("/", "X-Hotspike-Canary", "1")?.body)
            .ok_or_else(|| "candidate page after refusal did not parse".to_string())?;
        let primary = page(&client.get("/")?.body)
            .ok_or_else(|| "primary page after refusal did not parse".to_string())?;
        report.check(
            "a failed promotion probe keeps the candidate",
            armed.status == 200
                && rejected.status == 503
                && after.canary_ready
                && after.generation == before.generation
                && after.health_failures > before.health_failures
                && after
                    .last_error
                    .as_deref()
                    .unwrap_or("")
                    .contains("test hook"),
            format!(
                "HTTP {}, ready {}, generation {} -> {}, failures {} -> {}, error {:?}",
                rejected.status,
                after.canary_ready,
                before.generation,
                after.generation,
                before.health_failures,
                after.health_failures,
                after.last_error
            ),
        );
        report.check(
            "a failed promotion leaves the primary and candidate serving",
            primary.version == baseline && candidate.version == "vCP",
            format!(
                "primary {:?} (baseline {:?}), candidate {:?}",
                primary.version, baseline, candidate.version
            ),
        );
        let _ = client.post("/__hot/canary/rollback")?;
        drop(probe_host);
        clean_staging(&root)?;
    }

    // ----- a bad canary is never offered --------------------------------
    // The candidate loads and fails its health probe. It must be quarantined
    // before `canary_ready`, so no opted-in client can reach it and the primary
    // keeps serving.
    {
        clean_staging(&root)?;
        let port = free_port()?;
        let bad_canary = HostProcess::start_with(
            &root,
            port,
            &[
                ("HOTSPIKE_CANARY", "1"),
                ("HOTSPIKE_HEALTH_PATH", "/__measure_missing"),
                ("HOTSPIKE_WATCH", "poll"),
            ],
            "host-canary-quarantine",
        )?;
        let client = Client::new(port);
        wait_ready(&client, HOST_READY_TIMEOUT)
            .map_err(|error| format!("canary quarantine host did not become ready: {error}"))?;
        let baseline = page(&client.get("/")?.body)
            .ok_or_else(|| "canary quarantine baseline did not parse".to_string())?
            .version;
        let before = client.status_json()?;
        worker.set_const("VERSION", "vCQ")?;
        let started = Instant::now();
        let mut quarantined = None;
        while started.elapsed() < Duration::from_secs(60) {
            if let Ok(status) = client.status_json() {
                if status.state == "quarantined" {
                    quarantined = Some(status);
                    break;
                }
            }
            thread::sleep(Duration::from_millis(50));
        }
        let status = quarantined.ok_or_else(|| {
            format!(
                "the canary was not quarantined; status: {:?}",
                client
                    .status_json()
                    .map(|s| (s.state, s.canary_ready, s.last_error))
            )
        })?;
        let page_now = page(&client.get("/")?.body)
            .ok_or_else(|| "page after canary quarantine did not parse".to_string())?;
        report.check(
            "a quarantined canary is never offered",
            !status.canary_ready
                && status.health_failures > 0
                && status
                    .last_error
                    .as_deref()
                    .unwrap_or("")
                    .contains("__measure_missing"),
            format!(
                "ready {}, failures {}, error {:?}",
                status.canary_ready, status.health_failures, status.last_error
            ),
        );
        let now = client.status_json()?;
        let staged_after = self::staged(&root);
        report.check(
            "a quarantined canary leaves the primary serving and no leak",
            status.generation == before.generation
                && page_now.version == baseline
                && now.live_generations == 1
                && now.pinned_generations == 0
                && staged_after.names.len() == 1,
            format!(
                "generation {} -> {}, page {:?} (baseline {:?}), live {}, pinned {}, {} file(s)",
                before.generation,
                status.generation,
                page_now.version,
                baseline,
                now.live_generations,
                now.pinned_generations,
                staged_after.names.len()
            ),
        );
        drop(bad_canary);
        clean_staging(&root)?;
    }

    // ----- destructive migrations are fenced -----------------------------
    // The pending migration creates and drops a scratch table. Without the
    // opt-in the host must refuse it before touching the database and keep the
    // old generation; with the opt-in it must apply it and serve normally.
    {
        clean_staging(&root)?;
        let port = free_port()?;
        let fence_host =
            HostProcess::start_with(&root, port, &[("HOTSPIKE_CANARY", "1")], "host-fence")?;
        let fence_client = Client::new(port);
        wait_ready(&fence_client, HOST_READY_TIMEOUT)
            .map_err(|error| format!("fence host did not become ready: {error}"))?;
        let baseline = page(&fence_client.get("/")?.body)
            .ok_or_else(|| "fence baseline page did not parse".to_string())?
            .version;
        let before = fence_client.status_json()?;
        worker.replace(EMPTY_MIGRATIONS, DESTRUCTIVE_MIGRATIONS)?;
        let started = Instant::now();
        let mut refused = None;
        while started.elapsed() < Duration::from_secs(60) {
            if let Ok(status) = fence_client.status_json() {
                if status.state == "failed"
                    && status
                        .last_error
                        .as_deref()
                        .unwrap_or("")
                        .contains("destructive")
                {
                    refused = Some(status);
                    break;
                }
            }
            thread::sleep(Duration::from_millis(50));
        }
        let refused = refused.ok_or_else(|| {
            format!(
                "destructive migration was not refused; last status: {:?}",
                fence_client.status_json().map(|s| s.last_error)
            )
        })?;
        let error = refused.last_error.clone().unwrap_or_default();
        report.check(
            "a pending destructive migration is refused before it runs",
            error.contains("20261207000011")
                && error.contains("drop_table(measure_scratch)")
                && error.contains("HOTSPIKE_ALLOW_DESTRUCTIVE_MIGRATIONS=1")
                && !refused.canary_ready,
            error.clone(),
        );
        let page_now = page(&fence_client.get("/")?.body)
            .ok_or_else(|| "page after refusal did not parse".to_string())?;
        report.check(
            "the refused migration leaves the old generation serving",
            refused.generation == before.generation
                && page_now.version == baseline
                && refused.state == "failed",
            format!(
                "generation {} -> {}, page {:?} (baseline {:?}), state {:?}",
                before.generation, refused.generation, page_now.version, baseline, refused.state
            ),
        );
        drop(fence_host);

        clean_staging(&root)?;
        let port = free_port()?;
        let allowed = HostProcess::start_with(
            &root,
            port,
            &[("HOTSPIKE_ALLOW_DESTRUCTIVE_MIGRATIONS", "1")],
            "host-fence-allowed",
        )?;
        let allowed_client = Client::new(port);
        wait_ready(&allowed_client, HOST_READY_TIMEOUT)
            .map_err(|error| format!("opt-in host did not become ready: {error}"))?;
        let allowed_status = allowed_client.status_json()?;
        let allowed_page = page(&allowed_client.get("/")?.body)
            .ok_or_else(|| "opt-in page did not parse".to_string())?;
        let allowed_ledger = allowed_client.get("/__hot/migrations")?.body;
        report.check(
            "the explicit opt-in applies the destructive migration",
            allowed_status.state == "serving"
                && allowed_status.migrations_applied >= 1
                && allowed_page.version == baseline
                && allowed_ledger.contains("20261207000011")
                && allowed_ledger.contains("measure_destructive"),
            format!(
                "state {:?}, {} migration(s), page {:?}, ledger {:?}",
                allowed_status.state,
                allowed_status.migrations_applied,
                allowed_page.version,
                allowed_ledger
            ),
        );
        drop(allowed);
        clean_staging(&root)?;
        worker.replace(DESTRUCTIVE_MIGRATIONS, EMPTY_MIGRATIONS)?;
    }

    // ----- a hand-started host selects the linker itself ------------------
    // Every other host here inherits the harness's exported linker. Start one
    // with the variable removed, as `cargo run -p host` would, and require the
    // host's own choice, a served reload, and a build in the rust-lld time
    // band: deleting `linker.apply` would leave the label right but every build
    // would silently fall back to GNU ld.
    #[cfg(all(windows, target_env = "gnu"))]
    {
        clean_staging(&root)?;
        let port = free_port()?;
        let hand_started = HostProcess::start_without(
            &root,
            port,
            &[shared::linker::WORKER_LINKER_ENV],
            "host-auto-linker",
        )?;
        let hand_client = Client::new(port);
        let status = wait_ready(&hand_client, HOST_READY_TIMEOUT)
            .and_then(|_| hand_client.status_json())
            .map_err(|error| format!("hand-started host: {error}"))?;
        let expected = shared::linker::toolchain_worker_linker();
        report.check(
            "a hand-started host selects the worker linker itself",
            status.worker_linker == expected.label(),
            format!(
                "reported {:?}, expected {:?}",
                status.worker_linker,
                expected.label()
            ),
        );
        worker.set_const("VERSION", "v950")?;
        let page = wait_page_version(&hand_client, "v950", Duration::from_secs(60))
            .map_err(|error| format!("hand-started reload: {error}"))?;
        report.check(
            "the hand-started host serves a reload",
            page.version == "v950",
            format!("version {}", page.version),
        );
        // The host prints the linker it put on the cargo command. This is
        // structural, not a timing threshold: deleting `linker.apply` changes
        // the last line to "system default" even though the status label is
        // still rust-lld.
        let applied = hand_started
            .log_text()
            .lines()
            .filter(|line| line.starts_with("worker build linker "))
            .last()
            .map(str::to_string);
        let lld_expected = expected.name() == "rust-lld";
        report.check(
            "the hand-started host applies the linker to the cargo command",
            applied
                .as_deref()
                .map(|line| {
                    if lld_expected {
                        line.contains("rust-lld")
                    } else {
                        line.ends_with("system default")
                    }
                })
                .unwrap_or(false),
            format!(
                "last applied line {:?}, expected {}",
                applied,
                expected.name()
            ),
        );
        drop(hand_started);
        clean_staging(&root)?;
    }

    // ----- an edit during startup ----------------------------------------
    // The host captures the source before its first build. An edit made while
    // that build is running must converge without a second save, on the polling
    // path as well as the native one (a metadata-only baseline would hide it).
    {
        clean_staging(&root)?;
        let port = free_port()?;
        let startup = HostProcess::start_with(
            &root,
            port,
            &[
                ("HOTSPIKE_WATCH", "poll"),
                ("HOTSPIKE_STARTUP_HOLD_MS", "1500"),
            ],
            "host-startup",
        )?;
        // Wait for the post-build hold banner, so the edit is guaranteed to
        // land after the pre-build scan and before the watcher's first
        // snapshot: exactly the gap a metadata-only baseline would miss.
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(60)
            && !startup.log_text().contains("startup hold")
        {
            thread::sleep(Duration::from_millis(5));
        }
        worker.set_const("VERSION", "v600")?;
        let startup_client = Client::new(port);
        wait_ready(&startup_client, HOST_READY_TIMEOUT)?;
        let page = wait_page_version(&startup_client, "v600", Duration::from_secs(60))
            .map_err(|error| format!("startup edit convergence: {error}"))?;
        report.check(
            "an edit during startup converges without another save",
            page.version == "v600",
            format!("version {}", page.version),
        );
        drop(startup);
    }

    // ----- drain bound ---------------------------------------------------
    // A request that outlives the bound must not pin the old image forever:
    // the watchdog warns and then exits 75 so the supervisor restarts the host.
    {
        clean_staging(&root)?;
        let port = free_port()?;
        let in_flight = root.join("target/measure/in-flight-drain.txt");
        let _ = fs::remove_file(&in_flight);
        let in_flight_env = in_flight.to_string_lossy().into_owned();
        let mut drain = HostProcess::start_with(
            &root,
            port,
            &[
                ("HOTSPIKE_WATCH", "poll"),
                ("HOTSPIKE_DRAIN_WARN_MS", "300"),
                ("HOTSPIKE_DRAIN_KILL_MS", "1500"),
                ("HOTSPIKE_TEST_IN_FLIGHT_FILE", in_flight_env.as_str()),
            ],
            "host-drain",
        )?;
        let drain_client = Client::new(port);
        wait_ready(&drain_client, HOST_READY_TIMEOUT)?;
        let slow_client = drain_client.clone();
        let slow = thread::spawn(move || slow_client.get_with("/slow", Duration::from_secs(30)));
        // Do not race the edit against the request on a loaded machine: wait
        // until the host reports that the worker handler is running, so /slow
        // pins the generation that is being replaced. Iron writes a request's
        // log lines only at completion, so the old "Started GET" wait would
        // outlast the 8 s handler and never see a pinned generation.
        if !wait_worker_in_flight(&in_flight, Duration::from_secs(10)) {
            return Err(
                "the /slow request did not reach the host before the drain edit".to_string(),
            );
        }
        worker.set_const("VERSION", "v700")?;
        wait_generation(&drain_client, 2, RELOAD_TIMEOUT)?;
        let code = drain.wait_exit(Duration::from_secs(15));
        let log = drain.log_text();
        report.check(
            "a request pinned past the bound exits 75",
            code == Some(75) && log.contains("still pinned"),
            format!(
                "exit {:?}, log tail {:?}",
                code,
                log.lines().last().unwrap_or("")
            ),
        );
        let _ = slow.join();
    }

    // ----- pre-promotion health gate and quarantine -----------------------
    // A separate host, because the gate must reject a generation that loads
    // and answers the listener but fails its configured read-only route.
    {
        clean_staging(&root)?;
        let port = free_port()?;
        let bad_host = HostProcess::start_with(
            &root,
            port,
            &[
                ("HOTSPIKE_HEALTH_PATH", "/__measure_missing"),
                // Also exercises the polling fallback end to end.
                ("HOTSPIKE_WATCH", "poll"),
            ],
            "host-quarantine",
        )?;
        let bad = Client::new(port);
        wait_ready(&bad, HOST_READY_TIMEOUT)?;
        let before = bad.status_json()?;
        let before_page = page(&bad.get("/")?.body)
            .ok_or_else(|| "could not parse the quarantine host's page".to_string())?;

        worker.set_const("VERSION", "v500")?;
        let (_, error_status) = wait_error(&bad, "/__measure_missing", Duration::from_secs(90))
            .map_err(|error| format!("health quarantine: {error}"))?;
        let status = bad.status_json()?;
        report.check(
            "the quarantine host exercises the polling fallback",
            status.watch_mode.starts_with("polling"),
            format!("watch mode {:?}", status.watch_mode),
        );
        report.check(
            "a failed health probe quarantines the generation",
            status.state == "quarantined"
                && status.generation == before.generation
                && status.health_checks == 1
                && status.health_failures == 1,
            format!(
                "state {}, generation {} (expected {}), {} check(s), {} failure(s)",
                status.state,
                status.generation,
                before.generation,
                status.health_checks,
                status.health_failures
            ),
        );
        report.check(
            "the quarantine names the failing route",
            error_status
                .last_error
                .contains("pre-promotion health check failed")
                && error_status.last_error.contains("/__measure_missing"),
            error_status
                .last_error
                .lines()
                .next()
                .unwrap_or_default()
                .to_string(),
        );

        let response = bad.get("/")?;
        let served = page(&response.body).ok_or_else(|| {
            "could not parse the quarantine host's page after the gate".to_string()
        })?;
        report.check(
            "a quarantined generation keeps the old page serving",
            served.version == before_page.version,
            format!(
                "version {} (expected {})",
                served.version, before_page.version
            ),
        );
        let staged_after = crate::staged(&root);
        report.check(
            "a quarantined generation leaves no staged library",
            staged_after.names.len() == 1,
            format!("{} file(s)", staged_after.names.len()),
        );
        report.metric(
            "pre-promotion health probe",
            format!(
                "{} check(s), {} failure(s); state {}",
                status.health_checks, status.health_failures, status.state
            ),
        );

        drop(bad_host);
    }

    // ----- injected overflow --------------------------------------------
    // Dedicated host: report every notification as a lost buffer and require
    // the rescan/counter path to produce a real reload. The primary run above
    // deliberately uses the normal Changed path instead.
    #[cfg(windows)]
    {
        clean_staging(&root)?;
        let port = free_port()?;
        let overflow_host = HostProcess::start_with(
            &root,
            port,
            &[
                ("HOTSPIKE_WATCH", "native"),
                ("HOTSPIKE_WATCH_FAULT", "overflow"),
            ],
            "host-overflow",
        )?;
        let overflow_client = Client::new(port);
        wait_ready(&overflow_client, HOST_READY_TIMEOUT)?;
        let warm = overflow_client.get("/")?;
        page(&warm.body).ok_or_else(|| "could not parse the overflow host's page".to_string())?;
        let before = overflow_client.status_json()?;
        worker.set_const("VERSION", "v900")?;
        wait_generation(&overflow_client, before.generation + 1, RELOAD_TIMEOUT)?;
        wait_page_version(&overflow_client, "v900", Duration::from_secs(10))?;
        let after = overflow_client.status_json()?;
        report.check(
            "injected overflow reports an overflow and still reloads",
            after.watch_overflows > 0
                && after.watch_events >= after.watch_overflows
                && after.generation == before.generation + 1,
            format!(
                "{} overflow(s) of {} event(s), generation {} -> {}",
                after.watch_overflows, after.watch_events, before.generation, after.generation
            ),
        );
        drop(overflow_host);
        thread::sleep(Duration::from_millis(300));
    }

    // ----- load across live swaps ----------------------------------------
    // Four readers hammer a worker handler while five generations are built,
    // loaded and promoted underneath them. A 5xx, a reset or a torn response
    // here would mean the swap is not safe under concurrent traffic.
    {
        clean_staging(&root)?;
        let port = free_port()?;
        let stress_host =
            HostProcess::start_with(&root, port, &[("HOTSPIKE_WATCH", "poll")], "host-stress")?;
        let stress = Client::new(port);
        wait_ready(&stress, HOST_READY_TIMEOUT)?;
        // A fresh database starts empty; the page handler creates the row.
        // Without this warm-up, /db correctly answers null and the readers
        // would be measuring an empty table, not a swap.
        let warm = stress.get("/")?;
        page(&warm.body).ok_or_else(|| "could not parse the stress host's page".to_string())?;
        let stop = Arc::new(AtomicBool::new(false));
        let mut readers = Vec::new();
        for index in 0..4 {
            let client = stress.clone();
            let stop = stop.clone();
            // One writer exercises sessions and the counter; three readers
            // exercise the read path. Both must survive every swap.
            let path = if index == 0 { "/" } else { "/db" };
            readers.push(thread::spawn(move || {
                let mut ok = 0u64;
                let mut failed = 0u64;
                let mut samples: Vec<String> = Vec::new();
                while !stop.load(Ordering::Relaxed) {
                    let result = client.get_with(path, Duration::from_secs(5));
                    let good = matches!(&result, Ok(response)
                    if response.status == 200
                        && if path == "/" {
                            page(&response.body).is_some()
                        } else {
                            response.body.contains("\"count\"")
                        });
                    if good {
                        ok += 1;
                    } else {
                        failed += 1;
                        if samples.len() < 3 {
                            samples.push(match result {
                                Ok(response) => format!(
                                    "{path}: status {} body {:?}",
                                    response.status,
                                    response.body.chars().take(120).collect::<String>()
                                ),
                                Err(error) => format!("{path}: {error}"),
                            });
                        }
                    }
                    // The one-shot client opens a connection per request, and
                    // >16k connections in a few seconds exhausts the Windows
                    // ephemeral-port range; that would measure the harness,
                    // not the swap. Writers are deliberately slower.
                    thread::sleep(if path == "/" {
                        Duration::from_millis(5)
                    } else {
                        Duration::from_millis(2)
                    });
                }
                (ok, failed, samples)
            }));
        }
        let base = stress.status()?.generation;
        for step in 0..5u64 {
            let version = format!("v8{}", 10 + step);
            worker.set_const("VERSION", &version)?;
            wait_generation(&stress, base + 1 + step, RELOAD_TIMEOUT)?;
            wait_page_version(&stress, &version, Duration::from_secs(10))?;
        }
        stop.store(true, Ordering::Relaxed);
        let mut ok = 0u64;
        let mut failed = 0u64;
        let mut samples = Vec::new();
        for reader in readers {
            let (reader_ok, reader_failed, reader_samples) = reader
                .join()
                .map_err(|_| "a load thread panicked".to_string())?;
            ok += reader_ok;
            failed += reader_failed;
            samples.extend(reader_samples);
        }
        report.metric(
            "requests during five live swaps",
            format!("{ok} ok, {failed} failed"),
        );
        report.check(
            "no request fails while generations swap",
            failed == 0 && ok >= 200,
            format!("{ok} ok, {failed} failed; {:?}", samples),
        );
        drop(stress_host);
        thread::sleep(Duration::from_millis(300));
    }

    // ----- supervisor restart --------------------------------------------
    // End-to-end recovery for an unrecoverable worker abort: kill the host the
    // supervisor started and require a new process to serve the same port.
    #[cfg(windows)]
    {
        clean_staging(&root)?;
        let port = free_port()?;
        let log_path = root.join("target/measure/supervisor.log");
        let in_flight = root.join("target/measure/in-flight-supervisor.txt");
        let _ = fs::remove_file(&in_flight);
        // The script's own lines append to this cumulative log. Remember how
        // many lines already exist so the drain assertion only looks at lines
        // this run produced, instead of a fixed-size tail.
        let supervisor_log_path = root.join("scripts/host-supervisor.log");
        let supervisor_log_before = fs::read_to_string(&supervisor_log_path)
            .map(|text| text.lines().count())
            .unwrap_or(0);
        let log = File::create(&log_path)
            .map_err(|error| format!("could not create {}: {error}", log_path.display()))?;
        let mut supervisor = Command::new("powershell.exe")
            .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
            .arg(root.join("scripts/host-supervisor.ps1"))
            .args(["-Address", &format!("127.0.0.1:{port}")])
            .current_dir(&root)
            .env("HOTSPIKE_DRAIN_WARN_MS", "300")
            .env("HOTSPIKE_DRAIN_KILL_MS", "1500")
            .env("HOTSPIKE_TEST_IN_FLIGHT_FILE", &in_flight)
            .stdin(Stdio::null())
            .stdout(Stdio::from(log.try_clone().map_err(|error| {
                format!("could not clone the supervisor log: {error}")
            })?))
            .stderr(Stdio::from(log))
            .spawn()
            .map_err(|error| format!("could not start the supervisor: {error}"))?;
        let supervised = Client::new(port);
        let first = match wait_ready(&supervised, HOST_READY_TIMEOUT)
            .and_then(|_| supervised.status_json())
        {
            Ok(status) => Some(status),
            Err(error) => {
                report.metric("supervisor startup", error);
                None
            }
        };
        let first_pid = first.as_ref().map(|status| status.pid);
        let first_page = if first_pid.is_some() {
            supervised
                .get("/")
                .ok()
                .and_then(|response| page(&response.body))
        } else {
            None
        };
        if let Some(pid) = first_pid {
            let _ = Command::new("taskkill")
                .args(["/F", "/PID", &pid.to_string()])
                .output();
        }
        let mut restarted = None;
        if first_pid.is_some() {
            let started = Instant::now();
            while started.elapsed() < Duration::from_secs(30) {
                if let Ok(status) = supervised.status_json() {
                    if Some(status.pid) != first_pid
                        && status.state == "serving"
                        && status.generation == 1
                    {
                        restarted = Some(status);
                        break;
                    }
                }
                thread::sleep(Duration::from_millis(100));
            }
        }
        let restarted_page = if restarted.is_some() {
            supervised
                .get("/")
                .ok()
                .and_then(|response| page(&response.body))
        } else {
            None
        };
        report.check(
            "the restarted host serves the page",
            matches!(
                (&first_page, &restarted_page),
                (Some(before), Some(after)) if after.version == before.version && after.db >= 1
            ),
            format!(
                "first page {:?}, restarted page {:?}",
                first_page
                    .as_ref()
                    .map(|page| (page.version.clone(), page.db)),
                restarted_page
                    .as_ref()
                    .map(|page| (page.version.clone(), page.db))
            ),
        );
        // Second recovery path: a request pinned past the drain bound makes the
        // host exit 75. The supervisor must log it as a restart request and
        // start a third host that builds the edited source.
        let mut drain_restart = None;
        if let Some(after_first) = restarted.as_ref() {
            let slow_client = supervised.clone();
            let slow =
                thread::spawn(move || slow_client.get_with("/slow", Duration::from_secs(30)));
            if !wait_worker_in_flight(&in_flight, Duration::from_secs(10)) {
                return Err(
                    "the supervisor's /slow request did not reach the host before the drain edit"
                        .to_string(),
                );
            }
            worker.set_const("VERSION", "v815")?;
            let started = Instant::now();
            while started.elapsed() < Duration::from_secs(25) {
                if let Ok(status) = supervised.status_json() {
                    if status.pid != after_first.pid
                        && status.generation == 1
                        && status.state == "serving"
                    {
                        drain_restart = Some(status);
                        break;
                    }
                }
                thread::sleep(Duration::from_millis(100));
            }
            let _ = slow.join();
            thread::sleep(Duration::from_millis(150));
            // The script's own lines go to scripts/host-supervisor.log; its
            // Write-Host output is not captured by stdout redirection in
            // Windows PowerShell. Search only the lines this run appended, so
            // an old drain entry cannot satisfy the check and extra host
            // startup lines cannot overflow a fixed tail.
            let supervisor_log = fs::read_to_string(&supervisor_log_path).unwrap_or_default();
            let appended: Vec<&str> = supervisor_log.lines().skip(supervisor_log_before).collect();
            let drain_logged = appended
                .iter()
                .any(|line| line.contains("drain bound reached"))
                && appended
                    .iter()
                    .any(|line| line.contains("host exited with code 75"));
            let drain_page = drain_restart
                .as_ref()
                .and_then(|_| supervised.get("/").ok())
                .and_then(|response| page(&response.body));
            report.check(
                "the supervisor restarts on the drain bound",
                drain_restart.is_some()
                    && drain_logged
                    && drain_page
                        .as_ref()
                        .map(|page| page.version == "v815")
                        .unwrap_or(false),
                format!(
                    "first pid {}, drain pid {:?}, page {:?}",
                    after_first.pid,
                    drain_restart.as_ref().map(|status| status.pid),
                    drain_page.as_ref().map(|page| page.version.clone())
                ),
            );
        }
        let tail: Vec<String> = fs::read_to_string(&log_path)
            .unwrap_or_default()
            .lines()
            .rev()
            .take(4)
            .map(|line| line.to_string())
            .collect();
        report.check(
            "the supervisor restarts a killed host",
            restarted.is_some(),
            format!(
                "first pid {:?}, restarted pid {:?}; supervisor tail: {}",
                first_pid,
                restarted.as_ref().map(|status| status.pid),
                tail.join(" | ")
            ),
        );
        if let (Some(before), Some(after)) = (first_pid, restarted.as_ref()) {
            report.metric(
                "supervisor restart",
                format!("pid {before} -> {} on the same port", after.pid),
            );
        }
        let _ = Command::new("taskkill")
            .args(["/F", "/T", "/PID", &supervisor.id().to_string()])
            .output();
        let _ = supervisor.wait();
        thread::sleep(Duration::from_millis(500));
    }

    // ----- supervisor: unexpected self-exit ------------------------------
    // The previous block kills the host; this one lets the host exit by
    // itself with code 1 (not the drain's 75). The marker makes the crash hook
    // one-shot, so the restarted host can serve. Both a new PID and the
    // supervisor's "host exited with code 1" line are required.
    #[cfg(windows)]
    {
        clean_staging(&root)?;
        let port = free_port()?;
        let crash_log = root.join("target/measure/supervisor-crash.log");
        let crash_marker = root.join("target/measure/crash.marker");
        let _ = fs::remove_file(&crash_marker);
        let crash_file = File::create(&crash_log)
            .map_err(|error| format!("could not create {}: {error}", crash_log.display()))?;
        let supervisor_log_path = root.join("scripts/host-supervisor.log");
        let supervisor_log_before = fs::read_to_string(&supervisor_log_path)
            .map(|text| text.lines().count())
            .unwrap_or(0);
        let mut crash_supervisor = Command::new("powershell.exe")
            .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
            .arg(root.join("scripts/host-supervisor.ps1"))
            .args(["-Address", &format!("127.0.0.1:{port}")])
            .current_dir(&root)
            .env("HOTSPIKE_TEST_CRASH_AFTER_MS", "700")
            .env("HOTSPIKE_TEST_CRASH_MARKER", &crash_marker)
            .stdin(Stdio::null())
            .stdout(Stdio::from(crash_file.try_clone().map_err(|error| {
                format!("could not clone the crash log: {error}")
            })?))
            .stderr(Stdio::from(crash_file))
            .spawn()
            .map_err(|error| format!("could not start the crash supervisor: {error}"))?;
        let crash_client = Client::new(port);
        let started = Instant::now();
        let mut pids: Vec<u32> = Vec::new();
        while started.elapsed() < Duration::from_secs(45) {
            let log = fs::read_to_string(&crash_log).unwrap_or_default();
            pids = log
                .lines()
                .filter_map(|line| {
                    line.strip_prefix("HOST PID ")
                        .and_then(|rest| rest.split_whitespace().next())
                        .and_then(|pid| pid.parse::<u32>().ok())
                })
                .collect();
            if pids.len() >= 2 {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        let status = wait_ready(&crash_client, HOST_READY_TIMEOUT)
            .and_then(|_| crash_client.status_json())
            .ok();
        report.check(
            "the supervisor restarts after an unexpected exit",
            pids.len() >= 2
                && pids.first() != pids.last()
                && status
                    .as_ref()
                    .map(|status| status.pid == *pids.last().unwrap())
                    .unwrap_or(false),
            format!(
                "pids {:?}, serving pid {:?}",
                pids,
                status.as_ref().map(|status| status.pid)
            ),
        );
        // The supervisor writes its own log after the child's stderr line; on a
        // loaded machine that write can trail the restarted host. Wait for the
        // line instead of racing it, bounded so a missing line still fails.
        let logged_at = Instant::now();
        let mut logged = false;
        while logged_at.elapsed() < Duration::from_secs(10) {
            logged = fs::read_to_string(&supervisor_log_path)
                .unwrap_or_default()
                .lines()
                .skip(supervisor_log_before)
                .any(|line| line.contains("host exited with code 1"));
            if logged {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        report.check(
            "the supervisor records the unexpected exit",
            logged,
            "expected a 'host exited with code 1' line appended by this run".to_string(),
        );
        let _ = Command::new("taskkill")
            .args(["/F", "/T", "/PID", &crash_supervisor.id().to_string()])
            .output();
        let _ = crash_supervisor.wait();
        let _ = fs::remove_file(&crash_marker);
        clean_staging(&root)?;
        thread::sleep(Duration::from_millis(300));
    }

    let text = report.render();
    fs::create_dir_all(root.join("target/measure")).ok();
    let _ = fs::write(root.join("target/measure/report.txt"), &text);
    println!("\n{text}");
    println!(
        "final page: {} session {} db {}",
        current.version, current.session, current.db
    );
    println!(
        "host log: {}",
        root.join("target/measure/host.log").display()
    );

    if report.failures > 0 {
        Err(format!("{} check(s) failed", report.failures))
    } else {
        Ok(())
    }
}

// ----- HTTP client -------------------------------------------------------

#[derive(Clone)]
struct Client {
    address: Arc<String>,
    cookie: Arc<Mutex<Option<String>>>,
}

struct Response {
    status: u16,
    body: String,
    set_cookie: Option<String>,
}

impl Client {
    fn new(port: u16) -> Client {
        Client {
            address: Arc::new(format!("127.0.0.1:{port}")),
            cookie: Arc::new(Mutex::new(None)),
        }
    }

    fn get(&self, path: &str) -> Result<Response, String> {
        self.get_with(path, Duration::from_secs(30))
    }

    fn get_with(&self, path: &str, timeout: Duration) -> Result<Response, String> {
        self.request("GET", path, &[], timeout)
    }

    fn get_with_header(&self, path: &str, name: &str, value: &str) -> Result<Response, String> {
        self.request("GET", path, &[(name, value)], Duration::from_secs(30))
    }

    fn post(&self, path: &str) -> Result<Response, String> {
        self.request("POST", path, &[], Duration::from_secs(30))
    }

    fn request(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        timeout: Duration,
    ) -> Result<Response, String> {
        let address = self.address.as_str();
        let socket = address
            .to_socket_addrs()
            .map_err(|error| format!("resolve {address}: {error}"))?
            .next()
            .ok_or_else(|| format!("no socket address for {address}"))?;
        let mut stream = TcpStream::connect_timeout(&socket, Duration::from_secs(5))
            .map_err(|error| format!("connect {address}: {error}"))?;
        let _ = stream.set_read_timeout(Some(timeout));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

        let cookie = self.cookie.lock().unwrap().clone();
        let mut request =
            format!("{method} {path} HTTP/1.0\r\nHost: {address}\r\nConnection: close\r\n");
        if let Some(cookie) = cookie {
            request.push_str(&format!("Cookie: {cookie}\r\n"));
        }
        for (name, value) in headers {
            request.push_str(&format!("{name}: {value}\r\n"));
        }
        request.push_str("\r\n");
        stream
            .write_all(request.as_bytes())
            .map_err(|error| format!("write {path}: {error}"))?;
        let mut raw = Vec::new();
        stream
            .read_to_end(&mut raw)
            .map_err(|error| format!("read {path}: {error}"))?;

        let response = parse_response(&raw)?;
        if let Some(cookie) = &response.set_cookie {
            if let Some(pair) = cookie.split(';').next() {
                *self.cookie.lock().unwrap() = Some(pair.trim().to_string());
            }
        }
        Ok(response)
    }

    fn status(&self) -> Result<Status, String> {
        let response = self.get("/__hot/status")?;
        parse_status(&response.body)
            .ok_or_else(|| format!("malformed status body: {:?}", response.body))
    }

    fn status_json_body(&self) -> Result<String, String> {
        let response = self.get("/__hot/status.json")?;
        if response.status != 200 {
            return Err(format!("status.json returned {}", response.status));
        }
        Ok(response.body)
    }

    fn status_json(&self) -> Result<JsonStatus, String> {
        let body = self.status_json_body()?;
        JsonStatus::from_json(&body).ok_or_else(|| format!("malformed status.json body: {body:?}"))
    }
}

fn wait_live(client: &Client, want: u64, timeout: Duration) -> Result<JsonStatus, String> {
    let started = Instant::now();
    loop {
        if let Ok(status) = client.status_json() {
            if status.live_generations == want {
                return Ok(status);
            }
        }
        if started.elapsed() > timeout {
            let last = client
                .status_json()
                .map(|status| {
                    format!(
                        "generation {}, state {}, live {}, pinned {}",
                        status.generation,
                        status.state,
                        status.live_generations,
                        status.pinned_generations
                    )
                })
                .unwrap_or_else(|error| error);
            return Err(format!(
                "live generation count {want} was not reached within {}: {last}",
                fmt_s(timeout)
            ));
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn parse_response(raw: &[u8]) -> Result<Response, String> {
    if raw.is_empty() {
        return Err("empty response (the connection closed before any header)".to_string());
    }
    let split = raw
        .windows(4)
        .position(|window| window == &b"\r\n\r\n"[..])
        .ok_or_else(|| {
            format!(
                "malformed response: {:?}",
                String::from_utf8_lossy(&raw[..raw.len().min(200)])
            )
        })?;
    let head = String::from_utf8_lossy(&raw[..split]);
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .ok_or_else(|| format!("malformed status line: {status_line:?}"))?
        .parse()
        .map_err(|_| format!("malformed status line: {status_line:?}"))?;

    let mut chunked = false;
    let mut set_cookie = None;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim().to_ascii_lowercase();
        let value = value.trim();
        if name == "transfer-encoding" && value.eq_ignore_ascii_case("chunked") {
            chunked = true;
        }
        if name == "set-cookie" && set_cookie.is_none() {
            set_cookie = Some(value.to_string());
        }
    }

    let body = if chunked {
        dechunk(&raw[split + 4..])?
    } else {
        raw[split + 4..].to_vec()
    };
    Ok(Response {
        status,
        body: String::from_utf8_lossy(&body).into_owned(),
        set_cookie,
    })
}

fn dechunk(raw: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut index = 0;
    loop {
        let line_end = raw[index..]
            .windows(2)
            .position(|window| window == b"\r\n")
            .map(|offset| index + offset)
            .ok_or_else(|| "truncated chunk header".to_string())?;
        let size_text = String::from_utf8_lossy(&raw[index..line_end]);
        let size = usize::from_str_radix(size_text.split(';').next().unwrap_or("").trim(), 16)
            .map_err(|_| format!("bad chunk size: {size_text:?}"))?;
        index = line_end + 2;
        if size == 0 {
            return Ok(out);
        }
        if index + size > raw.len() {
            return Err("truncated chunk body".to_string());
        }
        out.extend_from_slice(&raw[index..index + size]);
        index += size + 2;
    }
}

// ----- page and status parsing -------------------------------------------

struct Page {
    version: String,
    session: i64,
    db: i64,
}

struct Status {
    generation: u64,
    last_error: String,
}

fn page(body: &str) -> Option<Page> {
    Some(Page {
        version: between(body, "<h1>Yo ", "</h1>")?.trim().to_string(),
        session: between(body, "<p>session ", "</p>")?.trim().parse().ok()?,
        db: between(body, "<p>db ", "</p>")?.trim().parse().ok()?,
    })
}

/// The display name a host reports before its origin note, e.g. `rust-lld`
/// from `rust-lld (selected automatically)`.
/// Every "worker build N ms" line the host logged, in order.
fn build_times(log: &str) -> Vec<u128> {
    log.lines()
        .filter_map(|line| {
            line.strip_prefix("worker build ")
                .and_then(|rest| rest.strip_suffix(" ms"))
                .and_then(|value| value.parse().ok())
        })
        .collect()
}

fn linker_name(label: &str) -> &str {
    label
        .split_once(" (")
        .map(|(name, _)| name)
        .unwrap_or(label)
}

fn between<'a>(haystack: &'a str, start: &str, end: &str) -> Option<&'a str> {
    let from = haystack.find(start)? + start.len();
    let rest = &haystack[from..];
    let to = rest.find(end)?;
    Some(&rest[..to])
}

fn parse_status(body: &str) -> Option<Status> {
    let generation = body
        .lines()
        .find_map(|line| line.strip_prefix("generation: "))?
        .trim()
        .parse()
        .ok()?;
    // `last_error` is a whole compiler diagnostic, not one line: keep
    // everything after the label so the harness can match the real message.
    let last_error = body
        .find("last_error: ")
        .map(|index| body[index + "last_error: ".len()..].trim_end().to_string())
        .unwrap_or_default();
    Some(Status {
        generation,
        last_error,
    })
}

fn wait_ready(client: &Client, timeout: Duration) -> Result<(), String> {
    let started = Instant::now();
    loop {
        if let Ok(response) = client.get("/__hot/status") {
            if response.status == 200 {
                return Ok(());
            }
        }
        if started.elapsed() > timeout {
            return Err(format!("no status after {}", fmt_s(timeout)));
        }
        thread::sleep(Duration::from_millis(100));
    }
}

/// Waits until a worker handler is actually running. Request logs are written
/// once per request at completion, so a log line cannot prove that `/slow` has
/// started. The host mirrors the in-flight count to a file so the probe cannot
/// stall behind the same blocking handler when the runtime has few workers.
fn in_flight_count(in_flight_file: &Path) -> Option<u64> {
    fs::read_to_string(in_flight_file).ok()?.trim().parse().ok()
}

fn wait_worker_in_flight(in_flight_file: &Path, timeout: Duration) -> bool {
    let started = Instant::now();
    while started.elapsed() < timeout {
        if in_flight_count(in_flight_file).unwrap_or(0) >= 1 {
            return true;
        }
        thread::sleep(Duration::from_millis(10));
    }
    false
}

/// Waits until the host is serving with no reload in flight and the generation
/// has stayed unchanged for one settle window. Native watchers can report a
/// trailing event from a burst after the last edit is already served.
fn wait_settled(client: &Client, timeout: Duration) -> Result<JsonStatus, String> {
    wait_for_settled(|| client.status_json(), SETTLE, timeout)
}

fn wait_for_settled<F>(
    mut status: F,
    settle: Duration,
    timeout: Duration,
) -> Result<JsonStatus, String>
where
    F: FnMut() -> Result<JsonStatus, String>,
{
    let started = Instant::now();
    let mut last_generation = None;
    let mut stable_since = Instant::now();
    loop {
        match status() {
            Ok(current) if current.state == "serving" => {
                if last_generation == Some(current.generation) {
                    if stable_since.elapsed() >= settle {
                        return Ok(current);
                    }
                } else {
                    last_generation = Some(current.generation);
                    stable_since = Instant::now();
                }
            }
            _ => {
                last_generation = None;
            }
        }
        if started.elapsed() > timeout {
            let last = status()
                .map(|current| {
                    format!(
                        "generation {}, state {}, live {}",
                        current.generation, current.state, current.live_generations
                    )
                })
                .unwrap_or_else(|error| error);
            return Err(format!(
                "generation did not settle within {}: {last}",
                fmt_s(timeout)
            ));
        }
        thread::sleep(Duration::from_millis(25));
    }
}

fn wait_generation(client: &Client, want: u64, timeout: Duration) -> Result<Duration, String> {
    let started = Instant::now();
    loop {
        if let Ok(status) = client.status() {
            if status.generation >= want {
                return Ok(started.elapsed());
            }
        }
        if started.elapsed() > timeout {
            let last = client
                .status()
                .map(|status| {
                    format!(
                        "generation {} (last_error: {})",
                        status.generation, status.last_error
                    )
                })
                .unwrap_or_else(|error| error);
            return Err(format!(
                "generation {want} was not reached within {}: {last}",
                fmt_s(timeout)
            ));
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn wait_error(
    client: &Client,
    needle: &str,
    timeout: Duration,
) -> Result<(Duration, Status), String> {
    let started = Instant::now();
    loop {
        if let Ok(status) = client.status() {
            if status.last_error.contains(needle) {
                return Ok((started.elapsed(), status));
            }
        }
        if started.elapsed() > timeout {
            let last = client
                .status()
                .map(|status| status.last_error)
                .unwrap_or_else(|error| error);
            return Err(format!(
                "no error containing {needle:?} within {}; last_error: {last}",
                fmt_s(timeout)
            ));
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn wait_canary(client: &Client, ready: bool, timeout: Duration) -> Result<JsonStatus, String> {
    let started = Instant::now();
    loop {
        if let Ok(status) = client.status_json() {
            if status.canary_ready == ready {
                return Ok(status);
            }
        }
        if started.elapsed() > timeout {
            let last = client
                .status_json()
                .map(|status| {
                    format!(
                        "canary_ready {}, state {}, last error {:?}",
                        status.canary_ready, status.state, status.last_error
                    )
                })
                .unwrap_or_else(|error| error);
            return Err(format!(
                "canary readiness {ready} not reached within {}: {last}",
                fmt_s(timeout)
            ));
        }
        thread::sleep(Duration::from_millis(20));
    }
}

/// Wait for the journal and the page to agree that a restored source is
/// serving again. A cached generation counter can already be satisfied by a
/// build that landed while a failed edit was queued, so recovery must be
/// judged by `state: serving` and a cleared error, not by a stale counter.
fn wait_serving(
    client: &Client,
    version: &str,
    timeout: Duration,
) -> Result<(Page, JsonStatus), String> {
    let started = Instant::now();
    loop {
        let status = client.status_json();
        let response = client.get("/");
        if let (Ok(status), Ok(response)) = (&status, &response) {
            if status.state == "serving" && status.last_error.is_none() {
                if let Some(page) = page(&response.body) {
                    if page.version == version {
                        return Ok((page, status.clone()));
                    }
                }
            }
        }
        if started.elapsed() > timeout {
            let detail = status
                .map(|status| {
                    format!(
                        "generation {}, state {}, last_error {:?}",
                        status.generation, status.state, status.last_error
                    )
                })
                .unwrap_or_else(|error| error);
            return Err(format!(
                "serving {version} was not reached within {}: {detail}",
                fmt_s(timeout)
            ));
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn wait_page_version(client: &Client, version: &str, timeout: Duration) -> Result<Page, String> {
    let started = Instant::now();
    loop {
        if let Ok(response) = client.get("/") {
            if let Some(page) = page(&response.body) {
                if page.version == version {
                    return Ok(page);
                }
            }
        }
        if started.elapsed() > timeout {
            let last = match client.get("/") {
                Ok(response) => match page(&response.body) {
                    Some(page) => format!("version {}", page.version),
                    None => format!(
                        "unparsable page: {:?}",
                        &response.body[..response.body.len().min(160)]
                    ),
                },
                Err(error) => error,
            };
            return Err(format!(
                "version {version:?} never served within {}: {last}",
                fmt_s(timeout)
            ));
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn wait_page_contains(
    client: &Client,
    path: &str,
    needle: &str,
    timeout: Duration,
) -> Result<Duration, String> {
    let started = Instant::now();
    loop {
        if let Ok(response) = client.get(path) {
            if response.body.contains(needle) {
                return Ok(started.elapsed());
            }
        }
        if started.elapsed() > timeout {
            let last = match client.get(path) {
                Ok(response) => format!("status {} without the marker", response.status),
                Err(error) => error,
            };
            return Err(format!(
                "{needle:?} never appeared on {path} within {}: {last}",
                fmt_s(timeout)
            ));
        }
        thread::sleep(Duration::from_millis(20));
    }
}

// ----- host process and source files -------------------------------------

struct HostProcess {
    child: Child,
    log: PathBuf,
}

impl HostProcess {
    fn start_with(
        root: &Path,
        port: u16,
        env: &[(&str, &str)],
        log_name: &str,
    ) -> Result<HostProcess, String> {
        Self::start_inner(root, port, env, &[], log_name)
    }

    /// Start a host with these variables removed from its environment, as a
    /// plain `cargo run -p host` from a shell without them would.
    fn start_without(
        root: &Path,
        port: u16,
        remove: &[&str],
        log_name: &str,
    ) -> Result<HostProcess, String> {
        Self::start_inner(root, port, &[], remove, log_name)
    }

    fn start_inner(
        root: &Path,
        port: u16,
        env: &[(&str, &str)],
        remove: &[&str],
        log_name: &str,
    ) -> Result<HostProcess, String> {
        let executable = root
            .join("target/debug")
            .join(format!("host{}", std::env::consts::EXE_SUFFIX));
        if !executable.is_file() {
            return Err(format!(
                "{} is missing; run `cargo build -p host` first",
                executable.display()
            ));
        }
        let directory = root.join("target/measure");
        fs::create_dir_all(&directory)
            .map_err(|error| format!("could not create {}: {error}", directory.display()))?;
        let log = directory.join(format!("{log_name}.log"));
        let stdout = File::create(&log)
            .map_err(|error| format!("could not create {}: {error}", log.display()))?;
        let stderr = stdout
            .try_clone()
            .map_err(|error| format!("could not clone {}: {error}", log.display()))?;
        let mut command = Command::new(&executable);
        command
            .current_dir(root)
            .env("HOTSPIKE_ADDR", format!("127.0.0.1:{port}"))
            .stdin(Stdio::null())
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(stderr));
        for (key, value) in env {
            command.env(key, value);
        }
        for key in remove {
            command.env_remove(key);
        }
        let child = command
            .spawn()
            .map_err(|error| format!("could not start {}: {error}", executable.display()))?;
        Ok(HostProcess { child, log })
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    fn log_tail(&self, lines: usize) -> String {
        let text = self.log_text();
        let all: Vec<&str> = text.lines().collect();
        all[all.len().saturating_sub(lines)..].join("\n")
    }

    fn log_text(&self) -> String {
        fs::read_to_string(&self.log).unwrap_or_default()
    }

    /// Waits for the host to exit on its own and returns its status code.
    fn wait_exit(&mut self, timeout: Duration) -> Option<i32> {
        let started = Instant::now();
        while started.elapsed() < timeout {
            match self.child.try_wait() {
                Ok(Some(status)) => return status.code(),
                Ok(None) => thread::sleep(Duration::from_millis(50)),
                Err(_) => return None,
            }
        }
        None
    }
}

impl Drop for HostProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct SourceFile {
    path: PathBuf,
    original: String,
}

impl SourceFile {
    fn open(path: PathBuf) -> Result<SourceFile, String> {
        let original = fs::read_to_string(&path)
            .map_err(|error| format!("could not read {}: {error}", path.display()))?;
        Ok(SourceFile { path, original })
    }

    fn read(&self) -> Result<String, String> {
        fs::read_to_string(&self.path)
            .map_err(|error| format!("could not read {}: {error}", self.path.display()))
    }

    fn write(&self, content: &str) -> Result<(), String> {
        atomic_write(&self.path, content)
    }

    fn replace(&self, old: &str, new: &str) -> Result<(), String> {
        let raw = self.read()?;
        let crlf = raw.contains("\r\n");
        let current = if crlf { raw.replace("\r\n", "\n") } else { raw };
        if !current.contains(old) {
            return Err(format!(
                "source anchor not found in {}: {old:?}",
                self.path.display()
            ));
        }
        let updated = current.replacen(old, new, 1);
        self.write(&with_line_endings(updated, crlf))
    }

    fn set_const(&self, name: &str, value: &str) -> Result<(), String> {
        let raw = self.read()?;
        let crlf = raw.contains("\r\n");
        let current = if crlf { raw.replace("\r\n", "\n") } else { raw };
        let marker = format!("const {name}: &str = \"");
        let mut out = String::with_capacity(current.len());
        let mut found = false;
        for line in current.split_inclusive('\n') {
            if line.trim_start().starts_with(&marker) {
                let indent = &line[..line.len() - line.trim_start().len()];
                out.push_str(&format!("{indent}const {name}: &str = \"{value}\";\n"));
                found = true;
            } else {
                out.push_str(line);
            }
        }
        if !found {
            return Err(format!("const {name} not found in {}", self.path.display()));
        }
        self.write(&with_line_endings(out, crlf))
    }
}

/// Restores the file's original line-ending style after an edit. Anchors use
/// `\n`, so a Windows checkout with CRLF is normalized before matching.
fn with_line_endings(content: String, crlf: bool) -> String {
    if crlf {
        content.replace('\n', "\r\n")
    } else {
        content
    }
}

impl Drop for SourceFile {
    fn drop(&mut self) {
        let _ = atomic_write(&self.path, &self.original);
    }
}

fn atomic_write(path: &Path, content: &str) -> Result<(), String> {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "source".to_string());
    let temporary = path.with_file_name(format!(".{name}.measuretmp"));
    fs::write(&temporary, content)
        .map_err(|error| format!("could not write {}: {error}", temporary.display()))?;
    let mut last_error = None;
    for _ in 0..20 {
        match fs::rename(&temporary, path) {
            Ok(()) => return Ok(()),
            Err(error) => {
                last_error = Some(error);
                thread::sleep(Duration::from_millis(25));
            }
        }
    }
    let _ = fs::remove_file(&temporary);
    Err(format!(
        "could not replace {}: {}",
        path.display(),
        last_error
            .map(|error| error.to_string())
            .unwrap_or_else(|| "unknown error".to_string())
    ))
}

// ----- platform measurements ---------------------------------------------

#[cfg(windows)]
fn rss_bytes(pid: u32) -> Option<u64> {
    let script = format!("[Console]::Out.Write((Get-Process -Id {pid}).WorkingSet64)");
    let output = Command::new("powershell.exe")
        .args(["-NoProfile", "-Command", &script])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8_lossy(&output.stdout).trim().parse().ok()
}

#[cfg(target_os = "linux")]
fn rss_bytes(pid: u32) -> Option<u64> {
    let text = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let line = text.lines().find(|line| line.starts_with("VmRSS:"))?;
    let kilobytes: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kilobytes * 1024)
}

#[cfg(target_os = "macos")]
fn rss_bytes(pid: u32) -> Option<u64> {
    let output = Command::new("ps")
        .args(["-o", "rss=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    let kilobytes: u64 = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .ok()?;
    Some(kilobytes * 1024)
}

/// The staged filename inside a platform line, after `target/hot`.
///
/// Lines from `/proc/maps`, `vmmap`, `lsof` and the Windows module list all
/// carry the path in a different place; taking the segment after the directory
/// gives a filename that survives truncation, escaped spaces and a trailing
/// ` (deleted)` marker. Counting filenames instead of regions is what makes a
/// leak visible: two generations are two different names.
fn staged_image_name<'a>(line: &'a str, needle: &str) -> Option<&'a str> {
    let index = line.find(needle)?;
    let rest = line[index + needle.len()..].trim_start_matches(|ch| ch == '/' || ch == '\\');
    let end = rest
        .find(|ch: char| ch.is_whitespace())
        .unwrap_or(rest.len());
    let name = &rest[..end];
    if name.is_empty() {
        None
    } else {
        Some(name)
    }
}

fn images_from_lines<'a>(lines: impl IntoIterator<Item = &'a str>, needle: &str) -> Vec<String> {
    let mut images = BTreeSet::new();
    for line in lines {
        if let Some(name) = staged_image_name(line, needle) {
            images.insert(name.to_string());
        }
    }
    images.into_iter().collect()
}

#[cfg(windows)]
fn mapped_staged(root: &Path, pid: u32) -> Option<Vec<String>> {
    // The module list is the Windows equivalent of /proc/<pid>/maps: a
    // generation that FreeLibrary really unloaded is gone from it.
    // PowerShell compares against the native (backslash) path; parsing uses
    // the normalized one. Mixing them silently matches nothing.
    let native = root
        .join("target")
        .join("hot")
        .to_string_lossy()
        .into_owned();
    let needle = native.replace('\\', "/");
    let script = format!(
        "$p = Get-Process -Id {pid}; $p.Modules | Where-Object {{ $_.FileName -like '*{native}*' }} | ForEach-Object {{ $_.FileName }}"
    );
    let output = Command::new("powershell.exe")
        .args(["-NoProfile", "-Command", &script])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).replace('\\', "/");
    Some(images_from_lines(text.lines(), &needle))
}

#[cfg(target_os = "linux")]
fn mapped_staged(root: &Path, pid: u32) -> Option<Vec<String>> {
    let needle = root.join("target/hot").to_string_lossy().replace('\\', "/");
    let maps = fs::read_to_string(format!("/proc/{pid}/maps")).ok()?;
    // One loaded .so has several VMAs (r--p, r-xp, r--p, rw-p), and the
    // pathname is followed by ` (deleted)` once its staged file is gone.
    // Counting the filename dedupes the regions and keeps the leak visible.
    Some(images_from_lines(maps.lines(), &needle))
}

#[cfg(target_os = "macos")]
fn mapped_staged(root: &Path, pid: u32) -> Option<Vec<String>> {
    let needle = root.join("target/hot").to_string_lossy().into_owned();
    let mut names = BTreeSet::new();
    // `vmmap` still names an image whose staged file was unlinked, which
    // `lsof` may not; `lsof` covers what vmmap omits. Use both, by filename.
    if let Ok(output) = Command::new("vmmap").arg(pid.to_string()).output() {
        if output.status.success() {
            let text = String::from_utf8_lossy(&output.stdout);
            for name in images_from_lines(text.lines(), &needle) {
                names.insert(name);
            }
        }
    }
    if let Ok(output) = Command::new("lsof")
        .args(["-p", &pid.to_string(), "-Fn"])
        .output()
    {
        if output.status.success() {
            let text = String::from_utf8_lossy(&output.stdout);
            for line in text.lines().filter(|line| line.starts_with('n')) {
                let path = line.trim_start_matches('n');
                for name in images_from_lines(std::iter::once(path), &needle) {
                    names.insert(name);
                }
            }
        }
    }
    if names.is_empty() {
        None
    } else {
        Some(names.into_iter().collect())
    }
}

struct Staged {
    names: Vec<String>,
    bytes: u64,
}

fn staged(root: &Path) -> Staged {
    let mut names = Vec::new();
    let mut bytes = 0;
    if let Ok(entries) = fs::read_dir(root.join("target/hot")) {
        for entry in entries.flatten() {
            if let Ok(metadata) = entry.metadata() {
                if metadata.is_file() {
                    names.push(entry.file_name().to_string_lossy().into_owned());
                    bytes += metadata.len();
                }
            }
        }
    }
    Staged { names, bytes }
}

fn clean_staging(root: &Path) -> Result<(), String> {
    let directory = root.join("target/hot");
    let Ok(entries) = fs::read_dir(&directory) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !entry
            .metadata()
            .map(|metadata| metadata.is_file())
            .unwrap_or(false)
        {
            continue;
        }
        fs::remove_file(&path).map_err(|error| {
            format!(
                "cannot clear {} ({error}); another hotspike host is still running. Stop it before measuring.",
                path.display()
            )
        })?;
    }
    Ok(())
}

// ----- helpers ------------------------------------------------------------

fn cargo_build(root: &Path, package: &str) -> Result<Duration, String> {
    let started = Instant::now();
    let output = Command::new("cargo")
        .args(["build", "-p", package])
        .current_dir(root)
        .output()
        .map_err(|error| format!("could not run cargo: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "cargo build -p {package} failed:\n{}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    Ok(started.elapsed())
}

fn free_port() -> Result<u16, String> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .map_err(|error| format!("could not reserve a loopback port: {error}"))?;
    listener
        .local_addr()
        .map(|address| address.port())
        .map_err(|error| format!("could not read the reserved port: {error}"))
}

fn rustc_version() -> String {
    Command::new("rustc")
        .arg("-Vv")
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| {
            String::from_utf8_lossy(&output.stdout)
                .lines()
                .collect::<Vec<_>>()
                .join(" | ")
        })
        .unwrap_or_else(|| "?".to_string())
}

fn unique_stamp() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

#[derive(Default, Clone)]
struct LoadStats {
    requests: u64,
    ok: u64,
    bad_status: u64,
    errors: u64,
    unparsable: u64,
    versions: BTreeSet<String>,
    latencies: Vec<Duration>,
}

#[cfg(test)]
mod tests {
    use super::{in_flight_count, wait_for_settled, wait_worker_in_flight, JsonStatus};
    use std::fs;
    use std::time::Duration;

    fn status(state: &str, generation: u64) -> JsonStatus {
        let mut status = JsonStatus::default();
        status.generation = generation;
        status.state = state.to_string();
        status
    }

    #[test]
    fn in_flight_count_reads_only_the_mirrored_number() {
        let path = std::env::temp_dir().join(format!(
            "hotspike-in-flight-probe-{}.txt",
            std::process::id()
        ));
        let _ = fs::remove_file(&path);
        assert_eq!(in_flight_count(&path), None);
        fs::write(&path, "0").unwrap();
        assert_eq!(in_flight_count(&path), Some(0));
        fs::write(&path, " 2\r\n").unwrap();
        assert_eq!(in_flight_count(&path), Some(2));
        fs::write(&path, "started").unwrap();
        assert_eq!(in_flight_count(&path), None);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn settling_resets_on_a_generation_change() {
        let mut calls = 0;
        let settled = wait_for_settled(
            || {
                calls += 1;
                let (state, generation) = match calls {
                    1 => ("building", 9),
                    2 => ("serving", 9),
                    3 => ("serving", 10),
                    _ => ("serving", 10),
                };
                Ok(status(state, generation))
            },
            Duration::from_millis(5),
            Duration::from_secs(2),
        )
        .unwrap();
        assert_eq!(settled.generation, 10);
        assert_eq!(settled.state, "serving");
        assert!(calls >= 4, "settled after only {calls} status read(s)");
    }

    #[test]
    fn in_flight_wait_retries_until_the_count_appears() {
        let path = std::env::temp_dir().join(format!(
            "hotspike-in-flight-wait-{}.txt",
            std::process::id()
        ));
        let _ = fs::remove_file(&path);
        assert!(!wait_worker_in_flight(&path, Duration::from_millis(30)));
        fs::write(&path, "1").unwrap();
        assert!(wait_worker_in_flight(&path, Duration::from_millis(500)));
        let _ = fs::remove_file(path);
    }
}
