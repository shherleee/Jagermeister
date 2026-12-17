//! System commit headroom, Job Object commit limits, untouched commit reserve,
//! synchronous/background give-back, and OOM allocation retry guard.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows_sys::Win32::System::Memory::{GetProcessHeap, HeapCompact};

pub(crate) mod caps;
pub(crate) mod oom;
pub(crate) mod reserve;
pub(crate) mod room;

pub use oom::{Guarded, register_allocator_trim};

thread_local! {
    static GIVING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(crate) fn in_giver() -> bool {
    GIVING.with(std::cell::Cell::get)
}

fn parse_env_flag(raw: &str) -> bool {
    !matches!(raw.trim().to_ascii_lowercase().as_str(), "0" | "false" | "off" | "no")
}

/// Kill-switch: `LARP_COMMIT_GUARD=0` disables commit protection (reserve,
/// proactive give-back, OOM retry). Default: ON.
pub(crate) fn guard_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| !std::env::var("LARP_COMMIT_GUARD").is_ok_and(|v| !parse_env_flag(&v)))
}

/// Kill-switch: `LARP_COMMIT_GIVE_BACK=0` disables give-back on commit refusals
/// and pressure. Default: ON.
pub(crate) fn give_back_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        guard_on() && !std::env::var("LARP_COMMIT_GIVE_BACK").is_ok_and(|v| !parse_env_flag(&v))
    })
}

/// Returns remaining commit headroom allowed by the current Win32 Job Object
/// (`ProcessMemoryLimit` / `JobMemoryLimit`), or `None` if uncapped.
pub(crate) fn job_commit_headroom() -> Option<u64> {
    if !guard_on() {
        return None;
    }
    caps::job_commit_headroom()
}

pub(crate) fn spent_code(code: i32) -> bool {
    matches!(code, 1455 | 8 | 14)
}

const GAP: Duration = Duration::from_millis(250);
const POLL_EVERY: Duration = Duration::from_secs(1);

static GIVE_BACKS: AtomicU64 = AtomicU64::new(0);
static GIVEN_BYTES: AtomicU64 = AtomicU64::new(0);

struct Giver {
    asked: u64,
    done: u64,
    ended: Option<Instant>,
}

static GIVER: Mutex<Giver> = Mutex::new(Giver { asked: 0, done: 0, ended: None });
static WAKE: Condvar = Condvar::new();
static DONE: Condvar = Condvar::new();
static STARTED: AtomicBool = AtomicBool::new(false);

fn giver() -> std::sync::MutexGuard<'static, Giver> {
    GIVER.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Starts the background commit monitor & give-back worker (`"larp-commit"`).
/// Safe to call multiple times; spawns at most once.
pub fn start() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        if !guard_on() {
            tracing::info!("commit: guard disabled (LARP_COMMIT_GUARD=0)");
            return;
        }
        let r = caps::room_now();
        tracing::info!(
            margin_mb = r.margin_mb,
            available_mb = r.available_mb,
            limit_mb = r.limit_mb,
            job_limit_mb = r.job_limit_mb,
            give_back = give_back_on(),
            oom_retry = oom::retry_on(),
            reserve_on = reserve::on(),
            "commit: protection active (LARP_COMMIT_GUARD)"
        );
        reserve::look(&r);

        let made = std::thread::Builder::new().name("larp-commit".to_owned()).spawn(|| {
            let mut was_pressed = false;
            loop {
                let target = {
                    let mut g = giver();
                    if g.asked == g.done {
                        g = WAKE
                            .wait_timeout(g, POLL_EVERY)
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .0;
                    }
                    g.asked
                };
                let explicitly_asked = {
                    let g = giver();
                    g.done < target
                };

                let r = caps::room_now();
                let pressed = room::margin_pressed(r.margin_mb, r.limit_mb, was_pressed);
                was_pressed = pressed;
                let released_reserve = reserve::look(&r);

                if explicitly_asked || (give_back_on() && (pressed || r.pressed()) && !released_reserve) {
                    GIVING.with(|c| c.set(true));
                    give_back();
                    GIVING.with(|c| c.set(false));
                }

                if explicitly_asked {
                    let mut g = giver();
                    g.done = target;
                    g.ended = Some(Instant::now());
                    DONE.notify_all();
                }
            }
        });
        match made {
            Ok(_) => STARTED.store(true, Relaxed),
            Err(e) => tracing::warn!(error = %e, "commit: failed to start monitor thread"),
        }
    });
}

fn ask_give_back() -> u64 {
    let mut g = giver();
    if g.asked == g.done && g.ended.is_some_and(|at| at.elapsed() < GAP) {
        return g.done;
    }
    if g.asked == g.done {
        g.asked += 1;
        WAKE.notify_one();
    }
    g.asked
}

/// Triggers an asynchronous give-back and waits at most `wait` for completion.
pub(crate) fn short_wait(wait: Duration) {
    if !give_back_on() {
        return;
    }
    let _ = reserve::release_emergency();
    if in_giver() {
        return;
    }
    if !STARTED.load(Relaxed) {
        GIVING.with(|c| c.set(true));
        give_back();
        GIVING.with(|c| c.set(false));
        return;
    }
    let target = ask_give_back();
    let g = giver();
    drop(
        DONE.wait_timeout_while(g, wait, |g| g.done < target)
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    );
}

fn give_back() -> u64 {
    let reserve_freed = reserve::release_emergency();
    let pool = crate::shadow::trim_pool();
    let kept = crate::mips::drop_kept_all();
    let heaps = crate::heaps::trim_for_commit();
    let cards = crate::card_pool::trim(0);
    let slabs = crate::copyslab::trim_all();
    crate::ownedslab::trim_idle_card();
    crate::rt::trim_spare_slabs();
    // SAFETY: process heap handle returned by GetProcessHeap is valid for process lifetime.
    unsafe { HeapCompact(GetProcessHeap(), 0) };
    oom::run_allocator_trim();

    let total = reserve_freed + pool + kept + heaps + cards + slabs;
    GIVE_BACKS.fetch_add(1, Relaxed);
    GIVEN_BYTES.fetch_add(total, Relaxed);
    if total > 0 {
        tracing::warn!(
            reserve_mb = reserve_freed >> 20,
            pool_mb = pool >> 20,
            kept_mips_mb = kept >> 20,
            heaps_mb = heaps >> 20,
            card_pool_mb = cards >> 20,
            copy_slabs_mb = slabs >> 20,
            give_backs = GIVE_BACKS.load(Relaxed),
            "commit: released reclaimable caches under commit pressure"
        );
    }
    total
}

/// Retries a title/host commit allocation that fails with `ERROR_COMMITMENT_LIMIT`
/// (1455), `ERROR_NOT_ENOUGH_MEMORY` (8), or `ERROR_OUTOFMEMORY` (14) after
/// releasing reserve and trimming caches.
#[allow(dead_code)]
pub fn for_title<T>(what: &'static str, bytes: u64, mut once: impl FnMut() -> Result<T, i32>) -> Result<T, i32> {
    let code = match once() {
        Ok(v) => return Ok(v),
        Err(c) => c,
    };
    if !spent_code(code) || !give_back_on() {
        return Err(code);
    }
    let began = Instant::now();
    let most = Duration::from_secs(5);
    let mut last = code;
    let mut pause_ms = 20u64;
    for attempt in 1..=8 {
        if began.elapsed() >= most {
            break;
        }
        short_wait(Duration::from_millis(250));
        std::thread::sleep(Duration::from_millis(pause_ms));
        pause_ms = (pause_ms * 2).min(250);
        match once() {
            Ok(v) => {
                tracing::warn!(bytes, attempt, "commit: {what}: recovered after give-back");
                return Ok(v);
            }
            Err(c) if spent_code(c) => last = c,
            Err(c) => return Err(c),
        }
    }
    Err(last)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn job_limit_and_room_clamping_picks_tightest_bound() {
        let job = room::Job {
            process_limit_mb: 16_384,
            job_limit_mb: 12_288,
        };
        assert_eq!(job.limit_mb(), 12_288);
        // System has 32 GiB commit total and 20 GiB free, but job cap is 12 GiB
        // and private commit is 10 GiB -> tightest headroom is 2 GiB (2048 MiB).
        let r = room::room_of([16_384, 8_000, 32_768, 20_480], job, 10_240);
        assert_eq!(r.limit_mb, 12_288);
        assert_eq!(r.margin_mb, 2_048);
        assert_eq!(r.committed_mb, 10_240);
    }

    #[test]
    fn reserve_decision_releases_below_threshold_and_rearms_with_hysteresis() {
        let high = room::Room {
            margin_mb: 8_192,
            available_mb: 8_192,
            total_mb: 16_384,
            committed_mb: 8_192,
            limit_mb: 16_384,
            job_limit_mb: 0,
        };
        let size = reserve::size_mb(&high, 1024);
        assert_eq!(size, 1024);
        assert_eq!(reserve::decide(&high, false, size), Some(true));

        let low = room::Room {
            margin_mb: 1_200,
            ..high
        };
        assert_eq!(reserve::decide(&low, true, size), Some(false));
        assert_eq!(reserve::decide(&low, false, size), None);
    }

    #[test]
    fn reserve_virtual_alloc_and_free_roundtrip() {
        let page = 64 * 1024usize;
        let ptr = reserve::take(page).expect("VirtualAlloc small commit reserve");
        assert_ne!(ptr, 0);
        reserve::give(ptr);
    }

    #[test]
    fn for_title_retries_on_commitment_limit_code_and_succeeds() {
        let mut attempts = 0;
        let res = for_title("test-alloc", 4096, || {
            attempts += 1;
            if attempts < 3 { Err(1455) } else { Ok(42usize) }
        });
        assert_eq!(res, Ok(42));
        assert_eq!(attempts, 3);
    }
}
