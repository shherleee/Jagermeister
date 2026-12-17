//! Lightweight render-phase tracking used by CPU spin/futex policies.
//!
//! The title's render half runs inside `frame_run_render_phases`. Tracking is
//! enabled before the title starts; each thread keeps its own nesting depth so
//! an abandoned entry is cleaned up when the thread exits.

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::OnceLock;
use std::time::Instant;

static TRACK_RUN_PHASES: AtomicBool = AtomicBool::new(false);
static RUN_PHASES_DEPTH: AtomicU32 = AtomicU32::new(0);
static T0: OnceLock<Instant> = OnceLock::new();

struct LocalPhaseDepth(Cell<u32>);
impl Drop for LocalPhaseDepth {
    fn drop(&mut self) {
        if self.0.get() > 0 {
            self.0.set(0);
            let _ = RUN_PHASES_DEPTH.fetch_update(Ordering::AcqRel, Ordering::Relaxed, |d| {
                Some(d.saturating_sub(1))
            });
        }
    }
}
thread_local! {
    static LOCAL_RUN_PHASES_DEPTH: LocalPhaseDepth = const { LocalPhaseDepth(Cell::new(0)) };
}

/// Optional phase log initialization (no-op in this build; kept for callers).
pub fn init() {
    let _ = T0.set(Instant::now());
}

/// Always false here: no per-frame phase log file is written.
#[inline]
pub fn enabled() -> bool {
    false
}

/// Enable process-wide render phase tracking before the title starts.
pub fn enable_run_phases_tracking() {
    TRACK_RUN_PHASES.store(true, Ordering::Relaxed);
}

/// Returns `true` while any thread is inside `run_phases` (the render half),
/// when tracking has been enabled independently of a phase log.
#[inline]
pub fn in_run_phases() -> bool {
    RUN_PHASES_DEPTH.load(Ordering::Acquire) != 0
}

#[inline]
pub fn now_us() -> u64 {
    T0.get().map_or(0, |t0| t0.elapsed().as_micros() as u64)
}

pub fn run_phases_enter() {
    let became_active = TRACK_RUN_PHASES.load(Ordering::Relaxed)
        && LOCAL_RUN_PHASES_DEPTH.with(|d| {
            let cur = d.0.get();
            if let Some(next) = cur.checked_add(1) {
                d.0.set(next);
                cur == 0
            } else {
                false
            }
        });
    if became_active {
        RUN_PHASES_DEPTH.fetch_add(1, Ordering::Release);
    }
}

pub fn run_phases_exit() {
    let became_inactive = TRACK_RUN_PHASES.load(Ordering::Relaxed)
        && LOCAL_RUN_PHASES_DEPTH.with(|d| {
            let cur = d.0.get();
            if cur > 0 {
                let next = cur - 1;
                d.0.set(next);
                next == 0
            } else {
                false
            }
        });
    if became_inactive {
        let _ = RUN_PHASES_DEPTH.fetch_update(Ordering::AcqRel, Ordering::Relaxed, |d| {
            Some(d.saturating_sub(1))
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn in_run_phases_tracks_nesting_cross_thread_isolation_and_thread_exit_cleanup() {
        enable_run_phases_tracking();
        assert!(!in_run_phases());
        run_phases_exit();
        assert!(!in_run_phases());

        run_phases_enter();
        assert!(in_run_phases());
        std::thread::spawn(|| {
            run_phases_exit();
        })
        .join()
        .expect("join helper");
        assert!(in_run_phases());

        run_phases_enter();
        assert!(in_run_phases());
        run_phases_exit();
        assert!(in_run_phases());
        run_phases_exit();
        assert!(!in_run_phases());

        std::thread::spawn(|| {
            run_phases_enter();
            assert!(in_run_phases());
        })
        .join()
        .expect("join abandoned-enter thread");
        assert!(!in_run_phases());
    }
}
