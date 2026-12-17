#![recursion_limit = "256"]

use std::collections::hash_map::DefaultHasher;
use std::ffi::OsStr;
use std::hash::{Hash, Hasher};
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context as TaskContext, Poll};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use arc_swap::{ArcSwap, ArcSwapOption};
use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode, Uri};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::FutureExt;
use http_body::{Body as HttpBody, Frame, SizeHint};
use iron::orm::{Migrator, Schema};
use iron::prelude::{AppServices, Application, Config};
use libloading::{Library, Symbol};
use serde_json::{json, Value};
use shared::linker::{self, WorkerLinker};
use shared::AppState;
use tower::Service;

mod dashboard;
mod fence;
mod status;
mod watch;

use dashboard::dashboard;
use fence::destructive_operation;
use status::StatusView;
use watch::{SettleWindow, SourceEvent, SourceTree};

type DrawRoutes = extern "Rust" fn(&mut Application);
type AbiFingerprint = extern "Rust" fn() -> u64;

const FRAMEWORK_CRATE: &str = "../iron/crates/iron";
const RESTART_REQUIRED: &str =
    "framework, shared state, host or Cargo.lock changed; restart the host to avoid an ABI mismatch";
/// The read-only route the post-load probe requests. The spike's `/db` does not
/// mutate; a smoke test that writes is not acceptable as a default gate.
const HEALTH_DEFAULT_PATH: &str = "/db";
const HEALTH_TIMEOUT: Duration = Duration::from_secs(2);
/// A generation pinned longer than this is reported once; longer than
/// `DRAIN_KILL` the host restarts instead of leaking an image forever.
const DRAIN_WARN: Duration = Duration::from_secs(10);
const DRAIN_KILL: Duration = Duration::from_secs(120);
/// Exit status 75 (EX_TEMPFAIL) means "restart me": the supervisor treats it
/// like any other unexpected exit when a pinned generation hits the drain bound
/// or this host reaches its worker-generation limit (HOTSPIKE_MAX_GENERATIONS).
const RESTART_EXIT: i32 = 75;
/// On platforms where glibc/dyld retain worker images, bound one host process
/// to 128 loaded worker libraries by default. That leaves room for startup plus
/// a 100-reload soak, retries and quarantined candidates before a supervised
/// restart. Windows unloads, so no cap is needed there unless the operator sets
/// one.
#[cfg(any(target_os = "linux", target_os = "macos"))]
const DEFAULT_MAX_GENERATIONS: u64 = 128;
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
const DEFAULT_MAX_GENERATIONS: u64 = 0;

/// Policy read once at startup, so every journal entry and status response
/// reports the same values the running loop uses.
struct Settings {
    worker_linker: WorkerLinker,
    watch_mode: String,
    health_path: String,
    health_timeout: Duration,
    drain_warn: Duration,
    drain_kill: Duration,
    /// Maximum worker libraries this host process loads; 0 means unlimited.
    max_generations: u64,
    startup_hold: Duration,
    allow_destructive_migrations: bool,
}

impl Settings {
    fn from_env(worker_linker: WorkerLinker) -> Result<Self, String> {
        let health_path = std::env::var("HOTSPIKE_HEALTH_PATH")
            .unwrap_or_else(|_| HEALTH_DEFAULT_PATH.to_string());
        if !health_path.starts_with('/') || health_path.contains(char::is_whitespace) {
            return Err(format!(
                "HOTSPIKE_HEALTH_PATH must be one absolute path, got {health_path:?}"
            ));
        }
        let health_timeout = env_ms("HOTSPIKE_HEALTH_TIMEOUT_MS", HEALTH_TIMEOUT);
        if health_timeout.is_zero() {
            return Err("HOTSPIKE_HEALTH_TIMEOUT_MS must be greater than zero".to_string());
        }
        Ok(Self {
            worker_linker,
            watch_mode: "starting".to_string(),
            health_path,
            health_timeout,
            drain_warn: env_ms("HOTSPIKE_DRAIN_WARN_MS", DRAIN_WARN),
            drain_kill: env_ms("HOTSPIKE_DRAIN_KILL_MS", DRAIN_KILL),
            max_generations: env_limit("HOTSPIKE_MAX_GENERATIONS", DEFAULT_MAX_GENERATIONS)?,
            startup_hold: env_ms("HOTSPIKE_STARTUP_HOLD_MS", Duration::ZERO),
            allow_destructive_migrations: std::env::var("HOTSPIKE_ALLOW_DESTRUCTIVE_MIGRATIONS")
                .as_deref()
                == Ok("1"),
        })
    }
}

fn env_ms(name: &str, default: Duration) -> Duration {
    std::env::var(name)
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map(Duration::from_millis)
        .unwrap_or(default)
}

/// Reads a non-negative generation limit. An empty or unset value means the
/// default; a malformed value fails startup instead of silently leaving a
/// supposedly bounded host unlimited.
fn env_limit(name: &str, default: u64) -> Result<u64, String> {
    match std::env::var(name) {
        Ok(value) => parse_limit(name, &value, default),
        Err(_) => Ok(default),
    }
}

fn parse_limit(name: &str, value: &str, default: u64) -> Result<u64, String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Ok(default);
    }
    trimmed
        .parse::<u64>()
        .map_err(|_| format!("{name} must be a non-negative integer, got {value:?}"))
}

fn generation_limit_reached(loaded: u64, limit: u64) -> bool {
    limit > 0 && loaded >= limit
}

/// Deletes the staged DLL after the library field has been dropped. Field
/// order in `Generation` guarantees that.
struct StagedFile(PathBuf);

impl Drop for StagedFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// The host-built router and the worker library its handlers point into.
/// Fields drop in declaration order: router, library, then staged file. The
/// live count is decremented from Drop, after the last in-flight body releases
/// its Arc; this makes pinned old generations visible without guessing from
/// RSS.
struct Generation {
    router: Router,
    _library: Library,
    _staged: StagedFile,
    live: Arc<AtomicU64>,
    route_count: usize,
    route_fingerprint: u64,
    migrations_applied: usize,
    /// Content stamp of the tree the build started from, not the tree that
    /// happens to be on disk when the load finishes.
    source_stamp: u64,
}

impl Drop for Generation {
    fn drop(&mut self) {
        self.live.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Rebuild response headers with copies owned by the host binary. A worker
/// response can carry `Bytes` values whose drop vtable lives in the worker
/// DLL; hyper may keep headers after the body future drops, so the generation
/// must not be unloaded while those values are still reachable.
fn host_owned_headers(headers: &HeaderMap) -> HeaderMap {
    let mut owned = HeaderMap::with_capacity(headers.len());
    for (name, value) in headers.iter() {
        let Ok(name) = HeaderName::from_bytes(name.as_str().as_bytes()) else {
            continue;
        };
        let sensitive = value.is_sensitive();
        let Ok(mut value) = HeaderValue::from_bytes(value.as_bytes()) else {
            continue;
        };
        value.set_sensitive(sensitive);
        owned.append(name, value);
    }
    owned
}

/// Copy one body frame into host-owned memory. Data bytes and trailer values
/// can both carry a worker DLL drop vtable; everything else is passed through.
fn host_owned_frame(frame: Frame<Bytes>) -> Frame<Bytes> {
    match frame.into_data() {
        Ok(data) => Frame::data(Bytes::copy_from_slice(&data)),
        Err(frame) => match frame.into_trailers() {
            Ok(trailers) => Frame::trailers(host_owned_headers(&trailers)),
            Err(frame) => frame,
        },
    }
}

/// A response body that keeps its generation mapped until hyper has consumed
/// the last frame. It pins the router, library and staged file. Ordinary and
/// streamed bodies take this path; SSE and WebSocket upgrades are not
/// exercised by this spike. Each frame is copied into host-owned `Bytes`
/// before hyper sees it: hyper can keep a data frame after the body future is
/// dropped, and a worker-owned `Bytes` would otherwise call a drop vtable in
/// the unloaded DLL.
struct GenerationBody {
    inner: Body,
    _generation: Arc<Generation>,
}

impl HttpBody for GenerationBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();
        match Pin::new(&mut this.inner).poll_frame(cx) {
            Poll::Ready(Some(Ok(frame))) => Poll::Ready(Some(Ok(host_owned_frame(frame)))),
            other => other,
        }
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

#[derive(Clone)]
struct Journal {
    generation: u64,
    state: String,
    reloads: u64,
    failures: u64,
    last_error: Option<String>,
    last_reload_ms: Option<u64>,
    last_build_ms: Option<u64>,
    last_stage_ms: Option<u64>,
    last_load_ms: Option<u64>,
    source_stamp: Option<u64>,
    framework_stamp: u64,
    last_success_unix_ms: Option<u64>,
    route_count: usize,
    route_fingerprint: Option<u64>,
    route_changed: bool,
    migrations_applied: usize,
    pid: u32,
    worker_linker: String,
    watch_mode: String,
    watch_events: u64,
    watch_overflows: u64,
    watch_settles: u64,
    watch_skipped: u64,
    watch_coalesced: u64,
    watch_last_settle_ms: Option<u64>,
    health_path: String,
    health_checks: u64,
    health_failures: u64,
    last_health_ms: Option<u64>,
    drain_warnings: u64,
    pinned_since_unix_ms: Option<u64>,
}

impl Journal {
    fn serving(
        generation: u64,
        source_stamp: u64,
        framework_stamp: u64,
        route_count: usize,
        route_fingerprint: u64,
        migrations_applied: usize,
        settings: &Settings,
    ) -> Self {
        Self {
            generation,
            state: "serving".to_string(),
            reloads: 0,
            failures: 0,
            last_error: None,
            last_reload_ms: None,
            last_build_ms: None,
            last_stage_ms: None,
            last_load_ms: None,
            source_stamp: Some(source_stamp),
            framework_stamp,
            last_success_unix_ms: Some(unix_ms()),
            route_count,
            route_fingerprint: Some(route_fingerprint),
            route_changed: false,
            migrations_applied,
            pid: std::process::id(),
            worker_linker: settings.worker_linker.label().to_string(),
            watch_mode: settings.watch_mode.clone(),
            watch_events: 0,
            watch_overflows: 0,
            watch_settles: 0,
            watch_skipped: 0,
            watch_coalesced: 0,
            watch_last_settle_ms: None,
            health_path: settings.health_path.clone(),
            health_checks: 0,
            health_failures: 0,
            last_health_ms: None,
            drain_warnings: 0,
            pinned_since_unix_ms: None,
        }
    }
}

/// The drain watchdog's memory: when the current pinned generation appeared
/// and whether it has already warned. Kept out of `Journal` so status polling
/// cannot reset it.
#[derive(Default)]
struct DrainState {
    since_unix_ms: Option<u64>,
    warned: bool,
}

struct Hot {
    generation: ArcSwap<Generation>,
    canary: ArcSwapOption<Generation>,
    canary_mode: bool,
    services: AppServices,
    workspace: PathBuf,
    package: String,
    journal: Mutex<Journal>,
    live_generations: Arc<AtomicU64>,
    /// Worker libraries loaded by this process, including quarantined and
    /// canary candidates. Initialized to 1 after `Hot::load` loads startup.
    loaded_generations: AtomicU64,
    framework_stamp: u64,
    settings: Settings,
    built_source: SourceTree,
    drain: Mutex<DrainState>,
    /// Tests arm this through `/__hot/__test/health-fail` (only mounted with
    /// `HOTSPIKE_TEST_HOOKS=1`) to prove a failed promotion leaves the
    /// candidate and primary intact.
    test_health_fail: AtomicBool,
    /// Requests currently inside the worker router. The harness mirrors this
    /// to a test-only file (`HOTSPIKE_TEST_IN_FLIGHT_FILE`) so it can wait for
    /// a blocking handler without another HTTP request on a small runtime.
    worker_in_flight: AtomicU64,
    /// Test-only file mirror of `worker_in_flight` (`HOTSPIKE_TEST_IN_FLIGHT_FILE`).
    /// A blocking worker handler can occupy every free Tokio worker; an HTTP
    /// test hook would then stall even though the handler has already started.
    test_in_flight_file: Option<InFlightFile>,
}

/// Test-only mirror of `worker_in_flight` to a file. The mutex serializes
/// writes so the file cannot be left stale by two request threads finishing
/// out of order.
struct InFlightFile {
    path: PathBuf,
    lock: Mutex<()>,
}

impl InFlightFile {
    fn new(path: PathBuf) -> Self {
        let _ = std::fs::write(&path, "0");
        Self {
            path,
            lock: Mutex::new(()),
        }
    }

    fn publish(&self, count: impl FnOnce() -> u64) {
        let _guard = self
            .lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _ = std::fs::write(&self.path, count().to_string());
    }
}

/// Decrements the worker request count on every exit path, including a dropped
/// request future.
struct InFlightGuard<'a>(&'a Hot);

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        self.0.worker_in_flight.fetch_sub(1, Ordering::Relaxed);
        self.0.publish_in_flight();
    }
}

impl Hot {
    async fn load(
        workspace: &Path,
        package: &str,
        services: AppServices,
        settings: Settings,
        built_source: SourceTree,
    ) -> Result<Self, String> {
        clean_staging(workspace);
        let framework_stamp = framework_stamp(workspace);
        let live_generations = Arc::new(AtomicU64::new(0));
        let path = stage_dylib(workspace, package)?;
        let generation = match load_generation(
            &path,
            services.clone(),
            live_generations.clone(),
            built_source.stamp,
            settings.allow_destructive_migrations,
        )
        .await
        {
            Ok(generation) => generation,
            Err(error) => {
                let _ = std::fs::remove_file(&path);
                return Err(error);
            }
        };
        let route_count = generation.route_count;
        let route_fingerprint = generation.route_fingerprint;
        let migrations_applied = generation.migrations_applied;
        let test_in_flight_file = std::env::var_os("HOTSPIKE_TEST_IN_FLIGHT_FILE")
            .map(PathBuf::from)
            .map(InFlightFile::new);
        Ok(Self {
            generation: ArcSwap::from_pointee(generation),
            canary: ArcSwapOption::empty(),
            canary_mode: std::env::var("HOTSPIKE_CANARY").as_deref() == Ok("1"),
            services,
            workspace: workspace.to_path_buf(),
            package: package.to_string(),
            journal: Mutex::new(Journal::serving(
                1,
                built_source.stamp,
                framework_stamp,
                route_count,
                route_fingerprint,
                migrations_applied,
                &settings,
            )),
            live_generations,
            loaded_generations: AtomicU64::new(1),
            framework_stamp,
            settings,
            built_source,
            drain: Mutex::new(DrainState::default()),
            test_health_fail: AtomicBool::new(false),
            worker_in_flight: AtomicU64::new(0),
            test_in_flight_file,
        })
    }

    fn publish_in_flight(&self) {
        if let Some(file) = &self.test_in_flight_file {
            file.publish(|| self.worker_in_flight.load(Ordering::Relaxed));
        }
    }

    fn source_root(&self) -> PathBuf {
        self.workspace.join("handlers/src")
    }

    fn pinned_generations(&self) -> u64 {
        let canary = if self.canary.load_full().is_some() {
            1
        } else {
            0
        };
        self.live_generations
            .load(Ordering::Relaxed)
            .saturating_sub(1 + canary)
    }

    /// First observation of a pinned generation starts the drain clock; the
    /// status exposes it and the supervisor bound acts on it.
    fn mark_pinned(&self) -> u64 {
        let mut drain = self.drain.lock().unwrap();
        let since = *drain.since_unix_ms.get_or_insert_with(unix_ms);
        drop(drain);
        self.journal.lock().unwrap().pinned_since_unix_ms = Some(since);
        since
    }

    fn clear_pinned(&self) {
        let mut drain = self.drain.lock().unwrap();
        let had = drain.since_unix_ms.take().is_some();
        drain.warned = false;
        drop(drain);
        if had {
            self.journal.lock().unwrap().pinned_since_unix_ms = None;
        }
    }

    fn note_drain_warning(&self, elapsed_ms: u64) {
        let mut drain = self.drain.lock().unwrap();
        if drain.warned {
            return;
        }
        drain.warned = true;
        drop(drain);
        {
            let mut journal = self.journal.lock().unwrap();
            journal.drain_warnings = journal.drain_warnings.saturating_add(1);
        }
        eprintln!(
            "worker generation still pinned after {elapsed_ms} ms; a long-lived request holds the old image (HOTSPIKE_DRAIN_KILL_MS bounds this)"
        );
    }

    fn note_watch_event(&self, overflow: bool) {
        let mut journal = self.journal.lock().unwrap();
        journal.watch_events = journal.watch_events.saturating_add(1);
        if overflow {
            journal.watch_overflows = journal.watch_overflows.saturating_add(1);
        }
    }

    fn note_settle(&self, elapsed: Duration) {
        let mut journal = self.journal.lock().unwrap();
        journal.watch_settles = journal.watch_settles.saturating_add(1);
        journal.watch_last_settle_ms = Some(duration_ms(elapsed));
    }

    fn note_watch_skipped(&self) {
        let mut journal = self.journal.lock().unwrap();
        journal.watch_skipped = journal.watch_skipped.saturating_add(1);
    }

    /// A save scanned back to the tree the running generation was built from.
    /// If a newer edit failed after that generation landed, the journal can be
    /// left in `failed` while the disk and the serving library already agree.
    /// Clear only that exact case: a failed build of different content must
    /// keep the error until a successful reload replaces it.
    fn reconcile_skipped(&self, source_stamp: u64) {
        let mut journal = self.journal.lock().unwrap();
        if failure_is_stale(&journal.state, journal.source_stamp, source_stamp) {
            journal.state = "serving".to_string();
            journal.last_error = None;
        }
    }

    fn note_coalesced(&self) {
        let mut journal = self.journal.lock().unwrap();
        journal.watch_coalesced = journal.watch_coalesced.saturating_add(1);
    }

    fn set_watch_mode(&self, mode: String) {
        self.journal.lock().unwrap().watch_mode = mode;
    }

    fn record_health(&self, elapsed: Duration) {
        let mut journal = self.journal.lock().unwrap();
        journal.health_checks = journal.health_checks.saturating_add(1);
        journal.last_health_ms = Some(duration_ms(elapsed));
    }

    fn record_health_failure(&self, elapsed: Duration) {
        let mut journal = self.journal.lock().unwrap();
        journal.health_checks = journal.health_checks.saturating_add(1);
        journal.health_failures = journal.health_failures.saturating_add(1);
        journal.last_health_ms = Some(duration_ms(elapsed));
    }

    /// A promotion was refused: the primary still serves, so the state stays
    /// `canary_ready`, but the failure and its reason must be visible.
    fn record_promotion_failure(&self, error: &str) {
        let mut journal = self.journal.lock().unwrap();
        journal.failures = journal.failures.saturating_add(1);
        journal.last_error = Some(error.to_string());
    }

    /// A generation that loaded but failed its probe never becomes primary:
    /// the old one is untouched and the journal says exactly which route and
    /// status failed. Dropping the candidate unloads it and stages nothing.
    fn record_quarantine(
        &self,
        error: &str,
        reload: Duration,
        build: Duration,
        stage: Duration,
        load: Duration,
        health: Duration,
    ) {
        self.record_failure(error, reload, Some(build), Some(stage), Some(load));
        let mut journal = self.journal.lock().unwrap();
        journal.state = "quarantined".to_string();
        journal.health_checks = journal.health_checks.saturating_add(1);
        journal.health_failures = journal.health_failures.saturating_add(1);
        journal.last_health_ms = Some(duration_ms(health));
    }

    fn begin_reload(&self) {
        let mut journal = self.journal.lock().unwrap();
        journal.state = "building".to_string();
        journal.last_error = None;
        journal.last_reload_ms = None;
        journal.last_build_ms = None;
        journal.last_stage_ms = None;
        journal.last_load_ms = None;
    }

    fn set_phase(&self, phase: &str) {
        self.journal.lock().unwrap().state = phase.to_string();
    }

    fn record_failure(
        &self,
        error: &str,
        reload: Duration,
        build: Option<Duration>,
        stage: Option<Duration>,
        load: Option<Duration>,
    ) {
        let mut journal = self.journal.lock().unwrap();
        journal.state = "failed".to_string();
        journal.last_error = Some(error.to_string());
        journal.failures = journal.failures.saturating_add(1);
        journal.last_reload_ms = Some(duration_ms(reload));
        if build.is_some() {
            journal.last_build_ms = build.map(duration_ms);
        }
        if stage.is_some() {
            journal.last_stage_ms = stage.map(duration_ms);
        }
        if load.is_some() {
            journal.last_load_ms = load.map(duration_ms);
        }
    }

    fn record_success(
        &self,
        reload: Duration,
        build: Duration,
        stage: Duration,
        load: Duration,
        route_count: usize,
        route_fingerprint: u64,
        migrations_applied: usize,
        source_stamp: u64,
    ) -> bool {
        let mut journal = self.journal.lock().unwrap();
        let routes_changed = journal.route_fingerprint != Some(route_fingerprint);
        journal.generation = journal.generation.saturating_add(1);
        journal.state = "serving".to_string();
        journal.reloads = journal.reloads.saturating_add(1);
        journal.last_error = None;
        journal.last_reload_ms = Some(duration_ms(reload));
        journal.last_build_ms = Some(duration_ms(build));
        journal.last_stage_ms = Some(duration_ms(stage));
        journal.last_load_ms = Some(duration_ms(load));
        journal.source_stamp = Some(source_stamp);
        journal.last_success_unix_ms = Some(unix_ms());
        journal.route_count = route_count;
        journal.route_fingerprint = Some(route_fingerprint);
        journal.route_changed = routes_changed;
        journal.migrations_applied = migrations_applied;
        routes_changed
    }

    /// A canary load keeps the primary generation serving. It is a complete
    /// generation (router, library, staged file) but is not promoted until an
    /// operator asks; a failed candidate therefore cannot take the site down.
    /// A canary is loaded but the primary is still serving, so the journal's
    /// source stamp must not move until the candidate is promoted. The
    /// candidate's stamp lives on its `Generation` and is applied by
    /// `record_promote`; a rollback leaves the primary's stamp untouched.
    fn record_canary_success(
        &self,
        reload: Duration,
        build: Duration,
        stage: Duration,
        load: Duration,
    ) {
        let mut journal = self.journal.lock().unwrap();
        journal.state = "canary_ready".to_string();
        journal.reloads = journal.reloads.saturating_add(1);
        journal.last_error = None;
        journal.last_reload_ms = Some(duration_ms(reload));
        journal.last_build_ms = Some(duration_ms(build));
        journal.last_stage_ms = Some(duration_ms(stage));
        journal.last_load_ms = Some(duration_ms(load));
        journal.last_success_unix_ms = Some(unix_ms());
    }

    fn record_promote(
        &self,
        route_count: usize,
        route_fingerprint: u64,
        migrations_applied: usize,
        source_stamp: u64,
    ) {
        let mut journal = self.journal.lock().unwrap();
        let routes_changed = journal.route_fingerprint != Some(route_fingerprint);
        journal.generation = journal.generation.saturating_add(1);
        journal.state = "serving".to_string();
        journal.last_error = None;
        journal.route_count = route_count;
        journal.route_fingerprint = Some(route_fingerprint);
        journal.route_changed = routes_changed;
        journal.migrations_applied = migrations_applied;
        journal.source_stamp = Some(source_stamp);
        journal.last_success_unix_ms = Some(unix_ms());
    }

    fn record_rollback(&self) {
        let mut journal = self.journal.lock().unwrap();
        journal.state = "serving".to_string();
        journal.last_error = None;
        journal.last_success_unix_ms = Some(unix_ms());
    }

    fn note_restart_required(&self) {
        let mut journal = self.journal.lock().unwrap();
        if journal.last_error.as_deref() != Some(RESTART_REQUIRED) {
            journal.state = "restart_required".to_string();
            journal.last_error = Some(RESTART_REQUIRED.to_string());
            journal.failures = journal.failures.saturating_add(1);
        }
    }

    async fn reload(&self, source_stamp: u64) -> Result<(), String> {
        if generation_limit_reached(
            self.loaded_generations.load(Ordering::Relaxed),
            self.settings.max_generations,
        ) {
            eprintln!(
                "worker generation limit {} reached; restarting the host (HOTSPIKE_MAX_GENERATIONS=0 disables this bound)",
                self.settings.max_generations
            );
            std::process::exit(RESTART_EXIT);
        }
        self.begin_reload();
        let reload_started = std::time::Instant::now();
        if framework_stamp(&self.workspace) != self.framework_stamp {
            let error = RESTART_REQUIRED.to_string();
            self.record_failure(&error, reload_started.elapsed(), None, None, None);
            return Err(error);
        }

        let workspace = self.workspace.clone();
        let package = self.package.clone();
        let linker = self.settings.worker_linker.clone();
        let build_started = std::time::Instant::now();
        let built = tokio::task::spawn_blocking(move || build(&workspace, &package, &linker)).await;
        let built = match built {
            Ok(result) => result,
            Err(error) => Err(format!("worker build task failed: {error}")),
        };
        if let Err(error) = built {
            self.record_failure(
                &error,
                reload_started.elapsed(),
                Some(build_started.elapsed()),
                None,
                None,
            );
            return Err(error);
        }
        // The harness reads this line to report the watcher's build interval,
        // separately from the standalone cargo benchmark and the full reload.
        println!("worker build {} ms", build_started.elapsed().as_millis());
        let build_elapsed = build_started.elapsed();

        // A build can update Cargo.lock (for example when the worker adds a
        // dependency); that changes the framework fingerprint after the
        // pre-build check, so check again before loading.
        if framework_stamp(&self.workspace) != self.framework_stamp {
            let error = RESTART_REQUIRED.to_string();
            self.record_failure(
                &error,
                reload_started.elapsed(),
                Some(build_elapsed),
                None,
                None,
            );
            return Err(error);
        }

        self.set_phase("staging");
        let stage_started = std::time::Instant::now();
        let path = match stage_dylib(&self.workspace, &self.package) {
            Ok(path) => path,
            Err(error) => {
                self.record_failure(
                    &error,
                    reload_started.elapsed(),
                    Some(build_elapsed),
                    Some(stage_started.elapsed()),
                    None,
                );
                return Err(error);
            }
        };
        println!("worker stage {} ms", stage_started.elapsed().as_millis());
        let stage_elapsed = stage_started.elapsed();

        self.set_phase("loading");
        // Count before the call: a failed load can still have mapped an image
        // (an ABI refusal loads before it checks), and a quarantined or canary
        // worker stays retained on Linux/macOS. Over-counting a file that
        // failed to open is safe for a memory bound.
        self.loaded_generations.fetch_add(1, Ordering::Relaxed);
        let load_started = std::time::Instant::now();
        let generation = match load_generation(
            &path,
            self.services.clone(),
            self.live_generations.clone(),
            source_stamp,
            self.settings.allow_destructive_migrations,
        )
        .await
        {
            Ok(generation) => generation,
            Err(error) => {
                let _ = std::fs::remove_file(&path);
                self.record_failure(
                    &error,
                    reload_started.elapsed(),
                    Some(build_elapsed),
                    Some(stage_elapsed),
                    Some(load_started.elapsed()),
                );
                return Err(error);
            }
        };
        // Health gate before promotion. The probe goes through the candidate's
        // own router, not the hot host's app router (which would serve the old
        // generation). A candidate that loads but cannot answer its read-only
        // route is quarantined: dropped, journaled, old generation untouched.
        let health_started = std::time::Instant::now();
        let health = health_probe(
            &generation.router,
            &self.settings.health_path,
            self.settings.health_timeout,
            false,
        )
        .await;
        let health_elapsed = health_started.elapsed();
        match health {
            Ok(status) if (200..300).contains(&status) => self.record_health(health_elapsed),
            Ok(status) => {
                let error = format!(
                    "pre-promotion health check failed: GET {} returned {status}; kept the previous generation",
                    self.settings.health_path
                );
                self.record_quarantine(
                    &error,
                    reload_started.elapsed(),
                    build_elapsed,
                    stage_elapsed,
                    load_started.elapsed(),
                    health_elapsed,
                );
                return Err(error);
            }
            Err(detail) => {
                let error = format!(
                    "pre-promotion health check failed: {detail}; kept the previous generation"
                );
                self.record_quarantine(
                    &error,
                    reload_started.elapsed(),
                    build_elapsed,
                    stage_elapsed,
                    load_started.elapsed(),
                    health_elapsed,
                );
                return Err(error);
            }
        }

        if self.canary_mode {
            self.canary.store(Some(Arc::new(generation)));
            self.record_canary_success(
                reload_started.elapsed(),
                build_elapsed,
                stage_elapsed,
                load_started.elapsed(),
            );
            println!("worker canary ready; primary generation still serving");
            return Ok(());
        }

        let route_count = generation.route_count;
        let route_fingerprint = generation.route_fingerprint;
        let migrations_applied = generation.migrations_applied;
        self.generation.store(Arc::new(generation));
        println!("worker load {} ms", load_started.elapsed().as_millis());
        let routes_changed = self.record_success(
            reload_started.elapsed(),
            build_elapsed,
            stage_elapsed,
            load_started.elapsed(),
            route_count,
            route_fingerprint,
            migrations_applied,
            source_stamp,
        );
        if routes_changed {
            eprintln!(
                "worker route table changed: {route_count} route(s), fingerprint {route_fingerprint:016x}"
            );
        }
        Ok(())
    }

    async fn handle(&self, request: Request) -> Response {
        // Canary traffic is explicit: an ordinary request never reaches a
        // candidate until it is promoted. If no candidate exists, the header
        // is ignored and the primary serves, which keeps the dev loop simple.
        let wants_canary = request
            .headers()
            .get("x-hotspike-canary")
            .and_then(|value| value.to_str().ok())
            .map(|value| value == "1" || value.eq_ignore_ascii_case("true"))
            .unwrap_or(false);
        let generation = if wants_canary {
            self.canary
                .load_full()
                .unwrap_or_else(|| self.generation.load_full())
        } else {
            self.generation.load_full()
        };
        let mut router = generation.router.clone();
        self.worker_in_flight.fetch_add(1, Ordering::Relaxed);
        let _in_flight = InFlightGuard(self);
        self.publish_in_flight();

        // This catches a host-side panic in iron's own code. A panic in the
        // worker is a foreign exception to this runtime and cannot be caught
        // across the dylib boundary; worker code must catch its own (see
        // /boom). The host catch is deliberately kept for host panics only.
        let result = AssertUnwindSafe(router.call(request)).catch_unwind().await;

        let response = match result {
            Ok(response) => response.unwrap(),
            Err(_) => {
                drop(router);
                drop(generation);
                return Response::builder()
                    .status(500)
                    .body(Body::from("host-side request panic"))
                    .unwrap();
            }
        };

        let (mut parts, body) = response.into_parts();
        // Drop every value that may carry a worker DLL vtable while the
        // generation still pins the library; hyper only sees host-owned bytes.
        parts.headers = host_owned_headers(&parts.headers);
        parts.extensions.clear();
        drop(router);

        // Keep the generation alive until the last body frame is consumed.
        // Field order in GenerationBody drops the worker body before the
        // generation, so no worker code runs after the library unloads.
        let body = Body::new(GenerationBody {
            inner: body,
            _generation: generation,
        });
        Response::from_parts(parts, body)
    }
}

async fn serve(State(hot): State<Arc<Hot>>, request: Request) -> Response {
    hot.handle(request).await
}

/// The applied-migration ledger from the shared database, not just a count.
/// This is the same `_iron_migrations` table iron uses for rollback history.
async fn migration_ledger(State(hot): State<Arc<Hot>>) -> Response {
    match Migrator::new(Vec::new()).history(&hot.services.db).await {
        Ok(rows) => {
            let entries: Vec<Value> = rows
                .into_iter()
                .map(|(version, name)| json!({"version": version, "name": name}))
                .collect();
            Json(json!({"migrations": entries})).into_response()
        }
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("could not read the migration ledger: {error}\n"),
        )
            .into_response(),
    }
}

async fn promote(State(hot): State<Arc<Hot>>) -> Response {
    // The load-time probe can be minutes old. Probe the candidate again just
    // before the pointer swap; a candidate that went unhealthy while waiting
    // stays un-promoted and can still be rolled back.
    let Some(probed) = hot.canary.load_full() else {
        return (StatusCode::CONFLICT, "no canary generation is ready\n").into_response();
    };
    let probe_started = std::time::Instant::now();
    match health_probe(
        &probed.router,
        &hot.settings.health_path,
        hot.settings.health_timeout,
        hot.test_health_fail.load(Ordering::Relaxed),
    )
    .await
    {
        Ok(status) if (200..300).contains(&status) => {
            hot.record_health(probe_started.elapsed());
        }
        Ok(status) => {
            hot.record_health_failure(probe_started.elapsed());
            let error = format!(
                "canary health check failed: GET {} returned {status}; candidate kept, not promoted",
                hot.settings.health_path
            );
            hot.record_promotion_failure(&error);
            return (StatusCode::SERVICE_UNAVAILABLE, format!("{error}\n")).into_response();
        }
        Err(detail) => {
            hot.record_health_failure(probe_started.elapsed());
            let error =
                format!("canary health check failed: {detail}; candidate kept, not promoted");
            hot.record_promotion_failure(&error);
            return (StatusCode::SERVICE_UNAVAILABLE, format!("{error}\n")).into_response();
        }
    }
    let Some(candidate) = hot.canary.swap(None) else {
        return (StatusCode::CONFLICT, "no canary generation is ready\n").into_response();
    };
    if !Arc::ptr_eq(&candidate, &probed) {
        // A reload replaced the candidate while the probe ran. Put the newer
        // one back and make the operator retry after a fresh probe.
        // Only restore if the slot is still empty; a reload or rollback may
        // have acted while the probe ran, and an unconditional store would
        // clobber that newer decision.
        let _ = hot
            .canary
            .compare_and_swap(&None::<Arc<Generation>>, Some(candidate));
        return (
            StatusCode::CONFLICT,
            "the canary changed during the health check; retry\n",
        )
            .into_response();
    }
    let route_count = candidate.route_count;
    let route_fingerprint = candidate.route_fingerprint;
    let migrations_applied = candidate.migrations_applied;
    let source_stamp = candidate.source_stamp;
    hot.generation.store(candidate);
    hot.record_promote(
        route_count,
        route_fingerprint,
        migrations_applied,
        source_stamp,
    );
    (StatusCode::OK, "canary promoted\n").into_response()
}

/// Test-only, mounted only with `HOTSPIKE_TEST_HOOKS=1`. Arms a forced health
/// failure so the promotion-refusal path can be exercised without corrupting
/// the database.
async fn test_health_fail(State(hot): State<Arc<Hot>>) -> Response {
    hot.test_health_fail.store(true, Ordering::Relaxed);
    (StatusCode::OK, "promotion health failure armed\n").into_response()
}

async fn rollback(State(hot): State<Arc<Hot>>) -> Response {
    let Some(candidate) = hot.canary.swap(None) else {
        return (StatusCode::CONFLICT, "no canary generation is ready\n").into_response();
    };
    drop(candidate);
    hot.record_rollback();
    (StatusCode::OK, "canary rolled back\n").into_response()
}

async fn status(State(hot): State<Arc<Hot>>) -> String {
    status::snapshot(&hot).text()
}

async fn status_json(State(hot): State<Arc<Hot>>) -> Json<StatusView> {
    Json(status::snapshot(&hot))
}

fn duration_ms(duration: Duration) -> u64 {
    duration.as_millis().min(u64::MAX as u128) as u64
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u64::MAX as u128) as u64
}

/// Requests one route through a freshly loaded generation's own router. The
/// request never touches the listener, so the probe cannot be confused with
/// real traffic and does not depend on the host's fallback state.
async fn health_probe(
    router: &Router,
    path: &str,
    timeout: Duration,
    force_fail: bool,
) -> Result<u16, String> {
    if force_fail {
        return Err("test hook forced a promotion health failure".to_string());
    }
    let request = Request::builder()
        .method("GET")
        .uri(path)
        .body(Body::empty())
        .map_err(|error| format!("GET {path}: could not build the request: {error}"))?;
    let mut router = router.clone();
    match tokio::time::timeout(timeout, router.call(request)).await {
        Ok(Ok(response)) => {
            let status = response.status().as_u16();
            drop(response);
            Ok(status)
        }
        Ok(Err(error)) => Err(format!("GET {path}: {error}")),
        Err(_) => Err(format!(
            "GET {path}: no response within {} ms",
            duration_ms(timeout)
        )),
    }
}

/// A skipped save is a successful recovery only when it is the same source the
/// failed build saw. A different tree must not clear the failure.
fn failure_is_stale(state: &str, journal_stamp: Option<u64>, source_stamp: u64) -> bool {
    state == "failed" && journal_stamp == Some(source_stamp)
}

/// Refuse pending migrations that drop or rewrite columns/tables unless the
/// operator opted in. The dry run builds a `Schema` operation list by calling
/// each pending migration function once; the functions must be pure, because
/// `application.migrate()` calls them again. Reading the applied versions may
/// create the `_iron_migrations` bookkeeping table, so this is not a zero-write
/// path, but it runs no migration and changes no application schema.
/// Already-applied versions are skipped so a historical destructive migration
/// does not block every later reload.
///
/// This covers host and worker migrations alike, and it runs before a canary
/// is offered: a candidate can no longer destroy shared data on load.
async fn migration_fence(application: &Application, allow_destructive: bool) -> Result<(), String> {
    let migrations = application.migrations();
    if migrations.is_empty() || allow_destructive {
        // With the opt-in there is nothing to refuse, so skip the dry-run and
        // let `migrate()` execute each function exactly once.
        return Ok(());
    }
    let applied = Migrator::new(migrations.to_vec())
        .applied_versions(application.database())
        .await
        .map_err(|error| format!("could not read the migration ledger: {error}"))?;
    let mut blocked = Vec::new();
    for migration in migrations
        .iter()
        .filter(|migration| !applied.contains(&migration.version))
    {
        let mut schema = Schema::new();
        (migration.run)(&mut schema);
        let operations: Vec<String> = schema
            .operations()
            .iter()
            .filter_map(destructive_operation)
            .collect();
        if !operations.is_empty() {
            blocked.push(format!(
                "{} {} [{}]",
                migration.version,
                migration.name,
                operations.join(", ")
            ));
        }
    }
    if blocked.is_empty() {
        return Ok(());
    }
    Err(format!(
        "refusing pending destructive migration(s): {}; set HOTSPIKE_ALLOW_DESTRUCTIVE_MIGRATIONS=1 to apply",
        blocked.join("; ")
    ))
}

fn build(workspace: &Path, package: &str, linker: &WorkerLinker) -> Result<(), String> {
    let mut command = std::process::Command::new("cargo");
    command
        .args(["build", "-p", package, "--lib"])
        .current_dir(workspace);
    // Apply the policy per command rather than mutating the host's own
    // environment: the status label is then the truth for every build, and a
    // hand-started host behaves exactly like one the harness launched.
    linker.apply(&mut command);
    // Prove the value reached the command rather than only the status label.
    // `get_envs` lists what this Command will pass to cargo, so deleting the
    // apply call makes this line say "system default".
    let applied = command.get_envs().find_map(|(key, value)| {
        if key == OsStr::new(linker::WORKER_LINKER_ENV) {
            value
        } else {
            None
        }
    });
    println!(
        "worker build linker {}",
        applied
            .and_then(|value| Path::new(value).file_name())
            .and_then(|name| name.to_str())
            .unwrap_or("system default")
    );
    let output = command
        .output()
        .map_err(|error| format!("could not run cargo: {error}"))?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).into_owned());
    }
    Ok(())
}

fn clean_staging(workspace: &Path) {
    let staging = workspace.join("target/hot");
    let Ok(entries) = std::fs::read_dir(&staging) else {
        return;
    };
    for entry in entries.flatten() {
        let _ = std::fs::remove_file(entry.path());
    }
}

fn dylib_path(workspace: &Path, package: &str) -> PathBuf {
    workspace.join("target/debug").join(dylib_name(package))
}

/// The file name cargo gives a cdylib on this platform: `handlers.dll` on
/// Windows, `libhandlers.so` on Linux, `libhandlers.dylib` on macOS.
fn dylib_name(package: &str) -> String {
    platform_dylib_name(
        package,
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX,
    )
}

/// The naming rule itself, parameterised so a test can check all three
/// platforms from whichever one is running.
fn platform_dylib_name(package: &str, prefix: &str, suffix: &str) -> String {
    format!("{prefix}{}{suffix}", package.replace('-', "_"))
}

fn stage_dylib(workspace: &Path, package: &str) -> Result<PathBuf, String> {
    let source = dylib_path(workspace, package);
    if !source.is_file() {
        return Err(format!("worker library is missing: {}", source.display()));
    }
    let staging = workspace.join("target/hot");
    std::fs::create_dir_all(&staging)
        .map_err(|error| format!("could not create {}: {error}", staging.display()))?;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let target = staging.join(format!(
        "{}{}-{stamp}{}",
        std::env::consts::DLL_PREFIX,
        package.replace('-', "_"),
        std::env::consts::DLL_SUFFIX
    ));
    std::fs::copy(&source, &target)
        .map_err(|error| format!("could not stage {}: {error}", source.display()))?;
    Ok(target)
}

async fn load_generation(
    path: &Path,
    services: AppServices,
    live_generations: Arc<AtomicU64>,
    source_stamp: u64,
    allow_destructive_migrations: bool,
) -> Result<Generation, String> {
    unsafe {
        let load_started = std::time::Instant::now();
        let library = Library::new(path)
            .map_err(|error| format!("could not load {}: {error}", path.display()))?;
        println!("worker library {} ms", load_started.elapsed().as_millis());

        // Refuse a worker built against a different iron before calling any of
        // its exported code. `Library::new` has already mapped the image and
        // may have run DllMain/TLS initializers, so loading local build output
        // is the trust boundary; this check stops a mismatched ABI from being
        // called. The framework fingerprint catches source, Cargo.lock and host
        // changes; this catches a version, feature or compiler-provenance
        // disagreement in the iron crate itself.
        let abi: Symbol<AbiFingerprint> = library
            .get(b"iron_abi_fingerprint")
            .map_err(|error| format!("worker ABI entry point is missing: {error}"))?;
        let worker_abi = abi();
        drop(abi);
        if worker_abi != iron::ABI_FINGERPRINT {
            return Err(format!(
                "worker/host iron ABI mismatch ({worker_abi:#x} vs {:#x}); restart the host",
                iron::ABI_FINGERPRINT
            ));
        }

        let draw: Symbol<DrawRoutes> = library
            .get(b"draw_routes")
            .map_err(|error| format!("worker entry point is missing: {error}"))?;

        // The host owns the whole iron Application: its DB, views, sessions,
        // migrations, timeout and static-file pipeline. The worker only
        // registers routes and migrations. Do not catch a panic around this
        // call: a worker panic is a foreign exception and aborts the process.
        let mut application = Application::from_services(services);
        let draw_started = std::time::Instant::now();
        draw(&mut application);
        println!("worker draw {} ms", draw_started.elapsed().as_millis());
        drop(draw);

        // Worker migrations are registered by draw_routes and run against the
        // host-owned database before this generation starts serving. Inspect
        // the pending ones first: a drop_table/remove_column must never reach
        // the shared database just because a reload compiled.
        migration_fence(&application, allow_destructive_migrations).await?;
        let migrate_started = std::time::Instant::now();
        let applied = application
            .migrate()
            .await
            .map_err(|error| format!("worker migrations failed: {error}"))?;
        let migrations_applied = applied.len();
        println!(
            "worker migrate {} ms ({} applied)",
            migrate_started.elapsed().as_millis(),
            migrations_applied
        );

        // A route-table fingerprint makes a reload's route shape visible in
        // the journal. It is computed before build_router consumes the
        // application, and it covers the same helper/method/path listing the
        // routes command shows.
        let route_count;
        let route_fingerprint;
        {
            let mut hasher = DefaultHasher::new();
            let listing = application.route_table().listing();
            route_count = listing.len();
            for (helper, method, pattern) in listing {
                helper.hash(&mut hasher);
                method.hash(&mut hasher);
                pattern.hash(&mut hasher);
            }
            route_fingerprint = hasher.finish();
        }

        // build_router is host code, so its panics are catchable here and must
        // not kill the watcher task.
        let router_started = std::time::Instant::now();
        let router =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| application.build_router()))
                .map_err(|_| "building the router panicked (host code)".to_string())?;
        println!("worker router {} ms", router_started.elapsed().as_millis());

        live_generations.fetch_add(1, Ordering::Relaxed);
        Ok(Generation {
            router,
            _library: library,
            _staged: StagedFile(path.to_path_buf()),
            live: live_generations,
            route_count,
            route_fingerprint,
            migrations_applied,
            source_stamp,
        })
    }
}

fn hash_path(path: &Path, hasher: &mut DefaultHasher) {
    let Ok(metadata) = std::fs::metadata(path) else {
        return;
    };
    if metadata.is_dir() {
        walk_rs(path, hasher);
        return;
    }
    path.hash(hasher);
    metadata.len().hash(hasher);
    if let Ok(modified) = metadata.modified() {
        modified
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
            .hash(hasher);
    }
}

fn walk_rs(dir: &Path, hasher: &mut DefaultHasher) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            walk_rs(&path, hasher);
            continue;
        }
        if path.extension().and_then(|ext| ext.to_str()) != Some("rs") {
            continue;
        }
        hash_path(&path, hasher);
    }
}

/// Parts that cannot be hot-swapped safely while this host is running: the
/// iron ABI, shared state layout, host code/features and the dependency lock.
/// A change here must restart the host, not load a worker into stale host code.
fn framework_stamp(workspace: &Path) -> u64 {
    let mut hasher = DefaultHasher::new();
    for relative in [
        "Cargo.toml",
        "Cargo.lock",
        "shared/Cargo.toml",
        "shared/src",
        "host/Cargo.toml",
        "host/src",
        "handlers/Cargo.toml",
    ] {
        hash_path(&workspace.join(relative), &mut hasher);
    }
    let framework = workspace.join(FRAMEWORK_CRATE);
    hash_path(&framework.join("src"), &mut hasher);
    hash_path(&framework.join("Cargo.toml"), &mut hasher);
    hash_path(&framework.join("build.rs"), &mut hasher);
    hasher.finish()
}

fn ensure_loopback(address: &str) -> Result<(), String> {
    use std::net::ToSocketAddrs;
    let addrs = address
        .to_socket_addrs()
        .map_err(|error| format!("could not resolve {address}: {error}"))?;
    for addr in addrs {
        if !addr.ip().is_loopback() {
            return Err(format!(
                "refusing to bind {address} ({addr}); set HOTSPIKE_ALLOW_REMOTE=1 only if this untrusted dev host should be reachable over the network"
            ));
        }
    }
    Ok(())
}

/// Polling cadence for platforms without a native directory watch, and for the
/// framework/lock fingerprint everywhere. The framework check hashes a much
/// larger tree and is restart-class, so it stays slow: a manifest edit is still
/// reported in half a second, while idle cost is a fraction of a core.
const SOURCE_POLL: Duration = Duration::from_millis(20);
const FRAMEWORK_POLL: Duration = Duration::from_millis(500);

/// Starts the source watcher. Native notifications are preferred; the polling
/// loop is the fallback when the directory cannot be opened (or on platforms
/// without the notification API), so a failed native watch never disables hot
/// reload.
fn spawn_watcher(hot: Arc<Hot>) {
    let (tx, rx) = tokio::sync::mpsc::channel(64);
    let built = hot.built_source.clone();
    // `HOTSPIKE_WATCH=poll` forces the fallback. It exists so the fallback can
    // be exercised on a machine where native notifications work, and so a
    // native-watch problem can be diagnosed without a rebuild.
    if std::env::var("HOTSPIKE_WATCH").as_deref() == Ok("poll") {
        hot.set_watch_mode("polling (HOTSPIKE_WATCH=poll)".to_string());
        println!("worker watch polling (HOTSPIKE_WATCH=poll)");
        tokio::spawn(watch_polling(hot, built));
        return;
    }
    match watch::spawn_native(&hot.source_root(), tx) {
        Ok(()) => {
            hot.set_watch_mode("native".to_string());
            println!(
                "worker watch native ({}; {} file(s))",
                hot.source_root().display(),
                built.file_count()
            );
            tokio::spawn(watch_native(hot, rx, built));
        }
        Err(reason) => {
            hot.set_watch_mode(format!("polling ({reason})"));
            println!("worker watch polling ({reason})");
            tokio::spawn(watch_polling(hot, built));
        }
    }
}

/// Native path: every notification is assumed to mean "source may have
/// changed". Content decides. Events during the quiet period are absorbed;
/// events during a build stay in the channel and produce at most one more
/// build, because the scan compares against the content the build started from.
async fn watch_native(
    hot: Arc<Hot>,
    mut rx: tokio::sync::mpsc::Receiver<SourceEvent>,
    mut built: SourceTree,
) {
    // The initial build happened before the directory handle existed. Close that
    // gap: if the tree changed in between, the first generation is stale and is
    // rebuilt now rather than waiting for the next edit.
    let caught_up = SourceTree::scan(&hot.source_root());
    if caught_up != built {
        built = caught_up;
        run_reload(&hot, built.stamp).await;
    }
    let mut framework_at = std::time::Instant::now();
    loop {
        tokio::select! {
            _ = tokio::time::sleep(FRAMEWORK_POLL) => {
                if framework_at.elapsed() >= FRAMEWORK_POLL {
                    framework_at = std::time::Instant::now();
                    if framework_stamp(&hot.workspace) != hot.framework_stamp {
                        hot.note_restart_required();
                    }
                }
            }
            event = rx.recv() => {
                let Some(event) = event else {
                    return;
                };
                match event {
                    SourceEvent::Failed(reason) => {
                        hot.set_watch_mode(format!("polling ({reason})"));
                        eprintln!("worker watch fell back to polling: {reason}");
                        watch_polling(hot, built).await;
                        return;
                    }
                    SourceEvent::Overflow => hot.note_watch_event(true),
                    SourceEvent::Changed => hot.note_watch_event(false),
                }

                let mut window = SettleWindow::start();
                loop {
                    if window.ready() {
                        break;
                    }
                    let left = watch::SETTLE_MAX.saturating_sub(window.elapsed());
                    if left.is_zero() {
                        break;
                    }
                    match tokio::time::timeout(watch::SETTLE.min(left), rx.recv()).await {
                        Ok(Some(next)) => {
                            match next {
                                SourceEvent::Overflow => hot.note_watch_event(true),
                                SourceEvent::Changed => hot.note_watch_event(false),
                                SourceEvent::Failed(reason) => {
                                    hot.set_watch_mode(format!("polling ({reason})"));
                                    eprintln!("worker watch fell back to polling: {reason}");
                                    watch_polling(hot, built).await;
                                    return;
                                }
                            }
                            hot.note_coalesced();
                            window.touch();
                        }
                        // The sender only disappears if the watch thread died;
                        // the polling loop keeps the feature alive.
                        Ok(None) => {
                            hot.set_watch_mode(
                                "polling (the native watch thread ended)".to_string(),
                            );
                            watch_polling(hot, built).await;
                            return;
                        }
                        Err(_) => break,
                    }
                }
                hot.note_settle(window.elapsed());

                let scanned = SourceTree::scan(&hot.source_root());
                if scanned == built {
                    // Metadata changed without content changing, or a burst
                    // landed on content that is already loaded.
                    hot.note_watch_skipped();
                    hot.reconcile_skipped(scanned.stamp);
                    continue;
                }
                let changed = scanned.differences(&built);
                built = scanned;
                println!("worker source changed ({changed} file(s))");
                run_reload(&hot, built.stamp).await;
            }
        }
    }
}

/// Polling fallback for Linux/macOS and for a Windows directory that cannot
/// be opened. A metadata stamp is the idle check; content is hashed only when
/// it moves, so the fallback keeps the old poll's idle cost while still using
/// content (not timestamps) to decide whether a reload is worth a build.
async fn watch_polling(hot: Arc<Hot>, mut built: SourceTree) {
    // The pre-build scan is the baseline. Reconcile once before taking the
    // first metadata snapshot: an edit during startup would otherwise be
    // folded into that snapshot and short-circuit the metadata check forever
    // (the native loop does the same catch-up).
    let caught_up = SourceTree::scan(&hot.source_root());
    if caught_up != built {
        built = caught_up;
        run_reload(&hot, built.stamp).await;
    }
    let mut meta = watch::metadata_stamp(&hot.source_root());
    let mut framework_at = std::time::Instant::now();
    loop {
        tokio::time::sleep(SOURCE_POLL).await;
        if framework_at.elapsed() >= FRAMEWORK_POLL {
            framework_at = std::time::Instant::now();
            if framework_stamp(&hot.workspace) != hot.framework_stamp {
                hot.note_restart_required();
                continue;
            }
        }
        let current_meta = watch::metadata_stamp(&hot.source_root());
        if current_meta == meta {
            continue;
        }
        meta = current_meta;
        let scanned = SourceTree::scan(&hot.source_root());
        if scanned == built {
            hot.note_watch_skipped();
            hot.reconcile_skipped(scanned.stamp);
            continue;
        }
        built = scanned;
        run_reload(&hot, built.stamp).await;
        // A build does not stop the editor. Reconcile content against the tree
        // the build started from before taking a new metadata baseline: the old
        // code reset the baseline immediately after the build, which folded
        // edits made during the build into it and lost them until the next save.
        // The baseline is taken before each scan, so a write after the scan
        // still moves the next tick's metadata.
        loop {
            let meta_now = watch::metadata_stamp(&hot.source_root());
            let after = SourceTree::scan(&hot.source_root());
            if after == built {
                meta = meta_now;
                break;
            }
            // A burst of saves can outlast one build. Wait for the quiet
            // period before the follow-up build so intermediate trees are
            // collapsed into one build, matching the native watcher's rule.
            let mut latest = after;
            let mut window = watch::SettleWindow::start();
            let mut last_meta = meta_now;
            while !window.ready() {
                tokio::time::sleep(SOURCE_POLL).await;
                let next_meta = watch::metadata_stamp(&hot.source_root());
                if next_meta == last_meta {
                    continue;
                }
                last_meta = next_meta;
                let next = SourceTree::scan(&hot.source_root());
                if next != latest {
                    latest = next;
                    window.touch();
                }
            }
            built = latest;
            run_reload(&hot, built.stamp).await;
        }
    }
}

async fn run_reload(hot: &Hot, source_stamp: u64) {
    match hot.reload(source_stamp).await {
        Ok(()) => println!("reloaded worker"),
        Err(error) => eprintln!("worker reload failed:\n{error}"),
    }
}

/// Bounds a generation that refuses to drain. Unloading is not optional on
/// Windows: a mapped image with a live request cannot be deleted, so the only
/// safe remedy for a permanently pinned generation is a process restart. The
/// watchdog reports first and exits with a restart-request status at the bound.
fn spawn_drain_watch(hot: Arc<Hot>) {
    let warn = hot.settings.drain_warn;
    let kill = hot.settings.drain_kill;
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let pinned = hot.pinned_generations();
            if pinned == 0 {
                hot.clear_pinned();
                continue;
            }
            let since = hot.mark_pinned();
            let elapsed = unix_ms().saturating_sub(since);
            if !kill.is_zero() && elapsed >= duration_ms(kill) {
                eprintln!(
                    "worker generations still pinned after {elapsed} ms ({pinned} pinned); restarting the host (HOTSPIKE_DRAIN_KILL_MS=0 disables this bound)"
                );
                std::process::exit(RESTART_EXIT);
            }
            if !warn.is_zero() && elapsed >= duration_ms(warn) {
                hot.note_drain_warning(elapsed);
            }
        }
    });
}

fn is_loopback_name(host: &str) -> bool {
    matches!(host, "localhost" | "127.0.0.1" | "::1" | "[::1]")
}

fn is_loopback_authority(value: &str) -> bool {
    value
        .parse::<axum::http::uri::Authority>()
        .map(|authority| is_loopback_name(authority.host()))
        .unwrap_or(false)
}

fn is_loopback_origin(value: &str) -> bool {
    value
        .parse::<Uri>()
        .ok()
        .and_then(|uri| uri.host().map(is_loopback_name))
        .unwrap_or(false)
}

/// A loopback listener is not an origin boundary: a page in the user's browser
/// can still send cross-origin requests to 127.0.0.1, and DNS rebinding can
/// point an attacker's hostname at it. Require a loopback `Host` and, when the
/// browser supplies one, a loopback `Origin`. `HOTSPIKE_ALLOW_REMOTE=1` opts
/// out together with the bind guard.
async fn loopback_guard(allow_remote: bool, request: Request, next: Next) -> Response {
    if !allow_remote {
        let headers = request.headers();
        let host_ok = headers
            .get(header::HOST)
            .and_then(|value| value.to_str().ok())
            .map(is_loopback_authority)
            .unwrap_or(false);
        let origin_ok = headers
            .get(header::ORIGIN)
            .and_then(|value| value.to_str().ok())
            .map(is_loopback_origin)
            .unwrap_or(true);
        if !host_ok || !origin_ok {
            return (
                StatusCode::FORBIDDEN,
                "the dev host only accepts loopback Host/Origin; set HOTSPIKE_ALLOW_REMOTE=1 to opt out",
            )
                .into_response();
        }
    }
    next.run(request).await
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let workspace = std::env::current_dir()?;
    let package = "handlers";
    // Choose once, before the first build: a hand-started host selects
    // rust-lld when the caller has not, so `cargo run -p host` is as fast as a
    // measured run. An explicit linker variable still wins.
    let settings = Settings::from_env(linker::choose_worker_linker())?;
    if settings.max_generations > 0 {
        println!(
            "worker generation limit {} (restart at limit)",
            settings.max_generations
        );
    }
    // Capture the source **before** the build: this is the content the DLL is
    // built from, and the watcher's baseline. An edit during the build then
    // differs from it and is rebuilt by the startup catch-up, instead of being
    // recorded as already built.
    let built_source = SourceTree::scan(&workspace.join("handlers/src"));
    println!("worker linker {}", settings.worker_linker.label());
    println!(
        "health gate {} (timeout {} ms); drain warn {} ms, kill {}",
        settings.health_path,
        duration_ms(settings.health_timeout),
        duration_ms(settings.drain_warn),
        if settings.drain_kill.is_zero() {
            "off".to_string()
        } else {
            format!("{} ms", duration_ms(settings.drain_kill))
        }
    );
    build(&workspace, package, &settings.worker_linker)?;

    // Test-only window: hold after the build so a test can edit the source in
    // the gap between the pre-build scan and the watcher's first snapshot.
    if !settings.startup_hold.is_zero() {
        println!("startup hold {} ms", duration_ms(settings.startup_hold));
        std::thread::sleep(settings.startup_hold);
    }

    let services = AppServices::new(Config::new("hotspike"))?;
    let hot = Arc::new(Hot::load(&workspace, package, services, settings, built_source).await?);
    spawn_watcher(hot.clone());
    spawn_drain_watch(hot.clone());

    let state = AppState::new();
    let hits = state.hits.clone();
    let allow_remote = std::env::var("HOTSPIKE_ALLOW_REMOTE").as_deref() == Ok("1");
    let mut app = Router::new()
        .route(
            "/hits",
            get(move || {
                let hits = hits.clone();
                async move {
                    let n = hits.fetch_add(1, Ordering::SeqCst) + 1;
                    format!("hits {n}")
                }
            }),
        )
        .route("/__hot/status", get(status))
        .route("/__hot/status.json", get(status_json))
        .route("/__hot/dashboard", get(dashboard))
        .route("/__hot/migrations", get(migration_ledger))
        .route("/__hot/canary/promote", post(promote))
        .route("/__hot/canary/rollback", post(rollback));
    if std::env::var("HOTSPIKE_TEST_HOOKS").as_deref() == Ok("1") {
        app = app.route("/__hot/__test/health-fail", post(test_health_fail));
    }
    let app = app
        .fallback(serve)
        .layer(middleware::from_fn(move |request, next| {
            loopback_guard(allow_remote, request, next)
        }))
        .with_state(hot);

    // `measure` starts every run on a free loopback port, so measurements
    // never share a listener (or a port with a leftover host). A dev host can
    // execute freshly built code and has no authentication; a non-loopback
    // bind is refused unless the operator explicitly asks for it.
    let address = std::env::var("HOTSPIKE_ADDR").unwrap_or_else(|_| "127.0.0.1:3111".to_string());
    if !allow_remote {
        if let Err(error) = ensure_loopback(&address) {
            return Err(error.into());
        }
    }
    let listener = tokio::net::TcpListener::bind(&address).await?;
    println!(
        "HOST PID {} listening http://{}",
        std::process::id(),
        address
    );

    // Test hook: exit like a crash once, so the supervisor's unexpected-exit
    // restart path is exercised. The marker makes it one-shot; a restarted
    // host sees the marker and stays up. Not part of normal operation.
    let crash_after = std::env::var("HOTSPIKE_TEST_CRASH_AFTER_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .map(Duration::from_millis);
    let crash_marker = std::env::var_os("HOTSPIKE_TEST_CRASH_MARKER").map(PathBuf::from);
    if let (Some(crash_after), Some(crash_marker)) = (crash_after, crash_marker) {
        if !crash_marker.exists() {
            let _ = std::fs::write(&crash_marker, b"armed");
            println!("test crash armed after {} ms", duration_ms(crash_after));
            tokio::spawn(async move {
                tokio::time::sleep(crash_after).await;
                eprintln!("test crash: exiting with code 1");
                std::process::exit(1);
            });
        }
    }

    axum::serve(listener, app).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        ensure_loopback, failure_is_stale, generation_limit_reached, host_owned_frame,
        host_owned_headers, is_loopback_authority, is_loopback_origin, parse_limit,
        platform_dylib_name, InFlightFile, StatusView,
    };

    #[test]
    fn text_and_json_expose_one_status_contract() {
        let view = StatusView::default();
        let json = serde_json::to_value(&view).unwrap();
        let text = view.text();
        let object = json.as_object().unwrap();
        assert_eq!(
            object.len(),
            StatusView::TEXT_FIELDS.len() + StatusView::JSON_ONLY_FIELDS.len(),
            "a status field was added without declaring whether it is text or JSON-only"
        );
        for field in StatusView::TEXT_FIELDS {
            assert!(object.contains_key(*field), "JSON is missing {field}");
            assert!(
                text.contains(&format!("{field}: ")),
                "text is missing {field}"
            );
            assert!(
                !StatusView::JSON_ONLY_FIELDS.contains(field),
                "{field} is both text and JSON-only"
            );
        }
        for field in StatusView::JSON_ONLY_FIELDS {
            assert!(object.contains_key(*field), "JSON is missing {field}");
            assert!(
                !text.contains(&format!("{field}: ")),
                "JSON-only {field} leaked into text"
            );
        }
        assert!(text.ends_with("last_error: <none>\n"));

        let default_body = serde_json::to_string(&view).unwrap();
        assert_eq!(StatusView::from_json(&default_body), Some(view.clone()));

        let populated = StatusView {
            pid: 4242,
            generation: 9,
            state: "serving".into(),
            reloads: 11,
            failures: 2,
            last_error: Some("line one\n\"quoted\" and \\\\ path".into()),
            last_reload_ms: Some(101),
            last_build_ms: Some(102),
            last_stage_ms: Some(103),
            last_load_ms: Some(104),
            live_generations: 6,
            pinned_generations: 4,
            source_stamp: Some("000000000000002a".into()),
            framework_stamp: "00000000000000ff".into(),
            abi_fingerprint: "0x1234".into(),
            last_success_unix_ms: Some(1700000000000),
            route_count: 12,
            route_fingerprint: Some("abcdef0123456789".into()),
            route_changed: true,
            migrations_applied: 3,
            canary_mode: true,
            canary_ready: false,
            canary_generation: Some(10),
            canary_route_count: Some(13),
            canary_route_fingerprint: Some("fedcba9876543210".into()),
            canary_migrations_applied: Some(4),
            watch_mode: "poll".into(),
            watch_events: 14,
            watch_overflows: 15,
            watch_settles: 16,
            watch_skipped: 17,
            watch_coalesced: 18,
            watch_last_settle_ms: Some(105),
            health_path: "/healthz".into(),
            health_checks: 19,
            health_failures: 20,
            last_health_ms: Some(106),
            drain_warnings: 21,
            pinned_since_unix_ms: Some(1700000000001),
            worker_linker: "rust-lld".into(),
            allow_destructive_migrations: false,
            workspace: r"C:\Project\ironruby\hotspike".into(),
        };
        let body = serde_json::to_string(&populated).unwrap();
        assert_eq!(StatusView::from_json(&body), Some(populated.clone()));

        // Give the four booleans distinct value pairs across these two views,
        // so swapping any two of them fails at least one round trip.
        let mut second = populated;
        second.canary_mode = false;
        second.canary_ready = true;
        let body = serde_json::to_string(&second).unwrap();
        assert_eq!(StatusView::from_json(&body), Some(second));

        let missing = serde_json::to_string(&view)
            .unwrap()
            .replace("\"workspace\":", "\"workspace_missing\":");
        assert_eq!(StatusView::from_json(&missing), None);
    }

    #[test]
    fn host_owned_headers_preserve_values_and_sensitivity() {
        use axum::http::{header, HeaderMap, HeaderValue};

        let mut source = HeaderMap::new();
        source.append(header::SET_COOKIE, HeaderValue::from_static("a=1"));
        source.append(header::SET_COOKIE, HeaderValue::from_static("b=2"));
        let mut secret = HeaderValue::from_static("token");
        secret.set_sensitive(true);
        source.insert("x-secret", secret);

        let owned = host_owned_headers(&source);
        let cookies: Vec<&str> = owned
            .get_all(header::SET_COOKIE)
            .iter()
            .map(|value| value.to_str().unwrap())
            .collect();
        assert_eq!(cookies, ["a=1", "b=2"]);
        assert!(owned.get("x-secret").unwrap().is_sensitive());
    }

    #[test]
    fn host_owned_frame_copies_data_and_trailers() {
        use axum::body::Bytes;
        use axum::http::{HeaderMap, HeaderValue};
        use http_body::Frame;

        let data = host_owned_frame(Frame::data(Bytes::from_static(b"streamed chunk")));
        assert_eq!(&data.into_data().unwrap()[..], b"streamed chunk");

        let mut trailers = HeaderMap::new();
        trailers.insert("x-trailer", HeaderValue::from_static("done"));
        let frame = host_owned_frame(Frame::trailers(trailers));
        let copied = frame.into_trailers().unwrap();
        assert_eq!(copied.get("x-trailer").unwrap(), "done");
    }

    #[test]
    fn only_a_matching_failed_source_is_reconciled() {
        assert!(failure_is_stale("failed", Some(42), 42));
        assert!(!failure_is_stale("failed", Some(42), 43));
        assert!(!failure_is_stale("failed", None, 42));
        assert!(!failure_is_stale("serving", Some(42), 42));
    }

    #[test]
    fn a_non_loopback_address_is_refused() {
        assert!(ensure_loopback("127.0.0.1:3111").is_ok());
        assert!(ensure_loopback("[::1]:3111").is_ok());
        assert!(ensure_loopback("0.0.0.0:3111").is_err());
    }

    #[test]
    fn only_loopback_hosts_and_origins_are_accepted() {
        assert!(is_loopback_authority("127.0.0.1:3111"));
        assert!(is_loopback_authority("localhost:3111"));
        assert!(is_loopback_authority("[::1]:3111"));
        assert!(!is_loopback_authority("example.com:3111"));
        assert!(is_loopback_origin("http://127.0.0.1:3111"));
        assert!(is_loopback_origin("http://localhost:3111"));
        assert!(!is_loopback_origin("https://example.com"));
    }

    #[test]
    fn in_flight_file_mirror_publishes_the_current_count() {
        let path = std::env::temp_dir().join(format!(
            "hotspike-in-flight-mirror-{}.txt",
            std::process::id()
        ));
        let file = InFlightFile::new(path.clone());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "0");
        file.publish(|| 3);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "3");
        file.publish(|| 0);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "0");
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn concurrent_in_flight_publishes_end_at_the_live_count() {
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::sync::Arc;

        let path = std::env::temp_dir().join(format!(
            "hotspike-in-flight-concurrent-{}.txt",
            std::process::id()
        ));
        let file = Arc::new(InFlightFile::new(path.clone()));
        let live = Arc::new(AtomicU64::new(0));
        let mut workers = Vec::new();
        for _ in 0..4 {
            let file = Arc::clone(&file);
            let live = Arc::clone(&live);
            workers.push(std::thread::spawn(move || {
                for _ in 0..20 {
                    live.fetch_add(1, Ordering::Relaxed);
                    file.publish(|| live.load(Ordering::Relaxed));
                    live.fetch_sub(1, Ordering::Relaxed);
                    file.publish(|| live.load(Ordering::Relaxed));
                }
            }));
        }
        for worker in workers {
            worker.join().unwrap();
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "0");
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn generation_limit_counts_loaded_images_only_when_enabled() {
        assert!(!generation_limit_reached(0, 0));
        assert!(!generation_limit_reached(100, 0));
        assert!(!generation_limit_reached(0, 2));
        assert!(!generation_limit_reached(1, 2));
        assert!(generation_limit_reached(2, 2));
        assert!(generation_limit_reached(3, 2));
    }

    #[test]
    fn generation_limit_parses_or_rejects_the_environment_value() {
        assert_eq!(parse_limit("HOTSPIKE_MAX_GENERATIONS", "", 0).unwrap(), 0);
        assert_eq!(
            parse_limit("HOTSPIKE_MAX_GENERATIONS", "  ", 128).unwrap(),
            128
        );
        assert_eq!(
            parse_limit("HOTSPIKE_MAX_GENERATIONS", " 2 ", 0).unwrap(),
            2
        );
        assert_eq!(
            parse_limit("HOTSPIKE_MAX_GENERATIONS", "0", 128).unwrap(),
            0
        );
        assert!(parse_limit("HOTSPIKE_MAX_GENERATIONS", "-1", 0).is_err());
        assert!(parse_limit("HOTSPIKE_MAX_GENERATIONS", "two", 0).is_err());
    }

    #[test]
    fn worker_artifact_names_match_each_platform() {
        assert_eq!(platform_dylib_name("handlers", "", ".dll"), "handlers.dll");
        assert_eq!(
            platform_dylib_name("handlers", "lib", ".so"),
            "libhandlers.so"
        );
        assert_eq!(
            platform_dylib_name("handlers", "lib", ".dylib"),
            "libhandlers.dylib"
        );
        assert_eq!(platform_dylib_name("my-app", "", ".dll"), "my_app.dll");
    }
}
