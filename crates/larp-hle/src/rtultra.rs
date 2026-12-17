//! RT Ultra: native tuning and correctness guards for the title's ray-traced reflections,
//! global illumination, and local shadows (RT Ultra quality preset overrides, GPL-3.0-or-later,
//! verified against retail build b99f876b).
//!
//! Three independent layers:
//! - **Always-on Q3 guards (bug fixes, never disabled):** patches degenerate `[1, 1, 1, 1]`
//!   roughness/remap vectors (`1 / (e1 - e0) = NaN`, skipping `Q3_REMAP` when `gi_ultra::repair`
//!   already repaired those ranges), keeps `+0x6B4DF58` (`SR_UPSCALE`) synchronized with the
//!   active GI tier, and clears aliased tile-list pointers before `SR_DESTROY` (`+0x358D170`) to
//!   prevent double-free crashes.
//! - **Experimental RT (`LARP_RT_EXPERIMENTAL=default|on|off`):** strictly opt-in; off when unset
//!   or `default`/`auto`; only `on`/`1`/`true` enables Q2+/Q3 experimental RT.
//! - **Live denoiser preset (`LARP_RT_ULTRA=auto|crisp|max|raw|rr|off`):** off when unset;
//!   `auto`/`crisp`/`max`/`raw`/`rr` opt into tuning.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering::Relaxed};

const BUILD: &str = "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";

// Retail build ray-tracing quality table (stride 0x100): High (Q2) and Ultra (Q3) rows.
const Q2: usize = 0x06B4_D960;
const Q3: usize = 0x06B4_DA60;
const Q3_PROBE_SPACING: usize = Q3;
const Q3_PROBE_MULT: usize = Q3 + 0x04;
const Q3_PROBE_SCALE: usize = Q3 + 0x0C;
const Q3_CAPS: [usize; 3] = [Q3 + 0x2C, Q3 + 0x30, Q3 + 0x38];
const Q3_ROUGH: [usize; 2] = [Q3 + 0x60, Q3 + 0x70];
const Q3_REMAP: [usize; 3] = [Q3 + 0x80, Q3 + 0x90, Q3 + 0xA0];
const LIVE_ROUGH: [usize; 3] = [0x06B4_DF70, 0x06B4_DF80, 0x06B4_DF90];
const LIVE_REMAP: [usize; 3] = [0x0876_E160, 0x0876_E170, 0x0876_E180];
const GI_TIER: usize = 0x06B4_DEF4;
const SR_UPSCALE: usize = 0x06B4_DF58;
const PROBE_CLAMP: usize = 0x06B4_DC88;
const TILE_BUF_A: usize = 0x0876_E640;
const TILE_VIEW_A: usize = 0x0876_E660;
const TILE_BUF_B: usize = 0x0876_E680;
const TILE_VIEW_B: usize = 0x0876_E6A0;
const SR_RESET: usize = 0x01EE_A9E0;
const SR_RESET_ENTRY: [u8; 7] = [0x55, 0x41, 0x57, 0x41, 0x56, 0x41, 0x55];
const SR_DESTROY: usize = 0x0358_D170;
const SR_DESTROY_ENTRY: [u8; 16] = [
    0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x83, 0xEC, 0x28,
];
// Stochastic reflections.
const SR_MIN_ALPHA2: usize = 0x06B4_DF00;
const SR_CAP1: usize = 0x06B4_DF18;
const SR_CAP2: usize = 0x06B4_DF1C;
const SR_DENOISE: usize = 0x06B4_DF28;
const SR_MIN_BLEND: usize = 0x06B4_DF40;
const SR_RAMP: usize = 0x06B4_DF48;
const SR_TRACE4: usize = 0x06B4_E010;
const SR_SPATIAL: usize = 0x06B4_E030;
// RT global illumination.
const GI_SCREEN_WEIGHT: usize = 0x06B4_DC94;
const GI_SCREEN_HYST: usize = 0x06B4_DC98;
const GI_HYST1: usize = 0x06B4_DD94;
const GI_HYST2: usize = 0x06B4_DD9C;
const GI_ITERS: usize = 0x06B4_DE20;
const GI_BATCH: usize = 0x06B4_DE24;
const GI_HYST3: usize = 0x06B4_DE28;
// RT local shadows.
const LS_BLEND: usize = 0x06B5_31DC;
const LS_BASE1: usize = 0x06B5_321C;
const LS_BASE2: usize = 0x06B5_3224;

const STOCK_MIN_ALPHA2: [f32; 2] = [0.025, 0.05];
const STOCK_TRACE4: [f32; 4] = [75.0, 150.0, 75.0, 75.0];
const STOCK_LS: [f32; 3] = [1.0, 0.25, 0.75];
const SAFE_ROUGH: [f32; 4] = [1.0, 2.0, 1.0, 1.0];
const SAFE_REMAP: [f32; 4] = [0.0, 0.25, 0.0, 0.0];

#[cfg(test)]
const NVIDIA_VENDOR_ID: u32 = 0x10DE;

#[derive(Clone, Copy, Debug, PartialEq)]
struct Tune {
    denoise: bool,
    spatial: i32,
    cap: i32,
    ramp: f32,
    min_blend: f32,
    min_alpha_scale: f32,
    trace_scale: f32,
    screen_hyst: f32,
    screen_weight: f32,
    hyst: [f32; 3],
    iters: i32,
    batch: u32,
    ls: [f32; 3],
}

/// 2.0 default: 2-pass reflection denoiser, 1.5x trace distance, faster GI response.
const CRISP: Tune = Tune {
    denoise: true,
    spatial: 2,
    cap: 2,
    ramp: 3.0,
    min_blend: 0.15,
    min_alpha_scale: 2.0,
    trace_scale: 1.5,
    screen_hyst: 0.94,
    screen_weight: 5.0,
    hyst: [0.94, 0.90, 0.90],
    iters: 1,
    batch: 12,
    ls: STOCK_LS,
};

/// 1.x aggressive tuning preset.
const MAX: Tune = Tune {
    denoise: true,
    spatial: 1,
    cap: 1,
    ramp: 2.0,
    min_blend: 0.25,
    min_alpha_scale: 3.0,
    trace_scale: 3.0,
    screen_hyst: 0.86,
    screen_weight: 3.5,
    hyst: [0.90, 0.82, 0.85],
    iters: 3,
    batch: 24,
    ls: [0.88, 0.35, 0.82],
};

/// 2.0 raw bypass: reflection denoisers disabled, 1 sample straight to upscaler/RR.
const RAW: Tune = Tune {
    denoise: false,
    spatial: 0,
    cap: 1,
    ramp: 1.5,
    min_blend: 0.30,
    min_alpha_scale: 4.0,
    trace_scale: 1.5,
    screen_hyst: 0.94,
    screen_weight: 5.0,
    hyst: [0.94, 0.90, 0.90],
    iters: 1,
    batch: 12,
    ls: STOCK_LS,
};

const NAMES: [&str; 5] = ["off", "crisp", "max", "raw", "auto"];

/// Parses `LARP_RT_ULTRA`: 0 off (default when unset), 1 crisp, 2 max, 3 raw/rr, 4 auto (Crisp).
pub(crate) fn parse_mode(value: Option<&str>) -> u32 {
    match value.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
        None | Some("") | Some("off" | "0" | "false") => 0,
        Some("auto") => 4,
        Some("crisp") => 1,
        Some("max") => 2,
        Some("raw" | "rr") => 3,
        Some(other) => {
            tracing::warn!("LARP_RT_ULTRA={other}: expected auto, crisp, max, raw, rr, or off; leaving off");
            0
        }
    }
}

fn mode() -> u32 {
    static MODE: OnceLock<u32> = OnceLock::new();
    *MODE.get_or_init(|| parse_mode(std::env::var("LARP_RT_ULTRA").ok().as_deref()))
}

fn q3_probes() -> (i32, i32, f32) {
    static P: OnceLock<(i32, i32, f32)> = OnceLock::new();
    *P.get_or_init(|| match std::env::var("LARP_RT_Q3_PROBES").as_deref().map(str::trim) {
        Ok("16") => (16, 2, 2.0),
        Ok("8") => (8, 1, 4.0),
        Ok("" | "32") | Err(_) => (32, 4, 2.0),
        Ok(other) => {
            tracing::warn!("LARP_RT_Q3_PROBES={other}: expected 32, 16, or 8; defaulting to 32");
            (32, 4, 2.0)
        }
    })
}

/// Resolves `LARP_RT_EXPERIMENTAL` (`off` | `default` | `on`; strictly opt-in).
/// Only explicit `1`/`on`/`true` enables Q2+/Q3 experimental RT; unset, `default`,
/// and `auto` all keep experimental RT off while Layer 1 Q3/NaN/SR_DESTROY guards stay active.
pub(crate) fn experimental_for(env: Option<&str>, _adapter: Option<(u32, u64)>) -> bool {
    match env.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
        None | Some("") | Some("0" | "off" | "false" | "default" | "auto") => false,
        Some("1" | "on" | "true") => true,
        Some(other) => {
            tracing::warn!("LARP_RT_EXPERIMENTAL={other}: expected on, off, or default; leaving off");
            false
        }
    }
}

fn experimental_asked() -> bool {
    let env = std::env::var("LARP_RT_EXPERIMENTAL").ok();
    experimental_for(env.as_deref(), None)
}

static EXPERIMENTAL: AtomicBool = AtomicBool::new(false);
static Q3_READY: AtomicBool = AtomicBool::new(false);
static UPSCALE_OK: AtomicBool = AtomicBool::new(false);
static Q3_REMAP_REPAIRED: AtomicBool = AtomicBool::new(false);

/// Whether experimental ray tracing (Q2+) is active.
pub fn experimental() -> bool {
    EXPERIMENTAL.load(Relaxed)
}

/// Whether global illumination Ultra runs as full-res Q3 (otherwise clamped to High).
pub fn q3_ready() -> bool {
    Q3_READY.load(Relaxed)
}

static BASE: AtomicUsize = AtomicUsize::new(0);
static TUNING: AtomicBool = AtomicBool::new(false);
static WROTE: AtomicU32 = AtomicU32::new(0);
static LIVE_FIXES: AtomicU32 = AtomicU32::new(0);
static DOUBLE_FREES: AtomicU32 = AtomicU32::new(0);

fn at<T: Copy>(base: usize, rva: usize) -> *mut T {
    (base + rva) as *mut T
}

/// # Safety
/// `base` is the mapped title image and `rva` points to writable data of type `T`.
unsafe fn read<T: Copy>(base: usize, rva: usize) -> T {
    unsafe { at::<T>(base, rva).read_volatile() }
}

/// # Safety
/// As [`read`].
unsafe fn write<T: Copy + PartialEq>(base: usize, rva: usize, v: T) {
    unsafe {
        if at::<T>(base, rva).read_volatile() != v {
            at::<T>(base, rva).write_volatile(v);
        }
    }
}

fn degenerate(v: [f32; 4]) -> bool {
    (v[1] - v[0]).abs() < 1e-4 && v[0] > 0.5
}

unsafe fn stock_mismatches(base: usize) -> Vec<&'static str> {
    let mut bad = Vec::new();
    let f = |rva| unsafe { read::<f32>(base, rva) };
    let i = |rva| unsafe { read::<i32>(base, rva) };
    let near = |a: f32, b: f32| (a - b).abs() < 1e-4;
    if i(Q2 + 0x40) != 24 { bad.push("Q2 SSR steps") }
    if i(Q2 + 0xF0) != 16 { bad.push("Q2 probe atlas") }
    if !near(f(Q2 + 0x70), 0.5) || !near(f(Q2 + 0x74), 0.75) { bad.push("Q2 roughness") }
    if !near(f(SR_RAMP), 8.0) { bad.push("SR ramp") }
    if !near(f(SR_MIN_BLEND), 0.05) { bad.push("SR min blend") }
    if !near(f(SR_MIN_ALPHA2), 0.025) || !near(f(SR_MIN_ALPHA2 + 4), 0.05) { bad.push("SR min alpha") }
    if !near(f(SR_TRACE4), 75.0) || !near(f(SR_TRACE4 + 4), 150.0) { bad.push("SR trace distance") }
    if !near(f(GI_SCREEN_HYST), 0.995) || !near(f(GI_SCREEN_WEIGHT), 8.0) { bad.push("screen probes") }
    if !near(f(GI_HYST1), 0.995) || !near(f(GI_HYST2), 0.95) || !near(f(GI_HYST3), 0.95) { bad.push("radiance cache") }
    if i(GI_ITERS) != 1 || i(GI_BATCH) != 8 { bad.push("radiance cache rate") }
    if !near(f(LS_BLEND), 1.0) || !near(f(LS_BASE1), 0.25) || !near(f(LS_BASE2), 0.75) { bad.push("local shadows") }
    bad
}

unsafe fn q3_mismatches(base: usize) -> Vec<&'static str> {
    let mut bad = Vec::new();
    let i = |rva| unsafe { read::<i32>(base, rva) };
    if i(Q3_PROBE_SPACING) != 8
        || i(Q3_PROBE_MULT) != 1
        || (unsafe { read::<f32>(base, Q3_PROBE_SCALE) } - 4.0).abs() > 1e-4
    {
        bad.push("Q3 screen probes");
    }
    if Q3_CAPS.iter().any(|&c| i(c) != 16) {
        bad.push("Q3 reflection passes");
    }
    if i(PROBE_CLAMP) != 32 {
        bad.push("probe spacing clamp");
    }
    bad
}

unsafe fn guard_q3_with(base: usize, skip_q3_remap: bool) -> u32 {
    let mut n = 0;
    unsafe {
        for (rvas, safe, skip) in [
            (&Q3_ROUGH[..], SAFE_ROUGH, false),
            (&Q3_REMAP[..], SAFE_REMAP, skip_q3_remap),
            (&LIVE_ROUGH[..], SAFE_ROUGH, false),
            (&LIVE_REMAP[..], SAFE_REMAP, false),
        ] {
            if skip {
                continue;
            }
            for &rva in rvas {
                if degenerate(read(base, rva)) {
                    write(base, rva, safe);
                    n += 1;
                }
            }
        }
    }
    n
}

unsafe fn guard_q3(base: usize) -> u32 {
    unsafe { guard_q3_with(base, Q3_REMAP_REPAIRED.load(Relaxed)) }
}

unsafe fn sync_upscale_with(base: usize, upscale_ok: bool) {
    if upscale_ok {
        unsafe {
            let tier: i32 = read(base, GI_TIER);
            write(base, SR_UPSCALE, u8::from(tier != 3));
        }
    }
}

unsafe fn sync_upscale(base: usize) {
    unsafe { sync_upscale_with(base, UPSCALE_OK.load(Relaxed)) };
}

unsafe fn write_q3_row(base: usize, reset_clamp: bool) {
    let (spacing, mult, scale) = q3_probes();
    let (cap, passes) = if tune_now().1.denoise { (2, 2) } else { (1, 0) };
    unsafe {
        write(base, Q3_PROBE_SPACING, spacing);
        write(base, Q3_PROBE_MULT, mult);
        write(base, Q3_PROBE_SCALE, scale);
        write(base, Q3_CAPS[0], cap);
        write(base, Q3_CAPS[1], cap);
        write(base, Q3_CAPS[2], passes);
        if reset_clamp {
            write(base, PROBE_CLAMP, spacing.max(8));
        }
    }
}

unsafe extern "C" fn on_sr_reset(_regs: *mut larp_loader::callhook::Regs) {
    let base = BASE.load(Relaxed);
    if base == 0 {
        return;
    }
    unsafe {
        guard_q3(base);
        if Q3_READY.load(Relaxed) {
            write_q3_row(base, true);
        }
        sync_upscale(base);
    }
}

unsafe fn clear_aliased_tile_pointers(base: usize, pairs: [(usize, usize); 2]) -> u32 {
    let mut cleared = 0;
    unsafe {
        for (a, b) in pairs {
            for k in 0..3 {
                let x: u64 = read(base, a + k * 8);
                if x != 0 && x == read::<u64>(base, b + k * 8) {
                    at::<u64>(base, a + k * 8).write_volatile(0);
                    cleared += 1;
                }
            }
        }
    }
    cleared
}

unsafe extern "C" fn on_sr_destroy(_regs: *mut larp_loader::callhook::Regs) {
    let base = BASE.load(Relaxed);
    if base == 0 {
        return;
    }
    let cleared = unsafe {
        clear_aliased_tile_pointers(base, [(TILE_BUF_A, TILE_BUF_B), (TILE_VIEW_A, TILE_VIEW_B)])
    };
    if cleared > 0 && DOUBLE_FREES.fetch_add(1, Relaxed) < 4 {
        tracing::info!(
            cleared,
            "RT Ultra: cleared aliased reflection tile pointers before SR_DESTROY to prevent double-free"
        );
    }
}

/// Installs always-on Q3 guards, SR_RESET/SR_DESTROY hooks, and optional Experimental RT / live preset.
pub fn install(hash: &str, base: usize, q3_remap_repaired: bool) {
    if hash != BUILD || base == 0 {
        return;
    }
    let bad = unsafe { stock_mismatches(base) };
    if !bad.is_empty() {
        tracing::warn!(
            "RT Ultra: stock globals mismatch ({}); leaving always-on guards and tuning off",
            bad.join(", ")
        );
        return;
    }
    Q3_REMAP_REPAIRED.store(q3_remap_repaired, Relaxed);
    BASE.store(base, Relaxed);
    let guarded = unsafe { guard_q3(base) };
    let upscale = unsafe { read::<u8>(base, SR_UPSCALE) };
    UPSCALE_OK.store(upscale == 1, Relaxed);
    if upscale != 1 {
        tracing::warn!(upscale, "RT Ultra: SR_UPSCALE is not retail 1; leaving upscale switch alone");
    }
    let reset = unsafe { larp_loader::callhook::hook_entry(base + SR_RESET, &SR_RESET_ENTRY, on_sr_reset) };
    let destroy = unsafe { larp_loader::callhook::hook_entry(base + SR_DESTROY, &SR_DESTROY_ENTRY, on_sr_destroy) };
    if let Err(e) = &reset {
        tracing::warn!("RT Ultra: SR_RESET hook not placed ({e}); guards apply per-frame only");
    }
    if let Err(e) = &destroy {
        tracing::warn!("RT Ultra: SR_DESTROY hook not placed ({e}); GI Ultra stays held at High");
    }
    let m = mode();
    let q2plus = experimental_asked();
    if m == 0 && !q2plus {
        tracing::info!(
            guarded,
            q3_remap_repaired,
            "RT Ultra: always-on Q3 guards active; experimental RT and live denoiser preset off"
        );
        return;
    }
    if q2plus {
        unsafe {
            write(base, Q2 + 0x40, 32i32);
            write(base, Q2 + 0xF0, 32i32);
        }
        EXPERIMENTAL.store(true, Relaxed);
        let q3_bad = unsafe { q3_mismatches(base) };
        if !q3_bad.is_empty() {
            tracing::warn!("RT Ultra: full-res Q3 mismatch ({}); Q2+ active only", q3_bad.join(", "));
        } else if reset.is_ok() && destroy.is_ok() && UPSCALE_OK.load(Relaxed) {
            unsafe { write_q3_row(base, true) };
            Q3_READY.store(true, Relaxed);
        }
        let (spacing, ..) = q3_probes();
        tracing::info!(
            guarded,
            full_res_q3 = q3_ready(),
            q3_probes = spacing,
            "RT Ultra: experimental RT enabled (Q2+ 32 SSR/32 probes + full-res Q3)"
        );
    }
    if m != 0 {
        TUNING.store(true, Relaxed);
        tracing::info!(preset = NAMES[m as usize], "RT Ultra: live denoiser preset enabled (LARP_RT_ULTRA)");
    }
}

fn tune_for_mode(m: u32) -> (u32, Tune) {
    match m {
        2 => (2, MAX),
        3 => (3, RAW),
        _ => (1, CRISP),
    }
}

fn tune_now() -> (u32, Tune) {
    tune_for_mode(mode())
}

/// Per-frame RT guard and live denoiser update (invoked from `settings::asking`).
pub fn frame() {
    let base = BASE.load(Relaxed);
    if base == 0 {
        return;
    }
    unsafe {
        let n = guard_q3(base);
        if n > 0 && LIVE_FIXES.fetch_add(1, Relaxed) < 4 {
            tracing::info!(n, "RT Ultra: patched degenerate ultra reflection vector to finite range");
        }
        sync_upscale(base);
    }
    if !TUNING.load(Relaxed) {
        return;
    }
    let (which, t) = tune_now();
    unsafe {
        write(base, SR_DENOISE, u8::from(t.denoise));
        write(base, SR_SPATIAL, if t.denoise { t.spatial } else { 0 });
        write(base, SR_CAP1, t.cap);
        write(base, SR_CAP2, t.cap);
        write(base, SR_RAMP, t.ramp);
        write(base, SR_MIN_BLEND, t.min_blend);
        let alpha = STOCK_MIN_ALPHA2.map(|a| (a * t.min_alpha_scale).clamp(0.005, 0.5));
        write(base, SR_MIN_ALPHA2, alpha);
        write(base, SR_TRACE4, STOCK_TRACE4.map(|d| (d * t.trace_scale).clamp(50.0, 600.0)));
        write(base, GI_SCREEN_HYST, t.screen_hyst);
        write(base, GI_SCREEN_WEIGHT, t.screen_weight);
        write(base, GI_HYST1, t.hyst[0]);
        write(base, GI_HYST2, t.hyst[1]);
        write(base, GI_HYST3, t.hyst[2]);
        write(base, GI_ITERS, t.iters);
        write(base, GI_BATCH, t.batch);
        write(base, LS_BLEND, t.ls[0]);
        write(base, LS_BASE1, t.ls[1]);
        write(base, LS_BASE2, t.ls[2]);
    }
    if WROTE.swap(which, Relaxed) != which {
        tracing::info!(
            preset = ["", "crisp", "max", "raw (reflection denoisers off)"][which as usize],
            "RT Ultra: live denoiser preset applied"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_presets_keep_the_values_in_range() {
        for t in [CRISP, MAX, RAW] {
            assert!(t.ramp >= 1.0 && t.min_blend <= 0.5 && t.trace_scale <= 3.0);
            assert!(t.hyst.iter().all(|h| (0.5..1.0).contains(h)));
        }
        assert!(!RAW.denoise && RAW.spatial == 0);
        assert_eq!(CRISP.spatial, 2);
        assert_eq!(CRISP.trace_scale, 1.5);
        assert_eq!(CRISP.screen_hyst, 0.94);
    }

    #[test]
    fn the_safe_vectors_are_finite_and_the_stock_one_is_not() {
        assert!(degenerate([1.0; 4]));
        for v in [SAFE_ROUGH, SAFE_REMAP] {
            assert!(!degenerate(v));
            assert!((1.0 / (v[1] - v[0])).is_finite());
        }
    }

    #[test]
    fn writes_only_what_differs_and_reads_back() {
        let mut mem = vec![0u128; 4];
        let base = mem.as_mut_ptr() as usize;
        unsafe {
            write(base, 16, [1.0f32; 4]);
            assert_eq!(read::<[f32; 4]>(base, 16), [1.0; 4]);
            write(base, 16, SAFE_ROUGH);
            assert_eq!(read::<[f32; 4]>(base, 16), SAFE_ROUGH);
        }
    }

    #[test]
    fn mode_selection_defaults_off_and_supports_all_modes() {
        assert_eq!(parse_mode(None), 0);
        assert_eq!(parse_mode(Some("")), 0);
        assert_eq!(parse_mode(Some("off")), 0);
        assert_eq!(parse_mode(Some("0")), 0);
        assert_eq!(parse_mode(Some("unknown")), 0);
        assert_eq!(parse_mode(Some("auto")), 4);
        assert_eq!(tune_for_mode(4), (1, CRISP));
        assert_eq!(parse_mode(Some("crisp")), 1);
        assert_eq!(parse_mode(Some("max")), 2);
        assert_eq!(tune_for_mode(2), (2, MAX));
        assert_eq!(parse_mode(Some("raw")), 3);
        assert_eq!(parse_mode(Some("rr")), 3);
        assert_eq!(tune_for_mode(3), (3, RAW));
    }

    #[test]
    fn experimental_rt_defaults_off_unless_explicitly_opted_in() {
        let gb = 1024u64 * 1024 * 1024;
        for off in [None, Some(""), Some("default"), Some("auto"), Some("off"), Some("0"), Some("false"), Some("typo")] {
            assert!(!experimental_for(off, Some((NVIDIA_VENDOR_ID, 32 * gb))));
            assert!(!experimental_for(off, Some((NVIDIA_VENDOR_ID, 16 * gb))));
            assert!(!experimental_for(off, Some((NVIDIA_VENDOR_ID, 12 * gb))));
            assert!(!experimental_for(off, Some((NVIDIA_VENDOR_ID, 8 * gb))));
            assert!(!experimental_for(off, Some((0x1002, 24 * gb))));
            assert!(!experimental_for(off, None));
        }
        assert!(experimental_for(Some("on"), Some((NVIDIA_VENDOR_ID, 32 * gb))));
        assert!(experimental_for(Some("on"), Some((NVIDIA_VENDOR_ID, 8 * gb))));
        assert!(experimental_for(Some("1"), Some((0x1002, 8 * gb))));
        assert!(experimental_for(Some("true"), None));
        assert!(experimental_for(Some(" ON "), Some((NVIDIA_VENDOR_ID, 16 * gb))));
    }

    #[test]
    fn guard_q3_skips_repaired_q3_remap_and_fixes_other_degenerate_vectors() {
        // Allocate a fake image covering the highest accessed RVA (LIVE_REMAP[2] + 16).
        let base_rva = Q3;
        let end_rva = LIVE_REMAP[2] + 16;
        let mut region = vec![0u8; end_rva - base_rva];
        let fake_base = region.as_mut_ptr() as usize - base_rva;
        let repaired_ultra: [f32; 4] = [0.5, 0.75, 0.5, 0.5];
        unsafe {
            for &rva in Q3_ROUGH.iter().chain(&LIVE_ROUGH).chain(&LIVE_REMAP) {
                write(fake_base, rva, [1.0f32; 4]);
            }
            for &rva in &Q3_REMAP {
                write(fake_base, rva, repaired_ultra);
            }
            let patched = guard_q3_with(fake_base, true);
            assert_eq!(patched, (Q3_ROUGH.len() + LIVE_ROUGH.len() + LIVE_REMAP.len()) as u32);
            for &rva in &Q3_REMAP {
                assert_eq!(read::<[f32; 4]>(fake_base, rva), repaired_ultra);
            }
            for &rva in Q3_ROUGH.iter().chain(&LIVE_ROUGH) {
                assert_eq!(read::<[f32; 4]>(fake_base, rva), SAFE_ROUGH);
            }
            for &rva in &LIVE_REMAP {
                assert_eq!(read::<[f32; 4]>(fake_base, rva), SAFE_REMAP);
            }
            // If Q3_REMAP was not pre-repaired and holds [1.0; 4], guard_q3_with(..., false) fixes it too.
            for &rva in &Q3_REMAP {
                write(fake_base, rva, [1.0f32; 4]);
            }
            assert_eq!(guard_q3_with(fake_base, false), Q3_REMAP.len() as u32);
            for &rva in &Q3_REMAP {
                assert_eq!(read::<[f32; 4]>(fake_base, rva), SAFE_REMAP);
            }
        }
    }

    #[test]
    fn clear_aliased_tile_pointers_zeroes_only_matching_nonzero_pairs() {
        let mut buf = [0u64; 16];
        let base = buf.as_mut_ptr() as usize;
        // Pair 0 at offsets 0..24 and 32..56: slot 0 aliased, slot 1 distinct, slot 2 both zero.
        buf[0] = 0x1111;
        buf[4] = 0x1111;
        buf[1] = 0x2222;
        buf[5] = 0x3333;
        // Pair 1 at offsets 64..88 and 96..120: slot 2 aliased.
        buf[10] = 0x4444;
        buf[14] = 0x4444;

        let cleared = unsafe { clear_aliased_tile_pointers(base, [(0, 32), (64, 96)]) };
        assert_eq!(cleared, 2);
        assert_eq!(buf[0], 0);
        assert_eq!(buf[4], 0x1111);
        assert_eq!(buf[1], 0x2222);
        assert_eq!(buf[5], 0x3333);
        assert_eq!(buf[10], 0);
        assert_eq!(buf[14], 0x4444);
    }

    #[test]
    fn sync_upscale_sets_zero_only_on_tier_3() {
        let lo = GI_TIER;
        let hi = SR_UPSCALE + 4;
        let mut region = vec![0u8; hi - lo];
        let fake_base = region.as_mut_ptr() as usize - lo;
        unsafe {
            write(fake_base, SR_UPSCALE, 1u8);
            write(fake_base, GI_TIER, 3i32);
            sync_upscale_with(fake_base, true);
            assert_eq!(read::<u8>(fake_base, SR_UPSCALE), 0);

            write(fake_base, GI_TIER, 2i32);
            sync_upscale_with(fake_base, true);
            assert_eq!(read::<u8>(fake_base, SR_UPSCALE), 1);

            write(fake_base, GI_TIER, 3i32);
            sync_upscale_with(fake_base, false);
            assert_eq!(read::<u8>(fake_base, SR_UPSCALE), 1);
        }
    }
}
