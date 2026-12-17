//! Opt-in (`LARP_THIN_WAIT_STATS=1`) 5-second summary telemetry for
//! `thin_wait_ms` and `pre_prep_ms` (default OFF, zero overhead when off).

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

const REPORT_INTERVAL_MS: u64 = 5_000;

fn parse_enabled(raw: Option<&str>) -> bool {
    raw.map(str::trim).is_some_and(|s| {
        s.eq_ignore_ascii_case("1")
            || s.eq_ignore_ascii_case("on")
            || s.eq_ignore_ascii_case("true")
            || s.eq_ignore_ascii_case("yes")
    })
}

/// Whether `LARP_THIN_WAIT_STATS` is enabled for this process.
#[inline]
pub(crate) fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        let on = parse_enabled(std::env::var("LARP_THIN_WAIT_STATS").ok().as_deref());
        if on {
            tracing::info!("thin_wait_stats (LARP_THIN_WAIT_STATS=1): 5 s summary enabled");
        }
        on
    })
}

#[derive(Default)]
struct Counter {
    calls: AtomicU64,
    sum_us: AtomicU64,
    max_us: AtomicU64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Snapshot {
    calls: u64,
    sum_us: u64,
    max_us: u64,
}

impl Counter {
    const fn new() -> Self {
        Self {
            calls: AtomicU64::new(0),
            sum_us: AtomicU64::new(0),
            max_us: AtomicU64::new(0),
        }
    }

    fn record(&self, us: u64) {
        self.calls.fetch_add(1, Relaxed);
        self.sum_us.fetch_add(us, Relaxed);
        self.max_us.fetch_max(us, Relaxed);
    }

    fn take(&self) -> Snapshot {
        Snapshot {
            calls: self.calls.swap(0, Relaxed),
            sum_us: self.sum_us.swap(0, Relaxed),
            max_us: self.max_us.swap(0, Relaxed),
        }
    }
}

impl Snapshot {
    fn sum_ms(self) -> f64 {
        self.sum_us as f64 / 1000.0
    }

    fn avg_ms(self) -> f64 {
        if self.calls == 0 {
            0.0
        } else {
            self.sum_us as f64 / 1000.0 / self.calls as f64
        }
    }

    fn max_ms(self) -> f64 {
        self.max_us as f64 / 1000.0
    }
}

struct Stats {
    last_report_ms: AtomicU64,
    thin_wait: Counter,
    pre_prep: Counter,
    placeline: Counter,
    plan: Counter,
    blocked: Counter,
    sweep: Counter,
    slots_pieces: Counter,
    order_send: Counter,
}

impl Stats {
    const fn new() -> Self {
        Self {
            last_report_ms: AtomicU64::new(0),
            thin_wait: Counter::new(),
            pre_prep: Counter::new(),
            placeline: Counter::new(),
            plan: Counter::new(),
            blocked: Counter::new(),
            sweep: Counter::new(),
            slots_pieces: Counter::new(),
            order_send: Counter::new(),
        }
    }

    fn record_pre_prep(&self, total_us: u64, phases: PrePrepBreakdown) {
        self.pre_prep.record(total_us);
        self.placeline.record(phases.placeline_us);
        self.plan.record(phases.plan_us);
        self.blocked.record(phases.blocked_us);
        self.sweep.record(phases.sweep_us);
        self.slots_pieces.record(phases.slots_pieces_us);
        self.order_send.record(phases.order_send_us);
    }

    fn maybe_report(&self, now: u64) {
        let last = self.last_report_ms.load(Relaxed);
        if last == 0 {
            let _ = self.last_report_ms.compare_exchange(0, now.max(1), Relaxed, Relaxed);
            return;
        }
        if now < last.saturating_add(REPORT_INTERVAL_MS)
            || self
                .last_report_ms
                .compare_exchange(last, now, Relaxed, Relaxed)
                .is_err()
        {
            return;
        }
        let elapsed_s = now.saturating_sub(last) as f64 / 1000.0;
        let tw = self.thin_wait.take();
        let pp = self.pre_prep.take();
        let placeline = self.placeline.take();
        let plan = self.plan.take();
        let blocked = self.blocked.take();
        let sweep = self.sweep.take();
        let slots_pieces = self.slots_pieces.take();
        let order_send = self.order_send.take();
        if tw.calls == 0 && pp.calls == 0 {
            return;
        }
        tracing::info!(
            "thin_wait / pre_prep (LARP_THIN_WAIT_STATS, last {elapsed_s:.1} s): \
             thin_wait_ms[calls={} sum={:.2} avg={:.3} max={:.2}] \
             pre_prep_ms[calls={} sum={:.2} avg={:.3} max={:.2}; \
             placeline={:.2}(max {:.2}) plan={:.2}(max {:.2}) blocked={:.2}(max {:.2}) \
             sweep={:.2}(max {:.2}) slots_pieces={:.2}(max {:.2}) order_send={:.2}(max {:.2})]",
            tw.calls,
            tw.sum_ms(),
            tw.avg_ms(),
            tw.max_ms(),
            pp.calls,
            pp.sum_ms(),
            pp.avg_ms(),
            pp.max_ms(),
            placeline.sum_ms(),
            placeline.max_ms(),
            plan.sum_ms(),
            plan.max_ms(),
            blocked.sum_ms(),
            blocked.max_ms(),
            sweep.sum_ms(),
            sweep.max_ms(),
            slots_pieces.sum_ms(),
            slots_pieces.max_ms(),
            order_send.sum_ms(),
            order_send.max_ms(),
        );
    }
}

static STATS: Stats = Stats::new();

#[derive(Clone, Copy, Default)]
pub(crate) struct PrePrepBreakdown {
    pub(crate) placeline_us: u64,
    pub(crate) plan_us: u64,
    pub(crate) blocked_us: u64,
    pub(crate) sweep_us: u64,
    pub(crate) slots_pieces_us: u64,
    pub(crate) order_send_us: u64,
}

#[inline]
pub(crate) fn record_thin_wait_us(total_us: u64) {
    if !enabled() {
        return;
    }
    STATS.thin_wait.record(total_us);
    STATS.maybe_report(super::now_ms());
}

#[inline]
pub(crate) fn record_pre_prep(total_us: u64, breakdown: PrePrepBreakdown) {
    STATS.record_pre_prep(total_us, breakdown);
    STATS.maybe_report(super::now_ms());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_enabled_defaults_off_and_accepts_truthy_values() {
        assert!(!parse_enabled(None));
        assert!(!parse_enabled(Some("")));
        assert!(!parse_enabled(Some("0")));
        assert!(!parse_enabled(Some("off")));
        assert!(!parse_enabled(Some("false")));
        assert!(parse_enabled(Some("1")));
        assert!(parse_enabled(Some(" 1 ")));
        assert!(parse_enabled(Some("on")));
        assert!(parse_enabled(Some("true")));
        assert!(parse_enabled(Some("yes")));
    }

    #[test]
    fn stats_accumulate_calls_sum_avg_max_and_reset_on_take() {
        let stats = Stats::new();
        stats.thin_wait.record(1_500);
        stats.thin_wait.record(4_500);
        stats.record_pre_prep(
            6_000,
            PrePrepBreakdown {
                placeline_us: 500,
                plan_us: 1_000,
                blocked_us: 2_000,
                sweep_us: 1_500,
                slots_pieces_us: 400,
                order_send_us: 600,
            },
        );
        let tw = stats.thin_wait.take();
        assert_eq!(tw, Snapshot { calls: 2, sum_us: 6_000, max_us: 4_500 });
        assert!((tw.avg_ms() - 3.0).abs() < 1e-6);
        assert_eq!(stats.thin_wait.take(), Snapshot::default());

        let pp = stats.pre_prep.take();
        assert_eq!(pp, Snapshot { calls: 1, sum_us: 6_000, max_us: 6_000 });
        assert_eq!(stats.blocked.take().max_us, 2_000);
    }
}
