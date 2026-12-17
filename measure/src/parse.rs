//! Page, status and log parsing helpers for the measurement harness.

pub(crate) struct Page {
    pub(crate) version: String,
    pub(crate) session: i64,
    pub(crate) db: i64,
}

pub(crate) struct Status {
    pub(crate) generation: u64,
    pub(crate) last_error: String,
}

pub(crate) fn page(body: &str) -> Option<Page> {
    Some(Page {
        version: between(body, "<h1>Yo ", "</h1>")?.trim().to_string(),
        session: between(body, "<p>session ", "</p>")?.trim().parse().ok()?,
        db: between(body, "<p>db ", "</p>")?.trim().parse().ok()?,
    })
}

/// The display name a host reports before its origin note, e.g. `rust-lld`
/// from `rust-lld (selected automatically)`.
/// Every "worker build N ms" line the host logged, in order.
pub(crate) fn build_times(log: &str) -> Vec<u128> {
    log.lines()
        .filter_map(|line| {
            line.strip_prefix("worker build ")
                .and_then(|rest| rest.strip_suffix(" ms"))
                .and_then(|value| value.parse().ok())
        })
        .collect()
}

pub(crate) fn linker_name(label: &str) -> &str {
    label
        .split_once(" (")
        .map(|(name, _)| name)
        .unwrap_or(label)
}

pub(crate) fn between<'a>(haystack: &'a str, start: &str, end: &str) -> Option<&'a str> {
    let from = haystack.find(start)? + start.len();
    let rest = &haystack[from..];
    let to = rest.find(end)?;
    Some(&rest[..to])
}

pub(crate) fn parse_status(body: &str) -> Option<Status> {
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
