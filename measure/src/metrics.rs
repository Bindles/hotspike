use std::time::Duration;

pub(crate) fn pct_u128(values: &[u128], fraction: f64) -> u128 {
    let last = values.len().saturating_sub(1);
    let index = ((last as f64) * fraction).round() as usize;
    values[index.min(last)]
}

/// The gate uses p50/p95/p99 for the ratios and the true maximum for liveness:
/// p99 deliberately excludes the worst sample, so a single 60 s reload must
/// still fail the ceiling rather than hide behind a fast p99.
pub(crate) fn tail_is_within(
    clean: &[Duration],
    p50: Duration,
    p95: Duration,
    p99: Duration,
    p95_budget: f64,
    p99_budget: f64,
    max_budget: Duration,
) -> bool {
    if clean.is_empty() || p50 == Duration::ZERO {
        return false;
    }
    let ratio_ok = |value: Duration, budget: f64| value.as_secs_f64() <= p50.as_secs_f64() * budget;
    ratio_ok(p95, p95_budget)
        && (clean.len() < 100 || ratio_ok(p99, p99_budget))
        && *clean.iter().max().unwrap() <= max_budget
}

pub(crate) fn pct(values: Vec<Duration>, fraction: f64) -> Duration {
    let mut values = values;
    values.sort();
    if values.is_empty() {
        return Duration::ZERO;
    }
    let index = ((values.len() - 1) as f64 * fraction).round() as usize;
    values[index]
}

pub(crate) fn fmt_s(duration: Duration) -> String {
    format!("{:.2} s", duration.as_secs_f64())
}

pub(crate) fn fmt_ms(duration: Duration) -> String {
    format!("{:.1} ms", duration.as_secs_f64() * 1000.0)
}

pub(crate) fn fmt_bytes(bytes: u64) -> String {
    if bytes >= 1 << 20 {
        format!("{:.1} MiB", bytes as f64 / (1u64 << 20) as f64)
    } else {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    }
}

#[cfg(test)]
mod tests {
    use super::{pct, tail_is_within};
    use std::time::Duration;

    fn gate(samples: &[Duration]) -> bool {
        tail_is_within(
            samples,
            pct(samples.to_vec(), 0.50),
            pct(samples.to_vec(), 0.95),
            pct(samples.to_vec(), 0.99),
            2.0,
            3.0,
            Duration::from_secs(15),
        )
    }

    #[test]
    fn a_single_hung_reload_fails_the_liveness_ceiling() {
        let mut samples = vec![Duration::from_millis(1000); 100];
        samples[40] = Duration::from_secs(60);
        // p99 is the second-highest sample, so it is still ~1 s here.
        assert_eq!(pct(samples.clone(), 0.99), Duration::from_millis(1000));
        assert!(!gate(&samples));
    }

    #[test]
    fn a_tight_tail_passes() {
        let samples = vec![Duration::from_millis(1000); 100];
        assert!(gate(&samples));
    }

    #[test]
    fn a_ratio_outlier_fails_even_below_the_ceiling() {
        let mut samples = vec![Duration::from_millis(1000); 100];
        for sample in samples.iter_mut().take(10) {
            *sample = Duration::from_secs(5);
        }
        assert!(!gate(&samples));
    }
}
