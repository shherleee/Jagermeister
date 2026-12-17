//! Dynamic `nvml.dll` physical VRAM monitor with graceful fallback when NVML
//! is absent (`LARP_NVML=0` disables).

use std::collections::VecDeque;
use std::sync::OnceLock;
use std::time::Duration;

use super::MARGIN_LEAST;

const MARGIN_MOST: u64 = 1024 << 20;
const OTHERS_WINDOW: Duration = Duration::from_secs(10);

fn parse_env_flag(raw: &str) -> bool {
    !matches!(raw.trim().to_ascii_lowercase().as_str(), "0" | "false" | "off" | "no")
}

/// Kill-switch: `LARP_NVML=0` disables NVML polling. Default: ON.
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| !std::env::var("LARP_NVML").is_ok_and(|v| !parse_env_flag(&v)))
}

pub(crate) fn default_margin(total: u64) -> u64 {
    MARGIN_MOST.min(total / 15)
}

pub(crate) fn same_card(nvml_total: u64, dedicated: u64) -> bool {
    dedicated > 0 && nvml_total.abs_diff(dedicated) <= nvml_total.max(dedicated) / 8
}

pub(crate) fn target(total: u64, others: u64, margin: u64) -> u64 {
    total.saturating_sub(others).saturating_sub(margin)
}

pub(crate) fn others(nvml_used: u64, ours: u64) -> u64 {
    nvml_used.saturating_sub(ours)
}

pub(crate) fn tense(used: u64, phys_target: u64, margin: u64, was: bool) -> bool {
    if was {
        used.saturating_add(margin / 2) > phys_target
    } else {
        used > phys_target
    }
}

/// Inverse of `Figures::target()`: returns a budget whose `Figures::target()`
/// equals `target` (up to integer rounding).
pub(crate) fn budget_for_target(phys_target: u64) -> u64 {
    if phys_target == 0 {
        return 0;
    }
    let with_min_margin = phys_target.saturating_add(MARGIN_LEAST);
    let with_pct_margin = ((u128::from(phys_target) * 32).div_ceil(31)) as u64;
    with_min_margin.max(with_pct_margin)
}

pub(crate) fn bound_of(dxgi_budget: u64, own: u64, phys_target: u64, is_tense: bool) -> u64 {
    if is_tense {
        dxgi_budget.min(budget_for_target(phys_target).max(own / 2))
    } else {
        dxgi_budget
    }
}

#[derive(Default)]
pub(crate) struct Others {
    samples: VecDeque<(Duration, u64)>,
}

impl Others {
    pub(crate) fn push(&mut self, at: Duration, others_bytes: u64) -> u64 {
        while self
            .samples
            .front()
            .is_some_and(|s| at.saturating_sub(s.0) >= OTHERS_WINDOW)
        {
            self.samples.pop_front();
        }
        self.samples.push_back((at, others_bytes));
        self.samples.iter().map(|s| s.1).max().unwrap_or(others_bytes)
    }
}

struct NvmlApi {
    devices: Vec<(usize, u64)>,
    memory: unsafe extern "C" fn(*mut std::ffi::c_void, *mut [u64; 3]) -> i32,
}

static NVML: OnceLock<Option<NvmlApi>> = OnceLock::new();

fn api() -> Option<&'static NvmlApi> {
    if !on() {
        return None;
    }
    NVML.get_or_init(|| {
        use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
        type Proc = unsafe extern "system" fn() -> isize;
        type Init = unsafe extern "C" fn() -> i32;
        type Count = unsafe extern "C" fn(*mut u32) -> i32;
        type ByIndex = unsafe extern "C" fn(u32, *mut *mut std::ffi::c_void) -> i32;
        type Memory = unsafe extern "C" fn(*mut std::ffi::c_void, *mut [u64; 3]) -> i32;

        let name: Vec<u16> = "nvml.dll\0".encode_utf16().collect();
        // SAFETY: loading system nvml.dll dynamically with System32 search flag; failures return None cleanly.
        unsafe {
            let module = LoadLibraryExW(name.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32);
            if module.is_null() {
                return None;
            }
            let init = std::mem::transmute::<Proc, Init>(GetProcAddress(module, c"nvmlInit_v2".as_ptr().cast())?);
            let by_index = std::mem::transmute::<Proc, ByIndex>(
                GetProcAddress(module, c"nvmlDeviceGetHandleByIndex_v2".as_ptr().cast())?,
            );
            let memory = std::mem::transmute::<Proc, Memory>(
                GetProcAddress(module, c"nvmlDeviceGetMemoryInfo".as_ptr().cast())?,
            );
            if init() != 0 {
                return None;
            }
            let mut count = 1u32;
            if let Some(get_count) = GetProcAddress(module, c"nvmlDeviceGetCount_v2".as_ptr().cast()) {
                let get_count = std::mem::transmute::<Proc, Count>(get_count);
                let mut n = 0u32;
                if get_count(&mut n) == 0 && n > 0 {
                    count = n.min(8);
                }
            }
            let mut devices = Vec::new();
            for i in 0..count {
                let mut dev = std::ptr::null_mut();
                if by_index(i, &mut dev) == 0 && !dev.is_null() {
                    let mut m = [0u64; 3];
                    if memory(dev, &mut m) == 0 && m[0] > 0 {
                        devices.push((dev as usize, m[0]));
                    }
                }
            }
            if devices.is_empty() {
                return None;
            }
            Some(NvmlApi { devices, memory })
        }
    })
    .as_ref()
}

/// Queries physical VRAM `(total, used)` matching `dedicated` bytes via NVML,
/// returning `None` if `nvml.dll` is unavailable or no GPU matches.
pub(crate) fn query(dedicated: u64) -> Option<(u64, u64)> {
    let api = api()?;
    let &(dev, _) = api
        .devices
        .iter()
        .find(|&&(_, total)| same_card(total, dedicated))
        .or_else(|| (dedicated == 0 && api.devices.len() == 1).then(|| &api.devices[0]))?;
    let mut m = [0u64; 3];
    // SAFETY: `dev` is a valid NVML device handle initialized for process lifetime.
    (unsafe { (api.memory)(dev as *mut std::ffi::c_void, &mut m) } == 0).then_some((m[0], m[2]))
}

#[derive(Default)]
pub(crate) struct Tracker {
    others: Others,
    tense: bool,
    start: Option<std::time::Instant>,
}

impl Tracker {
    pub(crate) const fn new() -> Self {
        Self {
            others: Others { samples: VecDeque::new() },
            tense: false,
            start: None,
        }
    }

    pub(crate) fn bound(
        &mut self,
        now: std::time::Instant,
        dxgi_budget: u64,
        dedicated: u64,
        ours: u64,
    ) -> u64 {
        let Some((total, nvml_used)) = query(dedicated) else {
            self.tense = false;
            return dxgi_budget;
        };
        let margin = default_margin(total);
        let at = now.duration_since(*self.start.get_or_insert(now));
        let held = self.others.push(at, others(nvml_used, ours));
        let phys_target = target(total, held, margin);
        let was = self.tense;
        self.tense = tense(ours, phys_target, margin, was);
        if self.tense != was {
            tracing::info!(
                tense = self.tense,
                nvml_total_mb = total >> 20,
                nvml_used_mb = nvml_used >> 20,
                others_mb = held >> 20,
                phys_target_mb = phys_target >> 20,
                "card memory: NVML physical VRAM pressure state changed"
            );
        }
        bound_of(dxgi_budget, total, phys_target, self.tense)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn physical_matching_and_margin_math() {
        assert!(same_card(8 << 30, 8 << 30));
        assert!(same_card(8192 << 20, 7900 << 20));
        assert!(!same_card(24 << 30, 8 << 30));
        assert_eq!(default_margin(8 << 30), (8 << 30) / 15);
        assert_eq!(default_margin(24 << 30), MARGIN_MOST);
    }

    #[test]
    fn others_10s_window_retains_recent_peak_and_drops_expired() {
        let mut o = Others::default();
        assert_eq!(o.push(Duration::from_secs(0), 2 << 30), 2 << 30);
        assert_eq!(o.push(Duration::from_secs(5), 1 << 30), 2 << 30);
        assert_eq!(o.push(Duration::from_secs(10), 1 << 30), 1 << 30);
    }

    #[test]
    fn tense_hysteresis_and_bound_clamp() {
        let total = 8 << 30;
        let margin = default_margin(total);
        let phys_target = target(total, 2 << 30, margin);
        assert!(!tense(phys_target, phys_target, margin, false));
        assert!(tense(phys_target + 1, phys_target, margin, false));
        // Stays tense until usage drops by > margin / 2 below phys_target.
        assert!(tense(phys_target - margin / 3, phys_target, margin, true));
        assert!(!tense(phys_target - margin / 2, phys_target, margin, true));

        let dxgi = 7500 << 20;
        let clamped = bound_of(dxgi, total, phys_target, true);
        assert!(clamped <= dxgi);
        assert_eq!(bound_of(dxgi, total, phys_target, false), dxgi);
    }

    #[test]
    fn nvml_kill_switch_parses_false_values_and_query_does_not_panic() {
        assert!(parse_env_flag("1"));
        assert!(!parse_env_flag("0"));
        assert!(!parse_env_flag("false"));
        let _ = query(8 << 30);
    }
}
