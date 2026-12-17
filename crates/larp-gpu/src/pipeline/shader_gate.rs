// Copyright (C) 2026 the Kelvaroq contributors.
// SPDX-License-Identifier: GPL-3.0-or-later

use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, TryLockError};

use super::Shader;

const STRIPES: usize = 256;

static LOCKS: [Mutex<()>; STRIPES] = [const { Mutex::new(()) }; STRIPES];

static HELD: AtomicU64 = AtomicU64::new(0);
static WAITED: AtomicU64 = AtomicU64::new(0);

pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = mode_of(std::env::var("LARP_SHADER_GATE").ok().as_deref());
        tracing::info!(
            on,
            "pipelines: creations that share a program reach the driver one at a time (LARP_SHADER_GATE, =0 off)"
        );
        on
    })
}

fn mode_of(value: Option<&str>) -> bool {
    !value.is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false" | "no"))
}

thread_local! {
    static FAMILY: RefCell<Option<Vec<u16>>> = const { RefCell::new(None) };
    static HOLDING: Cell<bool> = const { Cell::new(false) };
}

fn stripe(hash: &str) -> u16 {
    let h = hash.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    });
    (h % STRIPES as u64) as u16
}

fn stripes<'a>(hashes: impl IntoIterator<Item = &'a str>) -> Vec<u16> {
    let mut out: Vec<u16> = hashes.into_iter().map(stripe).collect();
    out.sort_unstable();
    out.dedup();
    out
}

pub(crate) struct Scope {
    previous: Option<Vec<u16>>,
}

impl Drop for Scope {
    fn drop(&mut self) {
        let previous = self.previous.take();
        FAMILY.with_borrow_mut(|f| *f = previous);
    }
}

pub(crate) fn scope(shaders: &[Arc<Shader>]) -> Scope {
    scope_hashes(shaders.iter().map(|s| s.hash.as_str()))
}

pub(crate) fn scope_hashes<'a>(hashes: impl IntoIterator<Item = &'a str>) -> Scope {
    let family = on().then(|| stripes(hashes));
    let previous = FAMILY.with_borrow_mut(|f| std::mem::replace(f, family));
    Scope { previous }
}

pub(crate) struct Held {
    _guards: Vec<MutexGuard<'static, ()>>,
}

impl Drop for Held {
    fn drop(&mut self) {
        HOLDING.set(false);
    }
}

fn lock(stripes: &[u16]) -> Option<Held> {
    if stripes.is_empty() || HOLDING.get() {
        return None;
    }
    let mut waited = false;
    let guards: Vec<MutexGuard<'static, ()>> = stripes
        .iter()
        .map(|&i| {
            let lock = &LOCKS[usize::from(i)];
            match lock.try_lock() {
                Ok(guard) => guard,
                Err(TryLockError::Poisoned(e)) => e.into_inner(),
                Err(TryLockError::WouldBlock) => {
                    waited = true;
                    lock.lock().unwrap_or_else(|e| e.into_inner())
                }
            }
        })
        .collect();
    HOLDING.set(true);
    HELD.fetch_add(1, Relaxed);
    if waited && WAITED.fetch_add(1, Relaxed) == 0 {
        note_first_wait();
    }
    Some(Held { _guards: guards })
}

fn note_first_wait() {
    static SAID: AtomicBool = AtomicBool::new(false);
    if !SAID.swap(true, Relaxed) {
        tracing::info!(
            "pipelines: a creation waited for another one sharing a program (LARP_SHADER_GATE)"
        );
    }
}

pub(crate) fn hold() -> Option<Held> {
    let family = FAMILY.with_borrow(|f| f.clone())?;
    lock(&family)
}

#[allow(dead_code)]
pub(crate) fn release<T>(shaders: &[Arc<Shader>], value: T) {
    release_hashes(shaders.iter().map(|s| s.hash.as_str()), value);
}

#[allow(dead_code)]
pub(crate) fn release_hashes<'a, T>(hashes: impl IntoIterator<Item = &'a str>, value: T) {
    let _held = if on() { lock(&stripes(hashes)) } else { None };
    drop(value);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_defaults_on_and_respects_disable() {
        assert!(mode_of(None));
        assert!(mode_of(Some("")));
        assert!(mode_of(Some("1")));
        assert!(!mode_of(Some("0")));
        assert!(!mode_of(Some(" off ")));
        assert!(!mode_of(Some("false")));
        assert!(!mode_of(Some("no")));
    }

    #[test]
    fn stripes_are_sorted_and_deduplicated_regardless_of_input_order() {
        let ab = stripes(["0123456789abcdef", "fedcba9876543210", "0123456789abcdef"]);
        let ba = stripes(["fedcba9876543210", "0123456789abcdef"]);
        assert_eq!(ab, ba);
        assert!(ab.windows(2).all(|w| w[0] < w[1]));
    }

    #[test]
    fn nested_scopes_restore_outer_family_and_lock_order_avoids_deadlock() {
        let _outer = scope_hashes(["alpha"]);
        let inner = scope_hashes(["beta", "gamma"]);
        {
            let _held = hold().unwrap();
            assert!(hold().is_none(), "re-entrant hold must not deadlock");
        }
        drop(inner);
        assert_eq!(
            FAMILY.with_borrow(|f| f.clone()),
            Some(stripes(["alpha"]))
        );

        std::thread::scope(|s| {
            let t1 = s.spawn(|| {
                let _sc = scope_hashes(["h1", "h2"]);
                for _ in 0..50 {
                    let _h = hold();
                }
            });
            let t2 = s.spawn(|| {
                let _sc = scope_hashes(["h2", "h1"]);
                for _ in 0..50 {
                    let _h = hold();
                }
            });
            t1.join().unwrap();
            t2.join().unwrap();
        });
    }
}
