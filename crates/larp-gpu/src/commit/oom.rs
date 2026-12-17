//! Transparent fast-path `GlobalAlloc` wrapper that preserves `mimalloc`'s
//! lock-free fast path on every non-null allocation and only releases the
//! commit reserve / triggers cache give-back on OOM before retrying.

use std::alloc::{GlobalAlloc, Layout};
use std::cell::Cell;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

static ALLOCATOR_TRIM: AtomicUsize = AtomicUsize::new(0);
static OOM_RETRIES_OK: AtomicU64 = AtomicU64::new(0);
static OOM_RETRIES_FAIL: AtomicU64 = AtomicU64::new(0);

thread_local! {
    static IN_RETRY: Cell<bool> = const { Cell::new(false) };
}

fn parse_env_flag(raw: &str) -> bool {
    !matches!(raw.trim().to_ascii_lowercase().as_str(), "0" | "false" | "off" | "no")
}

/// Kill-switch: `LARP_OOM_RETRY=0` (or `LARP_COMMIT_GUARD=0`) disables global
/// allocator OOM retry loops. Default: ON.
pub(crate) fn retry_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        super::guard_on() && !std::env::var("LARP_OOM_RETRY").is_ok_and(|v| !parse_env_flag(&v))
    })
}

/// Registers an optional allocator collection callback (e.g. `mi_collect(true)`)
/// invoked during OOM recovery and commit give-back.
pub fn register_allocator_trim(trim: fn()) {
    ALLOCATOR_TRIM.store(trim as usize, Ordering::Release);
}

pub(crate) fn run_allocator_trim() {
    let f = ALLOCATOR_TRIM.load(Ordering::Acquire);
    if f != 0 {
        // SAFETY: `register_allocator_trim` only stores a `fn()` pointer.
        let trim: fn() = unsafe { std::mem::transmute::<usize, fn()>(f) };
        trim();
    }
}

fn retry_alloc(layout: Layout, mut ask: impl FnMut() -> *mut u8) -> *mut u8 {
    if layout.size() == 0 || !retry_on() {
        return std::ptr::null_mut();
    }
    if IN_RETRY.with(Cell::get) {
        return std::ptr::null_mut();
    }
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            IN_RETRY.with(|c| c.set(false));
        }
    }
    IN_RETRY.with(|c| c.set(true));
    let _reset = Reset;

    if super::reserve::release_emergency() > 0 {
        let p = ask();
        if !p.is_null() {
            OOM_RETRIES_OK.fetch_add(1, Ordering::Relaxed);
            return p;
        }
    }

    let began = Instant::now();
    let max_wait = Duration::from_millis(600);
    for step in 0..3 {
        if began.elapsed() >= max_wait {
            break;
        }
        super::short_wait(Duration::from_millis(150));
        run_allocator_trim();
        let p = ask();
        if !p.is_null() {
            OOM_RETRIES_OK.fetch_add(1, Ordering::Relaxed);
            return p;
        }
        if step < 2 {
            std::thread::sleep(Duration::from_millis(25 * (step + 1)));
        }
    }
    OOM_RETRIES_FAIL.fetch_add(1, Ordering::Relaxed);
    std::ptr::null_mut()
}

/// Global allocator wrapper keeping the underlying allocator's fast path
/// untouched when allocations succeed, falling back to emergency commit
/// give-back and retry on null return.
pub struct Guarded<A>(pub A);

// SAFETY: delegates directly to inner `GlobalAlloc` `A`; `retry_alloc` is
// guarded against re-entrancy on the same thread and preserves `GlobalAlloc`
// invariants (`alloc`, `alloc_zeroed`, `dealloc`, `realloc`).
unsafe impl<A: GlobalAlloc> GlobalAlloc for Guarded<A> {
    #[inline]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: caller upholds `GlobalAlloc::alloc` contract.
        let p = unsafe { self.0.alloc(layout) };
        if !p.is_null() {
            return p;
        }
        retry_alloc(layout, || unsafe { self.0.alloc(layout) })
    }

    #[inline]
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: caller upholds `GlobalAlloc::alloc_zeroed` contract.
        let p = unsafe { self.0.alloc_zeroed(layout) };
        if !p.is_null() {
            return p;
        }
        retry_alloc(layout, || unsafe { self.0.alloc_zeroed(layout) })
    }

    #[inline]
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: caller upholds `GlobalAlloc::dealloc` contract.
        unsafe { self.0.dealloc(ptr, layout) };
    }

    #[inline]
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: caller upholds `GlobalAlloc::realloc` contract.
        let p = unsafe { self.0.realloc(ptr, layout, new_size) };
        if !p.is_null() || new_size == 0 {
            return p;
        }
        let Ok(new_layout) = Layout::from_size_align(new_size, layout.align()) else {
            return std::ptr::null_mut();
        };
        retry_alloc(new_layout, || unsafe { self.0.realloc(ptr, layout, new_size) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    static TRIM_CALLED: AtomicBool = AtomicBool::new(false);

    struct MockOomThenOkAlloc {
        attempts: AtomicUsize,
        buf: std::sync::Mutex<[u8; 64]>,
    }

    unsafe impl GlobalAlloc for MockOomThenOkAlloc {
        unsafe fn alloc(&self, _layout: Layout) -> *mut u8 {
            let n = self.attempts.fetch_add(1, Ordering::Relaxed);
            if n == 0 {
                std::ptr::null_mut()
            } else {
                self.buf.lock().unwrap().as_mut_ptr()
            }
        }

        unsafe fn dealloc(&self, _ptr: *mut u8, _layout: Layout) {}
    }

    fn mock_trim() {
        TRIM_CALLED.store(true, Ordering::Release);
    }

    #[test]
    fn guarded_fast_path_and_oom_retry_recovers_after_trim() {
        register_allocator_trim(mock_trim);
        TRIM_CALLED.store(false, Ordering::Release);
        let alloc = Guarded(MockOomThenOkAlloc {
            attempts: AtomicUsize::new(0),
            buf: std::sync::Mutex::new([0u8; 64]),
        });
        let layout = Layout::from_size_align(32, 8).unwrap();
        let ptr = unsafe { alloc.alloc(layout) };
        assert!(!ptr.is_null(), "OOM retry should recover on second attempt");
        assert!(TRIM_CALLED.load(Ordering::Acquire), "allocator trim callback should run during OOM recovery");
        assert_eq!(alloc.0.attempts.load(Ordering::Relaxed), 2);
    }
}
