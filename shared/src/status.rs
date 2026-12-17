//! One status contract shared by the host and the measurement harness.
//!
//! The host serializes this type as `/__hot/status.json` (with the optional
//! `serde` feature). The harness parses the same layout with
//! [`Status::from_json`], which needs no external crates. Adding a field here
//! changes both sides together, so the harness cannot silently drift from the
//! host's JSON.

/// One snapshot of everything `/status` exposes. The text and JSON routes
/// render this value, so a field is added once, not once per format.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub struct Status {
    pub pid: u32,
    pub generation: u64,
    pub state: String,
    pub reloads: u64,
    pub failures: u64,
    pub last_error: Option<String>,
    pub last_reload_ms: Option<u64>,
    pub last_build_ms: Option<u64>,
    pub last_stage_ms: Option<u64>,
    pub last_load_ms: Option<u64>,
    pub live_generations: u64,
    pub pinned_generations: u64,
    pub source_stamp: Option<String>,
    pub framework_stamp: String,
    pub abi_fingerprint: String,
    pub last_success_unix_ms: Option<u64>,
    pub route_count: u64,
    pub route_fingerprint: Option<String>,
    pub route_changed: bool,
    pub migrations_applied: u64,
    pub canary_mode: bool,
    pub canary_ready: bool,
    pub canary_generation: Option<u64>,
    pub canary_route_count: Option<u64>,
    pub canary_route_fingerprint: Option<String>,
    pub canary_migrations_applied: Option<u64>,
    pub watch_mode: String,
    pub watch_events: u64,
    pub watch_overflows: u64,
    pub watch_settles: u64,
    pub watch_skipped: u64,
    pub watch_coalesced: u64,
    pub watch_last_settle_ms: Option<u64>,
    pub health_path: String,
    pub health_checks: u64,
    pub health_failures: u64,
    pub last_health_ms: Option<u64>,
    pub drain_warnings: u64,
    pub pinned_since_unix_ms: Option<u64>,
    pub worker_linker: String,
    pub allow_destructive_migrations: bool,
    pub workspace: String,
}

macro_rules! status_text_fields {
    ($($field:ident),+ $(,)?) => {
        /// Text fields in display order. These are the fields the CLI and
        /// humans read; stamps and `workspace` stay JSON-only. Keep
        /// `last_error` last: it can be a multi-line compiler diagnostic, and
        /// the harness treats everything after the label as the message.
        pub const TEXT_FIELDS: &'static [&'static str] = &[$(stringify!($field)),+];

        pub fn text(&self) -> String {
            let mut out = String::new();
            $(
                out.push_str(concat!(stringify!($field), ": "));
                TextValue::push_text(&self.$field, &mut out);
                out.push('\n');
            )+
            out
        }
    };
}

impl Status {
    /// Fields kept only in JSON; the text surface excludes these stamps and the
    /// workspace path.
    pub const JSON_ONLY_FIELDS: &'static [&'static str] = &[
        "source_stamp",
        "framework_stamp",
        "abi_fingerprint",
        "last_success_unix_ms",
        "workspace",
    ];

    status_text_fields!(
        generation,
        state,
        reloads,
        failures,
        pid,
        live_generations,
        pinned_generations,
        last_reload_ms,
        last_build_ms,
        last_stage_ms,
        last_load_ms,
        route_count,
        route_fingerprint,
        route_changed,
        migrations_applied,
        canary_mode,
        canary_ready,
        canary_generation,
        canary_route_count,
        canary_route_fingerprint,
        canary_migrations_applied,
        watch_mode,
        watch_events,
        watch_overflows,
        watch_settles,
        watch_skipped,
        watch_coalesced,
        watch_last_settle_ms,
        health_path,
        health_checks,
        health_failures,
        last_health_ms,
        drain_warnings,
        pinned_since_unix_ms,
        worker_linker,
        allow_destructive_migrations,
        last_error,
    );

    /// Parse the exact JSON object the host serves at `/__hot/status.json`.
    /// Every field must be present with its declared type; `null` is accepted
    /// only for optional fields.
    pub fn from_json(body: &str) -> Option<Self> {
        Some(Self {
            pid: json_u64(body, "pid")? as u32,
            generation: json_u64(body, "generation")?,
            state: json_string(body, "state")?,
            reloads: json_u64(body, "reloads")?,
            failures: json_u64(body, "failures")?,
            last_error: json_option(json_string_value, body, "last_error")?,
            last_reload_ms: json_option(json_u64_value, body, "last_reload_ms")?,
            last_build_ms: json_option(json_u64_value, body, "last_build_ms")?,
            last_stage_ms: json_option(json_u64_value, body, "last_stage_ms")?,
            last_load_ms: json_option(json_u64_value, body, "last_load_ms")?,
            live_generations: json_u64(body, "live_generations")?,
            pinned_generations: json_u64(body, "pinned_generations")?,
            source_stamp: json_option(json_string_value, body, "source_stamp")?,
            framework_stamp: json_string(body, "framework_stamp")?,
            abi_fingerprint: json_string(body, "abi_fingerprint")?,
            last_success_unix_ms: json_option(json_u64_value, body, "last_success_unix_ms")?,
            route_count: json_u64(body, "route_count")?,
            route_fingerprint: json_option(json_string_value, body, "route_fingerprint")?,
            route_changed: json_bool(body, "route_changed")?,
            migrations_applied: json_u64(body, "migrations_applied")?,
            canary_mode: json_bool(body, "canary_mode")?,
            canary_ready: json_bool(body, "canary_ready")?,
            canary_generation: json_option(json_u64_value, body, "canary_generation")?,
            canary_route_count: json_option(json_u64_value, body, "canary_route_count")?,
            canary_route_fingerprint: json_option(
                json_string_value,
                body,
                "canary_route_fingerprint",
            )?,
            canary_migrations_applied: json_option(
                json_u64_value,
                body,
                "canary_migrations_applied",
            )?,
            watch_mode: json_string(body, "watch_mode")?,
            watch_events: json_u64(body, "watch_events")?,
            watch_overflows: json_u64(body, "watch_overflows")?,
            watch_settles: json_u64(body, "watch_settles")?,
            watch_skipped: json_u64(body, "watch_skipped")?,
            watch_coalesced: json_u64(body, "watch_coalesced")?,
            watch_last_settle_ms: json_option(json_u64_value, body, "watch_last_settle_ms")?,
            health_path: json_string(body, "health_path")?,
            health_checks: json_u64(body, "health_checks")?,
            health_failures: json_u64(body, "health_failures")?,
            last_health_ms: json_option(json_u64_value, body, "last_health_ms")?,
            drain_warnings: json_u64(body, "drain_warnings")?,
            pinned_since_unix_ms: json_option(json_u64_value, body, "pinned_since_unix_ms")?,
            worker_linker: json_string(body, "worker_linker")?,
            allow_destructive_migrations: json_bool(body, "allow_destructive_migrations")?,
            workspace: json_string(body, "workspace")?,
        })
    }
}

trait TextValue {
    fn push_text(&self, out: &mut String);
}

macro_rules! display_text_value {
    ($($type:ty),+ $(,)?) => {
        $(
            impl TextValue for $type {
                fn push_text(&self, out: &mut String) {
                    out.push_str(&self.to_string());
                }
            }
        )+
    };
}

display_text_value!(u32, u64, bool);

impl TextValue for String {
    fn push_text(&self, out: &mut String) {
        out.push_str(self);
    }
}

impl<T: TextValue> TextValue for Option<T> {
    fn push_text(&self, out: &mut String) {
        match self {
            Some(value) => value.push_text(out),
            None => out.push_str("<none>"),
        }
    }
}

fn json_field<'a>(body: &'a str, key: &str) -> Option<&'a str> {
    let needle = format!("\"{key}\":");
    let start = body.find(&needle)? + needle.len();
    Some(body[start..].trim_start())
}

fn json_bool(body: &str, key: &str) -> Option<bool> {
    let rest = json_field(body, key)?;
    if rest.starts_with("true") {
        Some(true)
    } else if rest.starts_with("false") {
        Some(false)
    } else {
        None
    }
}

fn json_u64(body: &str, key: &str) -> Option<u64> {
    json_u64_value(json_field(body, key)?)
}

fn json_u64_value(rest: &str) -> Option<u64> {
    let end = rest
        .find(|character: char| !character.is_ascii_digit())
        .unwrap_or(rest.len());
    if end == 0 {
        return None;
    }
    rest[..end].parse().ok()
}

fn json_string(body: &str, key: &str) -> Option<String> {
    json_string_value(json_field(body, key)?)
}

fn json_option<T>(parse: fn(&str) -> Option<T>, body: &str, key: &str) -> Option<Option<T>> {
    let rest = json_field(body, key)?;
    if rest.starts_with("null") {
        Some(None)
    } else {
        Some(Some(parse(rest)?))
    }
}

fn json_string_value(rest: &str) -> Option<String> {
    let mut chars = rest.strip_prefix('"')?.chars();
    let mut value = String::new();
    while let Some(character) = chars.next() {
        match character {
            '"' => return Some(value),
            '\\' => match chars.next()? {
                '"' => value.push('"'),
                '\\' => value.push('\\'),
                'n' => value.push('\n'),
                'r' => value.push('\r'),
                't' => value.push('\t'),
                'u' => {
                    // The fields checked here are ASCII in practice; preserve
                    // a placeholder rather than silently corrupting an escape.
                    let _ = (chars.next(), chars.next(), chars.next(), chars.next());
                    value.push('?');
                }
                other => value.push(other),
            },
            character => value.push(character),
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::Status;

    #[test]
    fn text_labels_follow_the_contract_order() {
        let text = Status::default().text();
        let labels: Vec<&str> = text
            .lines()
            .map(|line| line.split_once(": ").map_or(line, |(label, _)| label))
            .collect();
        assert_eq!(labels.as_slice(), Status::TEXT_FIELDS);
    }
}
