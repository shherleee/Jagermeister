//! Budget spike/drop hysteresis (3 s grace window, 512 MiB/s step-down).
//! Smooths transient DXGI budget drops while recovering upward immediately
//! and bypassing smoothing when local VRAM exceeds raw budget.

use std::sync::OnceLock;
use std::time::{Duration, Instant};

const GRACE: Duration = Duration::from_secs(3);
const STEP: u64 = 512 << 20;
const INTERVAL: Duration = Duration::from_secs(1);

fn parse_env_flag(raw: &str) -> bool {
    !matches!(raw.trim().to_ascii_lowercase().as_str(), "0" | "false" | "off" | "no")
}

/// Kill-switch: `LARP_BUDGET_HYSTERESIS=0` disables budget hysteresis. Default: ON.
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        !std::env::var("LARP_BUDGET_HYSTERESIS").is_ok_and(|v| !parse_env_flag(&v))
    })
}

#[derive(Default)]
pub(crate) struct History {
    last: Option<Instant>,
    next: Option<(Instant, u64)>,
    effective: u64,
}

impl History {
    pub(crate) const fn new() -> Self {
        Self {
            last: None,
            next: None,
            effective: 0,
        }
    }

    pub(crate) fn observe_local(
        &mut self,
        now: Instant,
        raw: u64,
        hard: u64,
        emergency: bool,
    ) -> u64 {
        let filter = on() && !emergency;
        self.observe(now, raw, hard, filter)
    }

    fn observe(&mut self, now: Instant, raw: u64, hard: u64, filter: bool) -> u64 {
        let previous = self.last.replace(now);
        if previous.is_some_and(|at| now.duration_since(at) > Duration::from_millis(1500)) {
            self.next = None;
        }
        if self.effective == 0 {
            self.effective = raw.min(hard);
            return self.effective;
        }
        self.effective = self.effective.min(hard);
        if !filter || raw >= self.effective {
            self.effective = raw.min(hard);
            self.next = None;
        } else {
            let (due, peak) = self.next.get_or_insert((now + GRACE, raw));
            *peak = (*peak).max(raw);
            if now >= *due {
                self.effective = (*peak).max(self.effective.saturating_sub(STEP));
                self.next = (self.effective > raw).then_some((now + INTERVAL, raw));
            }
        }
        self.effective
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hysteresis_holds_for_3s_then_steps_by_512mib_and_recovers_fast() {
        let t0 = Instant::now();
        let mut h = History::default();
        assert_eq!(h.observe(t0, 10 << 30, 10 << 30, true), 10 << 30);

        // Sudden drop to 6 GiB stays smoothed at 10 GiB for the 3s grace period.
        assert_eq!(h.observe(t0 + Duration::from_secs(1), 6 << 30, 10 << 30, true), 10 << 30);
        assert_eq!(h.observe(t0 + Duration::from_secs(2), 6 << 30, 10 << 30, true), 10 << 30);
        // After gap > 1.5s if paused -> wait let's keep cadence <= 1s just like the monitor!
        assert_eq!(h.observe(t0 + Duration::from_secs(3), 6 << 30, 10 << 30, true), 10 << 30);

        // At 4s (3s past initial drop at t0+1s), steps down by at most 512 MiB.
        assert_eq!(
            h.observe(t0 + Duration::from_secs(4), 6 << 30, 10 << 30, true),
            (10 << 30) - STEP
        );

        // Immediate upward recovery when budget rises back.
        assert_eq!(h.observe(t0 + Duration::from_secs(5), 9 << 30, 9 << 30, true), 9 << 30);

        // Emergency bypass snaps down immediately.
        assert_eq!(h.observe(t0 + Duration::from_secs(6), 6 << 30, 10 << 30, false), 6 << 30);
    }
}
