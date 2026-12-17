//! ~1 GiB untouched commit reserve held when margin is healthy and released
//! instantaneously on low commit margin or OOM retry.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};

use super::room::{self, Room};

const DEFAULT_MB: u64 = 1024;
const MEM_TOP_DOWN: u32 = 0x0010_0000;

fn asked_mb() -> u64 {
    static MB: OnceLock<u64> = OnceLock::new();
    *MB.get_or_init(|| {
        if !super::guard_on() {
            return 0;
        }
        std::env::var("LARP_COMMIT_RESERVE_MB")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(DEFAULT_MB)
    })
}

pub(crate) fn on() -> bool {
    asked_mb() > 0
}

pub(crate) fn size_mb(r: &Room, asked_mb: u64) -> u64 {
    if asked_mb == 0 || r.limit_mb == 0 {
        return 0;
    }
    let cap = (r.limit_mb / 10).max(256);
    if r.total_mb <= room::SMALL_PC_MB || r.job_limit_mb > 0 || r.limit_mb <= 32 * 1024 {
        asked_mb.min(cap)
    } else {
        0
    }
}

pub(crate) fn decide(r: &Room, held: bool, size_mb: u64) -> Option<bool> {
    let threshold = room::threshold_mb(r.limit_mb);
    if size_mb == 0 || threshold == 0 {
        return held.then_some(false);
    }
    if held {
        (r.margin_mb < threshold).then_some(false)
    } else {
        (r.margin_mb >= threshold + room::THRESHOLD_HYSTERESIS_MB + size_mb).then_some(true)
    }
}

static HELD: Mutex<Option<(usize, usize)>> = Mutex::new(None);
static COUNTS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

pub(crate) fn take(bytes: usize) -> Option<usize> {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc};
    let kind = MEM_COMMIT | MEM_RESERVE;
    // SAFETY: reserving untouched anonymous commit block from the OS.
    let at_top = unsafe { VirtualAlloc(std::ptr::null(), bytes, kind | MEM_TOP_DOWN, PAGE_READWRITE) };
    if !at_top.is_null() {
        return Some(at_top as usize);
    }
    // SAFETY: retry without top-down hint.
    let at = unsafe { VirtualAlloc(std::ptr::null(), bytes, kind, PAGE_READWRITE) };
    (!at.is_null()).then_some(at as usize)
}

pub(crate) fn give(at: usize) {
    use windows_sys::Win32::System::Memory::{MEM_RELEASE, VirtualFree};
    // SAFETY: `at` was returned by `VirtualAlloc(..., MEM_RESERVE)`.
    unsafe { VirtualFree(at as *mut _, 0, MEM_RELEASE) };
}

/// Immediately drops any held commit reserve, returning released bytes (`0` if none).
pub(crate) fn release_emergency() -> u64 {
    let Ok(mut held) = HELD.try_lock() else {
        return 0;
    };
    let Some((at, bytes)) = held.take() else {
        return 0;
    };
    drop(held);
    give(at);
    COUNTS[1].fetch_add(1, Relaxed);
    bytes as u64
}

pub(crate) fn look(r: &Room) -> bool {
    let asked = asked_mb();
    if asked == 0 {
        return false;
    }
    let size = size_mb(r, asked);
    let mut held = HELD.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    match decide(r, held.is_some(), size) {
        Some(true) => {
            let bytes = (size << 20) as usize;
            if let Some(at) = take(bytes) {
                *held = Some((at, bytes));
                COUNTS[0].fetch_add(1, Relaxed);
                tracing::info!(
                    size_mb = size,
                    margin_mb = r.margin_mb,
                    threshold_mb = room::threshold_mb(r.limit_mb),
                    "commit reserve: untouched reserve acquired"
                );
            }
            false
        }
        Some(false) => {
            let Some((at, bytes)) = held.take() else {
                return false;
            };
            drop(held);
            give(at);
            COUNTS[1].fetch_add(1, Relaxed);
            tracing::info!(
                freed_mb = bytes >> 20,
                margin_mb = r.margin_mb,
                "commit reserve: released back to OS"
            );
            true
        }
        None => false,
    }
}
