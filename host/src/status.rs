use std::sync::atomic::Ordering;

use crate::Hot;

pub(crate) use shared::status::Status as StatusView;

/// One snapshot of everything `/status` exposes. The text and JSON routes
/// render this value, so a field is added once, not once per format.
pub(crate) fn snapshot(hot: &Hot) -> StatusView {
    let journal = hot.journal.lock().unwrap();
    let canary = hot.canary.load_full();
    let canary_ready = canary.is_some();
    let live = hot.live_generations.load(Ordering::Relaxed);
    StatusView {
        pid: journal.pid,
        generation: journal.generation,
        state: journal.state.clone(),
        reloads: journal.reloads,
        failures: journal.failures,
        last_error: journal.last_error.clone(),
        last_reload_ms: journal.last_reload_ms,
        last_build_ms: journal.last_build_ms,
        last_stage_ms: journal.last_stage_ms,
        last_load_ms: journal.last_load_ms,
        live_generations: live,
        pinned_generations: live.saturating_sub(1 + if canary_ready { 1 } else { 0 }),
        source_stamp: journal.source_stamp.map(|stamp| format!("{stamp:016x}")),
        framework_stamp: format!("{:016x}", journal.framework_stamp),
        abi_fingerprint: format!("{:#x}", iron::ABI_FINGERPRINT),
        last_success_unix_ms: journal.last_success_unix_ms,
        route_count: journal.route_count as u64,
        route_fingerprint: journal
            .route_fingerprint
            .map(|stamp| format!("{stamp:016x}")),
        route_changed: journal.route_changed,
        migrations_applied: journal.migrations_applied as u64,
        canary_mode: hot.canary_mode,
        canary_ready,
        canary_generation: canary
            .as_ref()
            .map(|_| journal.generation.saturating_add(1)),
        canary_route_count: canary
            .as_ref()
            .map(|generation| generation.route_count as u64),
        canary_route_fingerprint: canary
            .as_ref()
            .map(|generation| format!("{:016x}", generation.route_fingerprint)),
        canary_migrations_applied: canary
            .as_ref()
            .map(|generation| generation.migrations_applied as u64),
        watch_mode: journal.watch_mode.clone(),
        watch_events: journal.watch_events,
        watch_overflows: journal.watch_overflows,
        watch_settles: journal.watch_settles,
        watch_skipped: journal.watch_skipped,
        watch_coalesced: journal.watch_coalesced,
        watch_last_settle_ms: journal.watch_last_settle_ms,
        health_path: journal.health_path.clone(),
        health_checks: journal.health_checks,
        health_failures: journal.health_failures,
        last_health_ms: journal.last_health_ms,
        drain_warnings: journal.drain_warnings,
        pinned_since_unix_ms: journal.pinned_since_unix_ms,
        worker_linker: journal.worker_linker.clone(),
        allow_destructive_migrations: hot.settings.allow_destructive_migrations,
        workspace: hot.workspace.to_string_lossy().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::StatusView;

    #[test]
    fn a_multiline_error_stays_last_and_unquoted() {
        let mut view = StatusView::default();
        view.last_error = Some("mismatched types\nstate: should stay inside the error".into());
        let text = view.text();
        assert!(
            text.ends_with("last_error: mismatched types\nstate: should stay inside the error\n")
        );
    }
}
