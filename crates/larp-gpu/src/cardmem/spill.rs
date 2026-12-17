//! Tracks unexplained growth of DXGI non-local (shared) memory when VRAM is
//! under pressure (`>= 256 MiB` threshold, `LARP_BUDGET_SPILL=0` disables).

use std::sync::OnceLock;

pub(crate) const LEAST: u64 = 256 << 20;

fn parse_env_flag(raw: &str) -> bool {
    !matches!(raw.trim().to_ascii_lowercase().as_str(), "0" | "false" | "off" | "no")
}

/// Kill-switch: `LARP_BUDGET_SPILL=0` disables shared-memory spill detection. Default: ON.
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| !std::env::var("LARP_BUDGET_SPILL").is_ok_and(|v| !parse_env_flag(&v)))
}

pub(crate) fn unexplained(shared: u64, tracked_pc: u64) -> u64 {
    shared.saturating_sub(tracked_pc)
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Spill {
    base: Option<u64>,
    held: bool,
}

impl Spill {
    pub(crate) const fn new() -> Self {
        Self { base: None, held: false }
    }

    pub(crate) fn observe(&mut self, unexplained_bytes: u64, used: u64, target: u64, ceiling: u64) -> u64 {
        if !on() || ceiling == 0 {
            *self = Self::new();
            return 0;
        }
        if used >= ceiling {
            self.held = true;
        } else if used <= target {
            self.held = false;
        }
        let base = match self.base {
            Some(base) if self.held => base.min(unexplained_bytes),
            _ => unexplained_bytes,
        };
        self.base = Some(base);
        let moved = unexplained_bytes - base;
        if moved >= LEAST { moved } else { 0 }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spill_latches_at_ceiling_and_ignores_sub_256mib_noise() {
        let mut s = Spill::new();
        let target = 7 << 30;
        let ceiling = 8 << 30;

        // Baseline established at 500 MiB while below ceiling.
        assert_eq!(s.observe(500 << 20, 6 << 30, target, ceiling), 0);
        // Hit ceiling -> keeps 500 MiB baseline held.
        assert_eq!(s.observe(600 << 20, ceiling, target, ceiling), 0);
        assert!(s.held);
        // Noise < 256 MiB above 500 MiB baseline stays 0.
        assert_eq!(s.observe(700 << 20, ceiling - (100 << 20), target, ceiling), 0);
        // Unexplained spill >= 256 MiB above 500 MiB baseline is reported!
        assert_eq!(
            s.observe(800 << 20, ceiling - (100 << 20), target, ceiling),
            300 << 20
        );
        // Dropping back to target resets hold and re-baselines.
        assert_eq!(s.observe(800 << 20, target, target, ceiling), 0);
        assert!(!s.held);
    }
}
