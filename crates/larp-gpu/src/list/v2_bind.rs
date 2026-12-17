#![deny(unsafe_code)]

use std::sync::OnceLock;

pub(crate) fn enabled() -> bool {
    #[cfg(test)]
    match TEST_BIND_DEDUP_OVERRIDE.load(std::sync::atomic::Ordering::Relaxed) {
        1 => return false,
        2 => return true,
        _ => {}
    }
    env_enabled()
}

pub(crate) fn env_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        let enabled = !std::env::var("LARP_V2_BIND_DEDUP").is_ok_and(|value| {
            let value = value.trim();
            ["0", "false", "off", "no"].iter().any(|off| value.eq_ignore_ascii_case(off))
        });
        tracing::info!(enabled, "command lists: v2 redundant bind dedup (LARP_V2_BIND_DEDUP)");
        enabled
    })
}

#[cfg(test)]
pub(crate) static TEST_BIND_DEDUP_OVERRIDE: std::sync::atomic::AtomicU8 =
    std::sync::atomic::AtomicU8::new(0);

#[cfg(test)]
pub(crate) struct BindDedupOverride {
    previous: u8,
    _guard: std::sync::MutexGuard<'static, ()>,
}

#[cfg(test)]
impl BindDedupOverride {
    pub(crate) fn new(enabled: bool) -> Self {
        Self::set(if enabled { 2 } else { 1 })
    }

    #[allow(dead_code)]
    pub(crate) fn use_env() -> Self {
        Self::set(0)
    }

    fn set(mode: u8) -> Self {
        use std::sync::{Mutex, atomic::Ordering::Relaxed};
        static LOCK: Mutex<()> = Mutex::new(());
        let guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let previous = TEST_BIND_DEDUP_OVERRIDE.swap(mode, Relaxed);
        Self { previous, _guard: guard }
    }
}

#[cfg(test)]
impl Drop for BindDedupOverride {
    fn drop(&mut self) {
        TEST_BIND_DEDUP_OVERRIDE.store(self.previous, std::sync::atomic::Ordering::Relaxed);
    }
}

pub(crate) const MAX_ROOT_PARAMS: usize = 64;
pub(crate) const MAX_ROOT_DWORDS: usize = 64;
pub(crate) const MAX_RTVS: usize = 8;

fn range_mask(base: usize, len: usize) -> u64 {
    match len {
        0 => 0,
        64 => u64::MAX,
        _ => ((1 << len) - 1) << base,
    }
}

#[derive(Clone, Copy)]
pub(crate) struct SentPoint {
    param_valid: u64,
    const_alloc: u64,
    slot_kinds: [u8; MAX_ROOT_PARAMS],
    slot_values: [u64; MAX_ROOT_PARAMS],
    const_values: [u32; MAX_ROOT_DWORDS],
    const_valid: u64,
    const_base: [u8; MAX_ROOT_PARAMS],
    const_len: [u8; MAX_ROOT_PARAMS],
    const_cursor: u8,
}

impl SentPoint {
    pub(crate) const EMPTY: Self = Self {
        param_valid: 0,
        const_alloc: 0,
        slot_kinds: [0; MAX_ROOT_PARAMS],
        slot_values: [0; MAX_ROOT_PARAMS],
        const_values: [0; MAX_ROOT_DWORDS],
        const_valid: 0,
        const_base: [0; MAX_ROOT_PARAMS],
        const_len: [0; MAX_ROOT_PARAMS],
        const_cursor: 0,
    };

    pub(crate) fn clear(&mut self) {
        self.param_valid = 0;
        self.const_alloc = 0;
        self.const_valid = 0;
        self.const_cursor = 0;
    }

    pub(crate) fn current_cbv(&self, param: u32, cbv_kind: u8) -> Option<u64> {
        let p = param as usize;
        if p < MAX_ROOT_PARAMS && self.param_valid & (1 << p) != 0 && self.slot_kinds[p] == cbv_kind {
            Some(self.slot_values[p])
        } else {
            None
        }
    }

    pub(crate) fn forget(&mut self, param: u32, const_kind: u8) {
        let p = param as usize;
        if p < MAX_ROOT_PARAMS && self.param_valid & (1 << p) != 0 {
            self.param_valid &= !(1 << p);
            if self.slot_kinds[p] == const_kind && self.const_alloc & (1 << p) != 0 {
                // Keep const_base/const_len allocated so repeated forget + re-set
                // reuses the same slice instead of advancing const_cursor.
                self.const_valid &= !range_mask(self.const_base[p] as usize, self.const_len[p] as usize);
            }
        }
    }

    fn clear_constants(&mut self, p: usize) {
        if self.const_alloc & (1 << p) != 0 {
            self.const_valid &= !range_mask(self.const_base[p] as usize, self.const_len[p] as usize);
        }
    }

    pub(crate) fn check_and_update_slot(&mut self, param: u32, kind: u8, value: u64) -> bool {
        let p = param as usize;
        if p >= MAX_ROOT_PARAMS {
            return true;
        }
        let bit = 1 << p;
        if self.param_valid & bit != 0 {
            if self.slot_kinds[p] == kind && self.slot_values[p] == value {
                return false;
            }
            self.clear_constants(p);
        }
        self.param_valid |= bit;
        self.slot_kinds[p] = kind;
        self.slot_values[p] = value;
        true
    }

    pub(crate) fn check_and_update_constants(
        &mut self,
        param: u32,
        const_kind: u8,
        values: &[u32],
    ) -> Option<(usize, usize)> {
        let p = param as usize;
        let len = values.len();
        if len == 0 {
            return None;
        }
        if p >= MAX_ROOT_PARAMS {
            return Some((0, len));
        }
        let bit = 1u64 << p;
        let valid = self.param_valid & bit != 0;
        let allocated = self.const_alloc & bit != 0;
        if valid && allocated && self.slot_kinds[p] == const_kind && self.const_len[p] as usize == len {
            let base = self.const_base[p] as usize;
            let known = self.const_valid >> base;
            let mut diff = 0u64;
            for (i, (&old, &value)) in self.const_values[base..base + len].iter().zip(values).enumerate() {
                if known & (1 << i) == 0 || old != value {
                    diff |= 1 << i;
                }
            }
            if diff == 0 {
                return None;
            }
            let first = diff.trailing_zeros() as usize;
            let last = 63 - diff.leading_zeros() as usize;
            let count = last - first + 1;
            self.const_values[base + first..=base + last].copy_from_slice(&values[first..=last]);
            self.const_valid |= range_mask(base + first, count);
            return Some((first, count));
        }

        if allocated && self.const_len[p] as usize == len {
            let base = self.const_base[p] as usize;
            self.param_valid |= bit;
            self.slot_kinds[p] = const_kind;
            self.slot_values[p] = 0;
            self.const_values[base..base + len].copy_from_slice(values);
            self.const_valid |= range_mask(base, len);
            return Some((0, len));
        }

        if allocated {
            self.clear_constants(p);
            self.const_alloc &= !bit;
        }
        let base = self.const_cursor as usize;
        if len > MAX_ROOT_DWORDS - base {
            self.param_valid &= !bit;
            return Some((0, len));
        }
        self.const_cursor = (base + len) as u8;
        self.const_base[p] = base as u8;
        self.const_len[p] = len as u8;
        self.const_alloc |= bit;
        self.param_valid |= bit;
        self.slot_kinds[p] = const_kind;
        self.slot_values[p] = 0;
        self.const_values[base..base + len].copy_from_slice(values);
        self.const_valid |= range_mask(base, len);
        Some((0, len))
    }
}

/// Content key for one bound render target view. Keyed by resolved host resource,
/// bounds, and view description rather than CPU descriptor handle address because
/// host scratch RTV/DSV descriptor slots are overwritten in place.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct OmTargetKey {
    pub(crate) host_resource: usize,
    pub(crate) bounds: (u32, u32),
    pub(crate) described: u32,
    pub(crate) desc: [u32; 6],
}

/// Content key for a bound depth-stencil view.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct OmDepthKey {
    pub(crate) host_resource: usize,
    pub(crate) described: u32,
    pub(crate) desc: [u32; 6],
}

#[derive(Clone, Copy, Default)]
pub(crate) struct HostOmState {
    valid: bool,
    rtv_count: u8,
    rtvs: [OmTargetKey; MAX_RTVS],
    dsv: Option<OmDepthKey>,
}

impl HostOmState {
    pub(crate) fn clear(&mut self) {
        self.valid = false;
    }

    pub(crate) fn set_empty(&mut self) {
        self.valid = true;
        self.rtv_count = 0;
        self.dsv = None;
    }

    pub(crate) fn check_and_update(&mut self, rtvs: &[OmTargetKey], dsv: Option<OmDepthKey>) -> bool {
        if rtvs.len() > MAX_RTVS {
            self.clear();
            return true;
        }
        if self.valid && self.rtv_count as usize == rtvs.len() && self.dsv == dsv && &self.rtvs[..rtvs.len()] == rtvs {
            return false;
        }
        self.valid = true;
        self.rtv_count = rtvs.len() as u8;
        self.rtvs[..rtvs.len()].copy_from_slice(rtvs);
        self.dsv = dsv;
        true
    }
}

#[derive(Clone, Copy)]
pub(crate) struct FastSent {
    points: [SentPoint; 2],
    om: HostOmState,
    topology: Option<i32>,
    #[cfg(test)]
    pub(crate) elisions: Elisions,
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Elisions {
    pub(crate) slots: u64,
    pub(crate) constants: u64,
    pub(crate) om: u64,
    pub(crate) topology: u64,
}

impl FastSent {
    pub(crate) fn new() -> Self {
        Self {
            points: [SentPoint::EMPTY; 2],
            om: HostOmState::default(),
            topology: None,
            #[cfg(test)]
            elisions: Elisions::default(),
        }
    }

    pub(crate) fn begin(&mut self, compute: bool) {
        if compute {
            self.invalidate_compute();
        } else {
            self.points[0].clear();
        }
    }

    pub(crate) fn invalidate_all(&mut self) {
        self.points[0].clear();
        self.invalidate_compute();
        self.om.clear();
        self.topology = None;
    }

    pub(crate) fn invalidate_compute(&mut self) {
        self.points[1].clear();
    }

    pub(crate) fn check_and_update_om(&mut self, rtvs: &[OmTargetKey], dsv: Option<OmDepthKey>) -> bool {
        let emit = self.om.check_and_update(rtvs, dsv);
        #[cfg(test)]
        if !emit {
            self.elisions.om += 1;
        }
        emit
    }

    pub(crate) fn set_om_empty(&mut self) {
        self.om.set_empty();
    }

    pub(crate) fn clear_om(&mut self) {
        self.om.clear();
    }

    pub(crate) fn check_and_update_topology(&mut self, host_topo: i32) -> bool {
        let emit = self.topology != Some(host_topo);
        self.topology = Some(host_topo);
        #[cfg(test)]
        if !emit {
            self.elisions.topology += 1;
        }
        emit
    }

    pub(crate) fn current_cbv(&self, compute: bool, param: u32, cbv_kind: u8) -> Option<u64> {
        self.points[usize::from(compute)].current_cbv(param, cbv_kind)
    }

    pub(crate) fn forget(&mut self, compute: bool, param: u32, const_kind: u8) {
        self.points[usize::from(compute)].forget(param, const_kind);
    }

    pub(crate) fn check_and_update_slot(&mut self, compute: bool, param: u32, kind: u8, value: u64) -> bool {
        let emit = self.points[usize::from(compute)].check_and_update_slot(param, kind, value);
        #[cfg(test)]
        if !emit {
            self.elisions.slots += 1;
        }
        emit
    }

    pub(crate) fn check_and_update_constants(
        &mut self,
        compute: bool,
        param: u32,
        const_kind: u8,
        values: &[u32],
    ) -> Option<(usize, usize)> {
        let span = self.points[usize::from(compute)].check_and_update_constants(param, const_kind, values);
        #[cfg(test)]
        if span.is_none() && !values.is_empty() {
            self.elisions.constants += 1;
        }
        span
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fast_sent_dedups_slots_and_partial_constants_zero_alloc() {
        const { assert!(!std::mem::needs_drop::<FastSent>()) };
        let mut sent = FastSent::new();
        let (srv, cbv, uav, table, constants) = (1, 2, 3, 4, 5);
        for (param, kind) in [srv, cbv, uav, table].into_iter().enumerate() {
            let param = param as u32;
            assert!(sent.check_and_update_slot(false, param, kind, 256));
            assert!(!sent.check_and_update_slot(false, param, kind, 256));
        }
        assert_eq!(sent.current_cbv(false, 1, cbv), Some(256));
        assert_eq!(sent.current_cbv(true, 1, cbv), None);
        assert!(sent.check_and_update_slot(true, 1, cbv, 512));
        assert!(sent.check_and_update_slot(false, 1, srv, 256));
        assert_eq!(sent.current_cbv(false, 1, cbv), None);
        assert!(sent.check_and_update_slot(false, 1, cbv, 256));

        let mut words = [1, 2, 3, 4, 5, 6];
        assert_eq!(sent.check_and_update_constants(false, 4, constants, &words), Some((0, 6)));
        assert_eq!(sent.check_and_update_constants(false, 4, constants, &words), None);
        words[2] = 42;
        words[4] = 99;
        assert_eq!(sent.check_and_update_constants(false, 4, constants, &words), Some((2, 3)));
        assert_eq!(sent.check_and_update_constants(false, 4, constants, &words), None);
        assert_eq!(sent.check_and_update_constants(false, 4, constants, &[]), None);
        // Repeated forget + re-set reuses the allocated constant slice without exhausting const_cursor.
        for _ in 0..32 {
            sent.forget(false, 4, constants);
            assert_eq!(sent.check_and_update_constants(false, 4, constants, &words), Some((0, 6)));
            assert_eq!(sent.check_and_update_constants(false, 4, constants, &words), None);
        }
        sent.forget(false, 1, constants);
        assert!(sent.check_and_update_slot(false, 1, cbv, 256));

        let rt_a = OmTargetKey { host_resource: 0x1000, bounds: (1920, 1080), described: 1, desc: [28, 4, 0, 0, 0, 0] };
        let rt_a_mip1 = OmTargetKey { desc: [28, 4, 1, 0, 0, 0], ..rt_a };
        let rt_b = OmTargetKey { host_resource: 0x2000, ..rt_a };
        let dsv_a = OmDepthKey { host_resource: 0x3000, described: 1, desc: [40, 3, 0, 0, 0, 0] };
        let dsv_a_ro = OmDepthKey { desc: [40, 3, 1, 0, 0, 0], ..dsv_a };
        let dsv_b = OmDepthKey { host_resource: 0x4000, ..dsv_a };
        assert!(sent.check_and_update_om(&[rt_a, rt_b], Some(dsv_a)));
        assert!(!sent.check_and_update_om(&[rt_a, rt_b], Some(dsv_a)));
        // Changing mip, depth target, or read-only flag must never elide even when scratch handles match.
        assert!(sent.check_and_update_om(&[rt_a_mip1, rt_b], Some(dsv_a)));
        assert!(sent.check_and_update_om(&[rt_a_mip1, rt_b], Some(dsv_a_ro)));
        assert!(sent.check_and_update_om(&[rt_a_mip1, rt_b], Some(dsv_b)));
        assert!(sent.check_and_update_om(&[rt_b, rt_a], Some(dsv_a)));
        assert!(sent.check_and_update_om(&[rt_b, rt_a], None));
        assert!(sent.check_and_update_om(&[OmTargetKey::default(); MAX_RTVS + 1], None));
        assert!(sent.check_and_update_om(&[rt_b, rt_a], None));
        sent.set_om_empty();
        assert!(!sent.check_and_update_om(&[], None));
        assert!(sent.check_and_update_topology(4));
        assert!(!sent.check_and_update_topology(4));

        sent.begin(false);
        assert_eq!(sent.check_and_update_constants(false, 4, constants, &words), Some((0, 6)));
        assert!(!sent.check_and_update_slot(true, 1, cbv, 512));
        sent.begin(true);
        assert!(sent.check_and_update_slot(true, 1, cbv, 512));
        sent.invalidate_compute();
        assert!(sent.check_and_update_slot(true, 1, cbv, 512));
        assert_eq!(sent.check_and_update_constants(false, 4, constants, &words), None);
        assert!(!sent.check_and_update_om(&[], None));
        assert!(!sent.check_and_update_topology(4));
        sent.invalidate_all();
        assert!(sent.check_and_update_slot(true, 1, cbv, 512));
        assert!(sent.check_and_update_om(&[], None));
        assert!(sent.check_and_update_topology(4));

        assert!(sent.check_and_update_slot(false, 64, srv, 256));
        assert!(sent.check_and_update_slot(false, 64, srv, 256));
        assert_eq!(sent.check_and_update_constants(false, 64, constants, &words), Some((0, 6)));
        let mut full = [9; 64];
        assert_eq!(sent.check_and_update_constants(false, 63, constants, &full), Some((0, 64)));
        full[63] = 8;
        assert_eq!(sent.check_and_update_constants(false, 63, constants, &full), Some((63, 1)));
        assert_eq!(sent.check_and_update_constants(false, 2, constants, &words), Some((0, 6)));
        assert_eq!(sent.check_and_update_constants(false, 63, constants, &full), None);
        assert_eq!(sent.check_and_update_constants(false, 63, constants, &[9; 65]), Some((0, 65)));
        assert_eq!(sent.check_and_update_constants(false, 63, constants, &full), Some((0, 64)));
    }
}
