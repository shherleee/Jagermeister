//! Smart 80% VRAM-to-RAM Pressure Governor.
//!
//! Tracks DXGI local VRAM usage against the planned budget with hysteresis and
//! drives proactive, non-destructive offloading to System RAM starting at **80%
//! VRAM** so Windows WDDM never starts paging hot Render Targets / G-Buffer /
//! RT structures / Page Directory over PCIe.
//!
//! ## Stages
//! - **Stage 0 (`< 80%`)**: Full speed. `placeline::mover` promotes read-only
//!   copies to VRAM; kept mip cache & BAR windows stay full.
//! - **Stage 1 (`>= 80%` for 45 frames / ~1.5 s — Proactive VRAM→RAM Offload, zero visual loss)**:
//!   - Pauses VRAM promotions; demotes cold read-only `CARDED` mirrors
//!     (idle >= 5 s / 150 frames, no GPU writes) back to System RAM up to 32 MiB/frame
//!     when host free RAM >= 2 GiB (net 0 extra System RAM once the old VRAM+staging
//!     pair retires!).
//!   - Shortens idle expiry of BAR-mapped loose windows to 5 s.
//!   - Trims unused kept mip textures (`mips::Store::trim`) down to `max(base / 2, 192 MiB)`,
//!     relying on `dstorage::inflate_cache` in System RAM for ~40 GB/s reloads without
//!     causing mip thrashing.
//!   - Keeps native RAGE `CSystemSettings +0x564` (`texture_streaming_quality = Auto`)
//!     at console stock unless Stage 1 persists for more than 300 consecutive frames,
//!     then steps down 1 step.
//! - **Stage 2 (`>= 88%` for 90 frames / ~3.0 s — Active Headroom Recovery)**:
//!   - Faster cold demotion (idle >= 2 s / 60 frames, up to 64 MiB/frame).
//!   - Shortens idle BAR-mapped window expiry to 2 s.
//!   - Trims unused kept mip textures to `64 MiB` + wakes mip compaction.
//!   - Sets streaming pressure floor to 1 (far bands 0-1 thinned 1 mip; near bands stay sharp).
//!   - Steps native `0x564` (`Auto`) down 2 steps.
//! - **Stage 3 (`>= 94%` for 8 frames / ~0.25 s — Anti-WDDM-Cliff Shield)**:
//!   - Immediate cold demotion (idle >= 0.5 s / 15 frames, up to 128 MiB/frame).
//!   - Shortens idle BAR-mapped window expiry to 0.5 s + trims spare card heaps.
//!   - Drops all unused kept mip textures (`limit = 0`).
//!   - Sets streaming pressure floor to 2 (or 4 when over budget).
//!   - Steps native `0x564` (`Auto`) to Low.
//!
//! ## Recovery (Hysteresis)
//! - Stage 3 -> 2: `< 89%` for 90 frames (~3 s).
//! - Stage 2 -> 1: `< 82%` for 150 frames (~5 s).
//! - Stage 1 -> 0: `< 74%` for 150 frames (~5 s).
//!
//! ## Controls
//! - `LARP_VRAM_GOVERNOR=0`: disables proactive Stage 1–3 actions (falls back to stock behavior).
//! - `LARP_VRAM_GOVERNOR_PCT=<65..95>`: shifts the Stage 1 trigger threshold (default `80`).

use std::sync::atomic::{AtomicU8, AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};

use super::Figures;

/// Per-mille thresholds derived from the Stage 1 percentage (`base_pct`, default 80).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Thresholds {
    pub(crate) enter_s1: u32,
    pub(crate) enter_s2: u32,
    pub(crate) enter_s3: u32,
    pub(crate) exit_s1: u32,
    pub(crate) exit_s2: u32,
    pub(crate) exit_s3: u32,
}

impl Thresholds {
    pub(crate) fn from_base_pct(pct: u32) -> Self {
        let p = pct.clamp(65, 95);
        let s1 = p * 10;
        let s2 = (s1 + 80).min(950);
        let s3 = (s1 + 140).min(975);
        Self {
            enter_s1: s1,
            enter_s2: s2,
            enter_s3: s3,
            exit_s1: s1.saturating_sub(60),
            exit_s2: s2.saturating_sub(60),
            exit_s3: s3.saturating_sub(50),
        }
    }
}

const RAISE_S1_FRAMES: u32 = 45;
const RAISE_S2_FRAMES: u32 = 90;
const RAISE_S3_FRAMES: u32 = 8;
const LOWER_S3_FRAMES: u32 = 90;
const LOWER_S2_FRAMES: u32 = 150;
const LOWER_S1_FRAMES: u32 = 150;
const STAGE1_QUALITY_DROP_FRAMES: u32 = 300;

/// Per-stage cold VRAM -> System RAM demotion parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DemotePlan {
    pub(crate) max_bytes_per_frame: u64,
    pub(crate) min_idle_ms: u64,
    pub(crate) min_idle_frames: u64,
}

/// Pure state machine (unit-tested independently of globals).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct State {
    pub(crate) stage: u8,
    hot: u32,
    calm: u32,
    stage1_frames: u32,
    thresholds: Thresholds,
}

impl State {
    pub(crate) fn new(base_pct: u32) -> Self {
        Self {
            stage: 0,
            hot: 0,
            calm: 0,
            stage1_frames: 0,
            thresholds: Thresholds::from_base_pct(base_pct),
        }
    }

    pub(crate) fn streaming_quality_drop(&self) -> u8 {
        match self.stage {
            0 => 0,
            1 => u8::from(self.stage1_frames > STAGE1_QUALITY_DROP_FRAMES),
            s => s,
        }
    }

    /// Advances one frame with VRAM usage in per-mille (`0..=2000`).
    /// Returns `Some((old_stage, new_stage))` on transition.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn step(&mut self, permille: u32) -> Option<(u8, u8)> {
        self.step_n(permille, 1)
    }

    /// Advances `frames` frames with VRAM usage in per-mille (`0..=2000`).
    /// Returns `Some((old_stage, new_stage))` on transition.
    pub(crate) fn step_n(&mut self, permille: u32, frames: u32) -> Option<(u8, u8)> {
        if frames == 0 {
            return None;
        }
        let t = self.thresholds;
        let desired_up = if permille >= t.enter_s3 {
            3
        } else if permille >= t.enter_s2 {
            2
        } else if permille >= t.enter_s1 {
            1
        } else {
            0
        };

        if desired_up > self.stage {
            self.calm = 0;
            self.hot = self.hot.saturating_add(frames);
            let need = match desired_up {
                3 => RAISE_S3_FRAMES,
                2 => RAISE_S2_FRAMES,
                _ => RAISE_S1_FRAMES,
            };
            if self.hot >= need {
                let old = self.stage;
                self.hot = 0;
                self.stage1_frames = 0;
                // Jump straight to Stage 3 on an emergency spike; otherwise step smoothly.
                self.stage = if desired_up == 3 { 3 } else { (self.stage + 1).min(desired_up) };
                return Some((old, self.stage));
            }
            if self.stage == 1 {
                self.stage1_frames = self.stage1_frames.saturating_add(frames);
            } else {
                self.stage1_frames = 0;
            }
            return None;
        }

        self.hot = 0;
        let below_exit = match self.stage {
            3 => permille < t.exit_s3,
            2 => permille < t.exit_s2,
            1 => permille < t.exit_s1,
            _ => false,
        };
        if !below_exit {
            self.calm = 0;
            if self.stage == 1 {
                self.stage1_frames = self.stage1_frames.saturating_add(frames);
            } else {
                self.stage1_frames = 0;
            }
            return None;
        }
        self.calm = self.calm.saturating_add(frames);
        let need = match self.stage {
            3 => LOWER_S3_FRAMES,
            2 => LOWER_S2_FRAMES,
            _ => LOWER_S1_FRAMES,
        };
        if self.calm >= need {
            let old = self.stage;
            self.calm = 0;
            self.stage1_frames = 0;
            self.stage -= 1;
            return Some((old, self.stage));
        }
        if self.stage == 1 {
            self.stage1_frames = self.stage1_frames.saturating_add(frames);
        } else {
            self.stage1_frames = 0;
        }
        None
    }
}

pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::enabled_by_default("LARP_VRAM_GOVERNOR"))
}

fn base_pct() -> u32 {
    static PCT: OnceLock<u32> = OnceLock::new();
    *PCT.get_or_init(|| {
        std::env::var("LARP_VRAM_GOVERNOR_PCT")
            .ok()
            .and_then(|v| v.trim().parse::<u32>().ok())
            .map(|p| p.clamp(65, 95))
            .unwrap_or(80)
    })
}

/// Configured Stage 1 threshold percentage (`65..=95`, default `80`).
#[inline]
pub fn threshold_pct() -> u8 {
    base_pct() as u8
}

/// Configured Stage 1 entry threshold in per-mille.
#[inline]
pub(crate) fn enter_s1_permille() -> u32 {
    Thresholds::from_base_pct(base_pct()).enter_s1
}

/// Logs the active VRAM governor state and threshold once on startup.
pub(crate) fn log_startup_once() {
    static LOGGED: std::sync::Once = std::sync::Once::new();
    LOGGED.call_once(|| {
        if enabled() {
            let pct = base_pct();
            let t = Thresholds::from_base_pct(pct);
            tracing::info!(
                pct,
                enter_s1_pct = t.enter_s1 as f32 / 10.0,
                enter_s2_pct = t.enter_s2 as f32 / 10.0,
                enter_s3_pct = t.enter_s3 as f32 / 10.0,
                "vram governor: enabled pct={pct}%"
            );
        } else {
            tracing::info!("vram governor: disabled");
        }
    });
}

static STAGE: AtomicU8 = AtomicU8::new(0);
static STREAMING_QUALITY_DROP: AtomicU8 = AtomicU8::new(0);
static USAGE_PCT: AtomicU8 = AtomicU8::new(0);
static DEMOTED_BYTES: AtomicU64 = AtomicU64::new(0);
static DEMOTED_COUNT: AtomicU64 = AtomicU64::new(0);
static STATE: OnceLock<Mutex<State>> = OnceLock::new();

/// Current governor stage (`0` normal, `1` >=80%, `2` >=88%, `3` >=94%).
#[inline]
pub fn stage() -> u8 {
    STAGE.load(Relaxed)
}

/// Last observed VRAM usage percentage (`0..=200`).
#[inline]
pub fn usage_pct() -> u8 {
    USAGE_PCT.load(Relaxed)
}

/// Cumulative bytes proactively offloaded from VRAM to System RAM.
#[inline]
pub fn demoted_bytes() -> u64 {
    DEMOTED_BYTES.load(Relaxed)
}

/// Cumulative cold buffers offloaded from VRAM to System RAM.
#[inline]
pub fn demoted_count() -> u64 {
    DEMOTED_COUNT.load(Relaxed)
}

/// Records `bytes` and `count` of buffers demoted from VRAM to System RAM.
pub(crate) fn record_demoted(bytes: u64, count: u64) {
    if bytes != 0 {
        DEMOTED_BYTES.fetch_add(bytes, Relaxed);
    }
    if count != 0 {
        DEMOTED_COUNT.fetch_add(count, Relaxed);
    }
}

/// Demotion plan for `stage`, respecting `proactive_blocked` for Stage 1–2
/// while keeping Stage 3's emergency path active.
pub(crate) fn demote_plan_for(stage: u8, proactive_blocked: bool) -> Option<DemotePlan> {
    if stage >= 3 {
        return Some(DemotePlan {
            max_bytes_per_frame: 128 << 20,
            min_idle_ms: 500,
            min_idle_frames: 15,
        });
    }
    if proactive_blocked {
        return None;
    }
    match stage {
        1 => Some(DemotePlan {
            max_bytes_per_frame: 32 << 20,
            min_idle_ms: 5_000,
            min_idle_frames: 150,
        }),
        2 => Some(DemotePlan {
            max_bytes_per_frame: 64 << 20,
            min_idle_ms: 2_000,
            min_idle_frames: 60,
        }),
        _ => None,
    }
}

/// Demotion plan for the current stage (`None` at Stage 0, when disabled, or
/// when proactive moves are blocked by VRAM headroom).
pub(crate) fn demote_plan() -> Option<DemotePlan> {
    if !enabled() {
        return None;
    }
    demote_plan_for(stage(), super::proactive_moves_blocked())
}

pub(crate) fn kept_mip_limit_for_stage(base_limit: u64, stage: u8) -> u64 {
    match stage {
        0 => base_limit,
        1 => (base_limit / 2).max(192 << 20).min(base_limit),
        2 => (64 << 20).min(base_limit),
        _ => 0,
    }
}

/// Scales the unused kept-mip cache ceiling in `mips::Store::trim`.
pub(crate) fn kept_mip_limit(base_limit: u64) -> u64 {
    if !enabled() {
        return base_limit;
    }
    kept_mip_limit_for_stage(base_limit, stage())
}

/// Tightens idle timeout for BAR-mapped VRAM windows in `shadow::let_go_idle`.
pub(crate) fn mapped_window_idle_ms(base_idle_ms: u64) -> u64 {
    if !enabled() {
        return base_idle_ms;
    }
    match stage() {
        0 => base_idle_ms,
        1 => base_idle_ms.min(5_000),
        2 => base_idle_ms.min(2_000),
        _ => base_idle_ms.min(500),
    }
}

/// Additional streaming pressure floor requested by the governor (`0..=2`).
pub(crate) fn pressure_floor() -> u32 {
    if !enabled() {
        return 0;
    }
    match stage() {
        0 | 1 => 0,
        2 => 1,
        _ => 2,
    }
}

/// Steps native RAGE `CSystemSettings +0x564` (`texture_streaming_quality = Auto`)
/// below console stock: `0` (stock) at Stage 0 and during the first 300 frames of Stage 1,
/// `1` once Stage 1 exceeds 300 consecutive frames, `2` at Stage 2, `3` (Low) at Stage 3.
pub fn streaming_quality_drop() -> u8 {
    if !enabled() {
        return 0;
    }
    STREAMING_QUALITY_DROP.load(Relaxed)
}

/// Called on each throttled VRAM sample from `cardmem::pressure_tick`.
pub(crate) fn tick(_frame: u64, card: Option<Figures>, frames: u32) {
    log_startup_once();
    let Some(f) = card.filter(|f| f.budget != 0) else {
        return;
    };
    let permille = ((u128::from(f.used) * 1000) / u128::from(f.budget)).min(2000) as u32;
    USAGE_PCT.store((permille / 10).min(200) as u8, Relaxed);
    if !enabled() {
        return;
    }

    let lock = STATE.get_or_init(|| Mutex::new(State::new(base_pct())));
    let Ok(mut state) = lock.try_lock() else { return };
    let transition = state.step_n(permille, frames);
    let current = state.stage;
    let quality_drop = state.streaming_quality_drop();
    drop(state);
    STREAMING_QUALITY_DROP.store(quality_drop, Relaxed);

    if let Some((old, new)) = transition {
        STAGE.store(new, Relaxed);
        let pct = permille as f32 / 10.0;
        let used_mb = f.used >> 20;
        let budget_mb = f.budget >> 20;
        if new > old {
            tracing::info!(
                from = old,
                to = new,
                vram_pct = format_args!("{pct:.1}%"),
                used_mb,
                budget_mb,
                offloaded_mb = demoted_bytes() >> 20,
                "vram governor: raised to Stage {new} (proactive VRAM->RAM offload & cache trim active)"
            );
            // Trigger immediate idle heap reclaim on stage escalation.
            crate::heaps::trim_idle_card_spare();
        } else {
            tracing::info!(
                from = old,
                to = new,
                vram_pct = format_args!("{pct:.1}%"),
                used_mb,
                budget_mb,
                offloaded_mb = demoted_bytes() >> 20,
                "vram governor: recovered to Stage {new}"
            );
        }
    } else if current >= 3 {
        crate::heaps::trim_idle_card_spare();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn governor_enters_stages_with_hysteresis_and_recovers_cleanly() {
        let mut s = State::new(80);
        // Below 80%: stays Stage 0.
        for _ in 0..100 {
            assert_eq!(s.step(799), None);
        }
        assert_eq!(s.stage, 0);

        // 80% for 44 frames: not yet; 45th frame enters Stage 1.
        for _ in 0..44 {
            assert_eq!(s.step(800), None);
        }
        assert_eq!(s.step(800), Some((0, 1)));
        assert_eq!(s.stage, 1);

        // Hovering at 76% (above exit_s1 = 74%): stays Stage 1 (no oscillation!).
        for _ in 0..200 {
            assert_eq!(s.step(760), None);
        }
        assert_eq!(s.stage, 1);

        // 88% for 89 frames -> stays Stage 1; 90th frame enters Stage 2.
        for _ in 0..89 {
            assert_eq!(s.step(880), None);
        }
        assert_eq!(s.step(880), Some((1, 2)));
        assert_eq!(s.stage, 2);

        // Emergency 94% spike -> Stage 3 in 8 frames.
        for _ in 0..7 {
            assert_eq!(s.step(940), None);
        }
        assert_eq!(s.step(940), Some((2, 3)));
        assert_eq!(s.stage, 3);

        // Drop to 70% -> steps down 3->2 (90f), 2->1 (150f), 1->0 (150f).
        for _ in 0..89 {
            assert_eq!(s.step(700), None);
        }
        assert_eq!(s.step(700), Some((3, 2)));
        for _ in 0..149 {
            assert_eq!(s.step(700), None);
        }
        assert_eq!(s.step(700), Some((2, 1)));
        for _ in 0..149 {
            assert_eq!(s.step(700), None);
        }
        assert_eq!(s.step(700), Some((1, 0)));
        assert_eq!(s.stage, 0);
    }

    #[test]
    fn emergency_spike_from_stage_0_jumps_straight_to_stage_3() {
        let mut s = State::new(80);
        for _ in 0..7 {
            assert_eq!(s.step(950), None);
        }
        assert_eq!(s.step(950), Some((0, 3)));
    }

    #[test]
    fn kept_mip_and_window_scaling_matches_stages() {
        let t = Thresholds::from_base_pct(80);
        assert_eq!(t.enter_s1, 800);
        assert_eq!(t.enter_s2, 880);
        assert_eq!(t.enter_s3, 940);
        assert_eq!(t.exit_s1, 740);
        assert_eq!(t.exit_s2, 820);
        assert_eq!(t.exit_s3, 890);
    }

    #[test]
    fn env_zero_completely_disables_governor() {
        const CHILD: &str = "LARP_TEST_GOVERNOR_OFF";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", std::thread::current().name().unwrap(), "--nocapture"])
                .env(CHILD, "1")
                .env("LARP_VRAM_GOVERNOR", "0")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("1 passed;"),
                "{stdout}{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        assert!(!enabled());
        let f = Figures {
            budget: 8 << 30,
            system: 8 << 30,
            used: (8 << 30) - (1 << 20),
        };
        for frame in 1..=100 {
            tick(frame, Some(f), 1);
        }
        assert_eq!(stage(), 0);
        assert!(demote_plan().is_none());
        assert_eq!(kept_mip_limit(256 << 20), 256 << 20);
        assert_eq!(mapped_window_idle_ms(30_000), 30_000);
        assert_eq!(pressure_floor(), 0);
        assert_eq!(streaming_quality_drop(), 0);
    }

    #[test]
    fn kept_mip_limit_softens_stage1_and_steps_down_later_stages() {
        assert_eq!(kept_mip_limit_for_stage(512 << 20, 0), 512 << 20);
        assert_eq!(kept_mip_limit_for_stage(512 << 20, 1), 256 << 20);
        assert_eq!(kept_mip_limit_for_stage(256 << 20, 1), 192 << 20);
        assert_eq!(kept_mip_limit_for_stage(128 << 20, 1), 128 << 20);
        assert_eq!(kept_mip_limit_for_stage(0, 1), 0);
        assert_eq!(kept_mip_limit_for_stage(512 << 20, 2), 64 << 20);
        assert_eq!(kept_mip_limit_for_stage(32 << 20, 2), 32 << 20);
        assert_eq!(kept_mip_limit_for_stage(512 << 20, 3), 0);
    }

    #[test]
    fn stage1_delays_streaming_quality_drop_until_after_300_frames() {
        let mut s = State::new(80);
        assert_eq!(s.streaming_quality_drop(), 0);

        for _ in 0..RAISE_S1_FRAMES - 1 {
            assert_eq!(s.step(800), None);
        }
        assert_eq!(s.step(800), Some((0, 1)));
        assert_eq!(s.stage, 1);
        assert_eq!(s.streaming_quality_drop(), 0);

        for _ in 0..STAGE1_QUALITY_DROP_FRAMES {
            assert_eq!(s.step(800), None);
            assert_eq!(s.streaming_quality_drop(), 0);
        }
        assert_eq!(s.step(800), None);
        assert_eq!(s.streaming_quality_drop(), 1);

        // Entering Stage 2 immediately sets drop = 2 after 90 frames at 88%.
        for _ in 0..RAISE_S2_FRAMES - 1 {
            assert_eq!(s.step(880), None);
        }
        assert_eq!(s.step(880), Some((1, 2)));
        assert_eq!(s.streaming_quality_drop(), 2);

        // Entering Stage 3 immediately sets drop = 3.
        for _ in 0..RAISE_S3_FRAMES - 1 {
            assert_eq!(s.step(940), None);
        }
        assert_eq!(s.step(940), Some((2, 3)));
        assert_eq!(s.streaming_quality_drop(), 3);

        // Recovering Stage 2 -> Stage 1 resets the 300-frame Stage 1 grace counter.
        for _ in 0..LOWER_S3_FRAMES - 1 {
            assert_eq!(s.step(700), None);
        }
        assert_eq!(s.step(700), Some((3, 2)));
        for _ in 0..LOWER_S2_FRAMES - 1 {
            assert_eq!(s.step(700), None);
        }
        assert_eq!(s.step(700), Some((2, 1)));
        assert_eq!(s.streaming_quality_drop(), 0);
    }

    #[test]
    fn batched_step_n_preserves_hysteresis_and_quality_drop_cadence() {
        let mut s = State::new(80);
        assert_eq!(s.step_n(800, 0), None);
        // 30 frames < 45 -> stays Stage 0; next 30 frames -> Stage 1.
        assert_eq!(s.step_n(800, 30), None);
        assert_eq!(s.step_n(800, 30), Some((0, 1)));
        assert_eq!(s.streaming_quality_drop(), 0);
        // Accumulate 300 frames at Stage 1, then step past 300.
        for _ in 0..10 {
            assert_eq!(s.step_n(800, 30), None);
            assert_eq!(s.streaming_quality_drop(), 0);
        }
        assert_eq!(s.step_n(800, 30), None);
        assert_eq!(s.streaming_quality_drop(), 1);
        // 30/60 frames at 88% stay at Stage 1; 90 frames -> Stage 2; 30 frames at 94% -> Stage 3.
        assert_eq!(s.step_n(880, 30), None);
        assert_eq!(s.step_n(880, 30), None);
        assert_eq!(s.step_n(880, 30), Some((1, 2)));
        assert_eq!(s.step_n(940, 30), Some((2, 3)));
        // 90 frames calm -> 3->2; 150 frames -> 2->1; 150 frames -> 1->0.
        assert_eq!(s.step_n(700, 90), Some((3, 2)));
        assert_eq!(s.step_n(700, 150), Some((2, 1)));
        assert_eq!(s.step_n(700, 150), Some((1, 0)));
    }

    #[test]
    fn proactive_demotion_blocks_with_headroom_above_512mb_and_keeps_emergency_paths() {
        for stage in [1, 2] {
            let blocked = super::super::proactive_moves_blocked_at(0, Some(513), false, stage);
            assert!(blocked);
            assert!(demote_plan_for(stage, blocked).is_none());

            let at_boundary = super::super::proactive_moves_blocked_at(0, Some(512), false, stage);
            assert!(!at_boundary);
            assert!(demote_plan_for(stage, at_boundary).is_some());

            let over_target = super::super::proactive_moves_blocked_at(1, Some(1024), false, stage);
            assert!(!over_target);
            assert!(demote_plan_for(stage, over_target).is_some());

            let over_budget = super::super::proactive_moves_blocked_at(0, Some(1024), true, stage);
            assert!(!over_budget);
            assert!(demote_plan_for(stage, over_budget).is_some());
        }
        assert!(!super::super::proactive_moves_blocked_at(0, Some(2048), false, 3));
        assert!(demote_plan_for(3, true).is_some());
    }
}
