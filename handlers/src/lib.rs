use std::panic::AssertUnwindSafe;
use std::time::Duration;

use futures_util::FutureExt;
use iron::prelude::*;
use serde::{Deserialize, Serialize};

/// Rewritten by the `measure` harness, so every generation has a distinct
/// body the harness can attribute to exactly one library.
const VERSION: &str = "v7";
const SLOW: &str = "slow v3";

/// A database row the worker mutates through the host-owned `Database`. The
/// migration is registered by the worker; the host runs it against the shared
/// DB before building each generation, so rows survive a reload.
#[derive(Debug, Clone, Default, Serialize, Deserialize, Model)]
pub struct Counter {
    pub id: Option<i64>,
    pub count: i64,
    pub label: Option<String>,
}

fn create_counters(schema: &mut Schema) {
    schema.create_table("counters", |table| {
        table.integer("count");
    });
}

fn add_label_to_counters(schema: &mut Schema) {
    schema.add_column("counters", "label", ColumnType::Text);
}

/// Read-only probe for the DB state: proves a row and a schema column added by
/// a later migration survive a generation swap.
pub struct Db {
    ctx: Context,
}

#[async_trait]
impl Controller for Db {
    iron::controller_context!();

    async fn index(&mut self) -> Result<Response> {
        let row = Counter::query(self.ctx.db()).first().await?;
        Response::json(&json!(row))
    }
}

pub struct Hello {
    ctx: Context,
}

#[async_trait]
impl Controller for Hello {
    iron::controller_context!();

    async fn index(&mut self) -> Result<Response> {
        eprintln!("TRACE hello: start");
        let session_n = self
            .ctx
            .session()
            .get("n")
            .and_then(|value| value.parse::<i64>().ok())
            .unwrap_or(0)
            + 1;
        self.ctx.session_mut().set("n", session_n.to_string());
        eprintln!("TRACE hello: session set {session_n}");

        let db = self.ctx.db();
        eprintln!("TRACE hello: before query");
        let mut counter = Counter::query(db).first().await?.unwrap_or_default();
        eprintln!("TRACE hello: after query");
        counter.count += 1;
        eprintln!("TRACE hello: before save");
        counter.save(db).await?;
        eprintln!("TRACE hello: after save");

        self.ctx.assign("version", json!(VERSION));
        self.ctx.assign("session_n", json!(session_n));
        self.ctx.assign("db_count", json!(counter.count));
        eprintln!("TRACE hello: before render");
        let rendered = self.ctx.render();
        eprintln!("TRACE hello: after render");
        rendered
    }

    async fn show(&mut self) -> Result<Response> {
        // Test-only: a real handler should await a host-owned async service.
        // A worker-owned thread/timer would outlive the dylib.
        std::thread::sleep(Duration::from_secs(8));
        Ok(Response::text(SLOW))
    }
}

pub struct Boom {
    ctx: Context,
}

#[async_trait]
impl Controller for Boom {
    iron::controller_context!();

    async fn index(&mut self) -> Result<Response> {
        // A panic must be caught inside the worker: unwinding across the
        // dylib boundary is a foreign exception the host cannot catch.
        let outcome = AssertUnwindSafe(async { panic!("worker controller panic") })
            .catch_unwind()
            .await;
        match outcome {
            Ok(()) => Ok(Response::text("unreachable")),
            Err(_) => Ok(Response::text("worker panic caught inside the worker")),
        }
    }
}

/// The iron ABI this worker was built against. The host compares it with its
/// own before calling `draw_routes`, so a mismatched worker is refused rather
/// than loaded into incompatible host memory.
#[no_mangle]
pub extern "Rust" fn iron_abi_fingerprint() -> u64 {
    iron::ABI_FINGERPRINT
}

/// Register routes and migrations on the host's `Application`. The host then
/// calls `Application::migrate()` and `Application::build_router()`, so the
/// request pipeline (and its Tokio timeout/static serving) is host code, not
/// worker code. The migration's function pointer lives in this library, which
/// stays loaded until the generation is replaced.
#[no_mangle]
pub extern "Rust" fn draw_routes(app: &mut Application) {
    let mut migrations = vec![
        Migration::new("20261207000001", "create_counters", create_counters),
        Migration::new(
            "20261207000002",
            "add_label_to_counters",
            add_label_to_counters,
        ),
    ];
    migrations.extend(measure_migrations());
    app.add_migrations(migrations);
    app.routes().root::<Hello>("index");
    app.routes().get::<Hello>("/slow", "show");
    app.routes().get::<Boom>("/boom", "index");
    app.routes().get::<Db>("/db", "index");
}

/// The seam `measure` uses to inject a deliberately failing migration. It is
/// empty in normal runs.
fn measure_migrations() -> Vec<Migration> {
    Vec::new()
}
