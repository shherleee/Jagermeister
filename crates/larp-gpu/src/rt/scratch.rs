//! Per-thread scratch vector reuse for `rt::record_jobs` (`LARP_RT_RECORD_SCRATCH`,
//! on by default; `0` disables).
//!
//! Lifetimes: every vector is cleared (in reverse declaration order, matching local
//! drop order) before being returned to TLS so no `ID3D12Resource`, `Arc<Range>`,
//! or `Arc<Live>` outlives the call. The TLS slot is only borrowed during `take()`
//! and `give()`, so re-entrant calls on the same thread cleanly allocate fresh lists
//! without panicking.

use std::cell::RefCell;
use std::sync::{Arc, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;

use super::{InstanceTable, Range, SizeSlot};

fn enabled_from(value: Option<&str>) -> bool {
    !value.is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false" | "no"))
}

/// Whether `LARP_RT_RECORD_SCRATCH` is enabled (on by default; `0`/`off`/`false`/`no` disables).
pub(super) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| enabled_from(std::env::var("LARP_RT_RECORD_SCRATCH").ok().as_deref()))
}

/// `record_jobs`' reusable lists, wrapped in a drop-safe [`Guard`] that clears every
/// vector in reverse declaration order and returns allocations to TLS on any exit path.
#[derive(Default)]
pub(super) struct Lists {
    pub(super) written: Vec<ID3D12Resource>,
    pub(super) tables: Vec<(usize, InstanceTable)>,
    pub(super) descs: Vec<(
        D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC,
        usize,
        Option<SizeSlot>,
    )>,
    pub(super) build_resources: Vec<ID3D12Resource>,
    pub(super) build_memory: Vec<(Result<u64, u64>, u64, u64)>,
    pub(super) writes: Vec<(usize, Arc<Range>)>,
    pub(super) barriers: Vec<D3D12_RESOURCE_BARRIER>,
}

/// Drop-safe borrow of a thread's reusable [`Lists`].
pub(super) struct Guard(Option<Lists>);

impl std::ops::Deref for Guard {
    type Target = Lists;

    fn deref(&self) -> &Self::Target {
        self.0.as_ref().expect("scratch Guard dropped")
    }
}

impl std::ops::DerefMut for Guard {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.0.as_mut().expect("scratch Guard dropped")
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        let Some(mut lists) = self.0.take() else { return };
        // Clear in reverse declaration order so no GPU resources or Arcs outlive the call.
        lists.barriers.clear();
        lists.writes.clear();
        lists.build_memory.clear();
        lists.build_resources.clear();
        lists.descs.clear();
        lists.tables.clear();
        lists.written.clear();
        if on() {
            let _ = KEPT.try_with(|k| {
                if let Ok(mut g) = k.try_borrow_mut() {
                    *g = lists;
                }
            });
        }
    }
}

thread_local! {
    static KEPT: RefCell<Lists> = RefCell::new(Lists::default());
}

/// Takes this thread's cached lists from its last call (or fresh ones if off / re-entrant).
pub(super) fn take() -> Guard {
    if !on() {
        return Guard(Some(Lists::default()));
    }
    let lists = KEPT
        .try_with(|k| k.try_borrow_mut().map(|mut g| std::mem::take(&mut *g)).unwrap_or_default())
        .unwrap_or_default();
    Guard(Some(lists))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scratch_lists_clear_on_give_and_preserve_capacity() {
        assert!(enabled_from(None));
        assert!(!enabled_from(Some("0")));

        let cap = {
            let mut lists = take();
            lists.build_memory.push((Ok(0x1000), 256, 512));
            let cap = lists.build_memory.capacity();
            assert!(cap >= 1);

            let reentrant = take();
            assert!(reentrant.build_memory.is_empty());
            drop(reentrant);

            cap
        };

        let reused = take();
        assert!(reused.build_memory.is_empty());
        assert!(reused.build_memory.capacity() >= cap);
    }
}
