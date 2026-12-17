//! Ray-tracing CPU and VRAM optimizations (on by default; each individually
//! disableable via `LARP_OPT_RT_*=0`):
//!
//! - `LARP_OPT_RT_PREBUILD_MEMO`: caches `GetRaytracingAccelerationStructurePrebuildInfo`
//!   by input geometry shape.
//! - `LARP_OPT_RT_NO_POSITIONS`: when `LARP_SHADER_REPLACE=0` (and no shader binds
//!   the positions pool), skips copying BLAS triangle positions into the pool.
//! - `LARP_OPT_RT_ONE_READ`: reads the 24-byte RT header and 56-byte geometry desc
//!   from title memory in a single contiguous read instead of per-field reads.
//! - `LARP_OPT_RT_SAID_LOCAL`: per-thread cache ahead of `walks_bound` / `walks_unbuilt`
//!   so repeated binds skip even the shared `Mutex`.

use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;

struct Switches {
    memo: bool,
    no_positions: bool,
    one_read: bool,
    said_local: bool,
    replace_off: bool,
}

static SWITCHES: OnceLock<Switches> = OnceLock::new();

fn enabled_from(value: Option<&str>) -> bool {
    !value.is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false" | "no"))
}

fn enabled(name: &str) -> bool {
    enabled_from(std::env::var(name).ok().as_deref())
}

fn switches() -> &'static Switches {
    SWITCHES.get_or_init(|| {
        let s = Switches {
            memo: enabled("LARP_OPT_RT_PREBUILD_MEMO"),
            no_positions: enabled("LARP_OPT_RT_NO_POSITIONS"),
            one_read: enabled("LARP_OPT_RT_ONE_READ"),
            said_local: enabled("LARP_OPT_RT_SAID_LOCAL"),
            replace_off: crate::shader_replace::switched_off(),
        };
        tracing::info!(
            prebuild_memo = s.memo,
            no_positions = s.no_positions && s.replace_off,
            one_read = s.one_read,
            said_local = s.said_local,
            "ray tracing CPU optimizations (LARP_OPT_RT_*)"
        );
        s
    })
}

// ---- PREBUILD_MEMO ----

// Prebuild info depends on shape and address presence. No GPU virtual
// addresses enter this cache, so a BLAS move preserves compatible entries.
fn key_into(
    k: &mut Vec<u64>,
    inputs: &D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS,
    geometries: &[D3D12_RAYTRACING_GEOMETRY_DESC],
) -> bool {
    k.clear();
    if inputs.DescsLayout != D3D12_ELEMENTS_LAYOUT_ARRAY {
        return false;
    }
    let present = |a: u64| u64::from(a != 0);
    let head = (u64::from(inputs.Type.0 as u32) << 32) | u64::from(inputs.Flags.0 as u32);
    if inputs.Type == D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_TOP_LEVEL {
        // SAFETY: top-level inputs use `InstanceDescs`.
        let instances = unsafe { inputs.Anonymous.InstanceDescs };
        k.extend([head, (u64::from(inputs.NumDescs) << 1) | present(instances)]);
        return true;
    }
    if geometries.len() != inputs.NumDescs as usize {
        return false;
    }
    k.reserve(2 + 4 * geometries.len());
    k.push(head);
    k.push(u64::from(inputs.NumDescs) << 1);
    for g in geometries {
        if g.Type != D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES {
            k.clear();
            return false;
        }
        // SAFETY: checked `Type == TRIANGLES`.
        let t = unsafe { g.Anonymous.Triangles };
        k.push(
            (u64::from(g.Flags.0 as u32) << 32)
                | (present(t.Transform3x4) << 2)
                | (present(t.IndexBuffer) << 1)
                | present(t.VertexBuffer.StartAddress),
        );
        k.push((u64::from(t.IndexFormat.0 as u32) << 32) | u64::from(t.VertexFormat.0 as u32));
        k.push((u64::from(t.IndexCount) << 32) | u64::from(t.VertexCount));
        k.push(t.VertexBuffer.StrideInBytes);
    }
    true
}

#[derive(Default)]
struct Words(u64);

impl Hasher for Words {
    fn write(&mut self, bytes: &[u8]) {
        for c in bytes.chunks(8) {
            let mut w = [0u8; 8];
            w[..c.len()].copy_from_slice(c);
            self.write_u64(u64::from_le_bytes(w));
        }
    }

    fn write_u64(&mut self, n: u64) {
        self.0 = (self.0.rotate_left(5) ^ n).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
    }

    fn write_usize(&mut self, n: usize) {
        self.write_u64(n as u64);
    }

    fn finish(&self) -> u64 {
        self.0
    }
}

struct Slot {
    key: Arc<[u64]>,
    answer: [u64; 3],
    asked: bool,
}

struct Memo {
    index: HashMap<Arc<[u64]>, usize, BuildHasherDefault<Words>>,
    slots: Vec<Slot>,
    hand: usize,
    most: usize,
}

const MEMO_MOST: usize = 1 << 17;

impl Memo {
    fn new(most: usize) -> Memo {
        Memo {
            index: HashMap::default(),
            slots: Vec::new(),
            hand: 0,
            most: most.max(1),
        }
    }

    fn get(&mut self, key: &[u64]) -> Option<[u64; 3]> {
        let &i = self.index.get(key)?;
        let slot = &mut self.slots[i];
        slot.asked = true;
        Some(slot.answer)
    }

    fn put(&mut self, key: &[u64], answer: [u64; 3]) -> bool {
        if let Some(&i) = self.index.get(key) {
            self.slots[i].answer = answer;
            return false;
        }
        let key: Arc<[u64]> = Arc::from(key);
        if self.slots.len() < self.most {
            self.index.insert(key.clone(), self.slots.len());
            self.slots.push(Slot {
                key,
                answer,
                asked: false,
            });
            return false;
        }
        while self.slots[self.hand].asked {
            self.slots[self.hand].asked = false;
            self.hand = (self.hand + 1) % self.slots.len();
        }
        let i = self.hand;
        self.hand = (i + 1) % self.slots.len();
        let old = std::mem::replace(
            &mut self.slots[i],
            Slot {
                key: key.clone(),
                answer,
                asked: false,
            },
        );
        self.index.remove(&old.key);
        self.index.insert(key, i);
        true
    }
}

static MEMO: Mutex<Option<Memo>> = Mutex::new(None);
static MEMO_COUNTS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

#[derive(Clone, Copy)]
enum Pending {
    Nothing,
    Keep,
}

thread_local! {
    static KEY: std::cell::RefCell<Vec<u64>> = const { std::cell::RefCell::new(Vec::new()) };
    static PENDING: std::cell::Cell<Pending> = const { std::cell::Cell::new(Pending::Nothing) };
}

fn info_words(info: &D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO) -> [u64; 3] {
    [
        info.ResultDataMaxSizeInBytes,
        info.ScratchDataSizeInBytes,
        info.UpdateScratchDataSizeInBytes,
    ]
}

fn words_info(w: [u64; 3]) -> D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO {
    D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO {
        ResultDataMaxSizeInBytes: w[0],
        ScratchDataSizeInBytes: w[1],
        UpdateScratchDataSizeInBytes: w[2],
    }
}

pub(super) fn prebuild_known(
    inputs: &D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS,
    geometries: &[D3D12_RAYTRACING_GEOMETRY_DESC],
    info: &mut D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO,
) -> bool {
    if !switches().memo {
        return false;
    }
    let (known, pending) = KEY.with(|k| {
        let mut k = k.borrow_mut();
        if !key_into(&mut k, inputs, geometries) {
            return (None, Pending::Nothing);
        }
        match MEMO
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_mut()
            .and_then(|m| m.get(&k))
        {
            Some(known) => (Some(known), Pending::Nothing),
            None => (None, Pending::Keep),
        }
    });
    PENDING.with(|p| p.set(pending));
    let Some(known) = known else {
        return false;
    };
    MEMO_COUNTS[0].fetch_add(1, Ordering::Relaxed);
    *info = words_info(known);
    true
}

pub(super) fn prebuild_asked(info: &D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO) {
    if !switches().memo {
        return;
    }
    if !matches!(PENDING.with(|p| p.replace(Pending::Nothing)), Pending::Keep) {
        return;
    }
    let misses = MEMO_COUNTS[1].fetch_add(1, Ordering::Relaxed) + 1;
    let evicted = KEY.with(|k| {
        MEMO.lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_or_insert_with(|| Memo::new(MEMO_MOST))
            .put(&k.borrow(), info_words(info))
    });
    if evicted && MEMO_COUNTS[2].fetch_add(1, Ordering::Relaxed) == 0 {
        tracing::info!(
            shapes = MEMO_MOST,
            answered = MEMO_COUNTS[0].load(Ordering::Relaxed),
            asked = misses,
            "RT prebuild memo full; evicting shapes not asked for since the CLOCK hand last passed"
        );
    }
}

// ---- NO_POSITIONS ----

static POOL_WANTED: AtomicBool = AtomicBool::new(false);

fn copied_triangles_with(triangles: u64, no_positions: bool, replace_off: bool, pool_wanted: bool) -> u64 {
    if no_positions && replace_off && !pool_wanted {
        0
    } else {
        triangles
    }
}

pub(super) fn copied_triangles(triangles: u64) -> u64 {
    let s = switches();
    copied_triangles_with(
        triangles,
        s.no_positions,
        s.replace_off,
        POOL_WANTED.load(Ordering::Relaxed),
    )
}

pub(super) fn pool_asked() {
    let s = switches();
    if !(s.no_positions && s.replace_off) || POOL_WANTED.swap(true, Ordering::Relaxed) {
        return;
    }
    tracing::warn!("RT positions pool requested while LARP_SHADER_REPLACE=0; re-enabling BLAS position copies");
}

// ---- ONE_READ ----

const WINDOW_MOST: usize = 64;

#[derive(Clone, Copy)]
struct Window {
    at: u64,
    len: usize,
    bytes: [u8; WINDOW_MOST],
}

thread_local! {
    static WINDOW: std::cell::Cell<Option<Window>> = const { std::cell::Cell::new(None) };
}

pub(super) struct Opened {
    restore: Option<Option<Window>>,
}

impl Drop for Opened {
    fn drop(&mut self) {
        if let Some(before) = self.restore {
            WINDOW.with(|w| w.set(before));
        }
    }
}

pub(super) fn window(at: u64, len: usize) -> Opened {
    if !switches().one_read || at < 0x1_0000 || len > WINDOW_MOST {
        return Opened { restore: None };
    }
    let before = WINDOW.with(|w| w.get());
    let mut bytes = [0u8; WINDOW_MOST];
    // SAFETY: `bytes` has `WINDOW_MOST >= len` writable bytes; `copy_known` is VEH-guarded.
    let ok = crate::safecopy::copy_known(at as *const u8, bytes.as_mut_ptr(), len)
        || crate::host::read_into(at as *const u8, &mut bytes[..len]);
    let now = ok.then_some(Window { at, len, bytes });
    WINDOW.with(|w| w.set(now));
    Opened { restore: Some(before) }
}

#[inline]
pub(super) fn windowed<T: Copy + Default>(at: u64) -> Option<T> {
    if !switches().one_read {
        return None;
    }
    let w = WINDOW.with(|w| w.get())?;
    from_window(&w, at)
}

fn from_window<T: Copy + Default>(w: &Window, at: u64) -> Option<T> {
    let off = usize::try_from(at.checked_sub(w.at)?).ok()?;
    let n = size_of::<T>();
    if off.checked_add(n)? > w.len {
        return None;
    }
    let mut v = T::default();
    // SAFETY: `v` is `Copy` plain data of `n` bytes, and `off + n <= w.len <= WINDOW_MOST`.
    unsafe { std::ptr::copy_nonoverlapping(w.bytes.as_ptr().add(off), (&raw mut v).cast::<u8>(), n) };
    Some(v)
}

// ---- SAID_LOCAL ----

pub(super) const SAID_BOUND: usize = 0;
pub(super) const SAID_UNBUILT: usize = 1;

thread_local! {
    static SAID_HERE: std::cell::RefCell<[HashSet<String>; 2]> =
        std::cell::RefCell::new([HashSet::new(), HashSet::new()]);
}

pub(super) fn said_here(which: usize, hash: &str) -> bool {
    if !switches().said_local {
        return false;
    }
    SAID_HERE.with(|s| {
        let mut sets = s.borrow_mut();
        let seen = &mut sets[which];
        if seen.contains(hash) {
            return true;
        }
        seen.insert(hash.to_owned());
        false
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn triangles(vb: u64, ib: u64, tf: u64, vertices: u32, indices: u32) -> D3D12_RAYTRACING_GEOMETRY_DESC {
        D3D12_RAYTRACING_GEOMETRY_DESC {
            Type: D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES,
            Flags: D3D12_RAYTRACING_GEOMETRY_FLAG_OPAQUE,
            Anonymous: D3D12_RAYTRACING_GEOMETRY_DESC_0 {
                Triangles: D3D12_RAYTRACING_GEOMETRY_TRIANGLES_DESC {
                    Transform3x4: tf,
                    IndexFormat: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R16_UINT,
                    VertexFormat: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R32G32B32_FLOAT,
                    IndexCount: indices,
                    VertexCount: vertices,
                    IndexBuffer: ib,
                    VertexBuffer: D3D12_GPU_VIRTUAL_ADDRESS_AND_STRIDE {
                        StartAddress: vb,
                        StrideInBytes: 12,
                    },
                },
            },
        }
    }

    fn bottom(
        g: &[D3D12_RAYTRACING_GEOMETRY_DESC],
        flags: i32,
    ) -> D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
        D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
            Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_BOTTOM_LEVEL,
            Flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAGS(flags),
            NumDescs: g.len() as u32,
            DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
            Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 {
                pGeometryDescs: g.as_ptr(),
            },
        }
    }

    #[test]
    fn prebuild_memo_key_ignores_nonzero_addresses_and_respects_shape() {
        let mut ka = Vec::new();
        let mut kb = Vec::new();
        let mut kc = Vec::new();
        let a = [triangles(0x1000, 0x2000, 0, 30, 90)];
        let b = [triangles(0x9000_0000, 0x7000, 0, 30, 90)];
        let c = [triangles(0x1000, 0, 0, 30, 90)];
        assert!(key_into(&mut ka, &bottom(&a, 2), &a));
        assert!(key_into(&mut kb, &bottom(&b, 2), &b));
        assert!(key_into(&mut kc, &bottom(&c, 2), &c));
        assert_eq!(ka, kb);
        assert_ne!(ka, kc);
    }

    #[test]
    fn prebuild_memo_evicts_unasked_shapes_first_and_keeps_its_index_whole() {
        let mut m = Memo::new(3);
        assert!(!m.put(&[1], [10, 11, 12]));
        assert!(!m.put(&[2], [20, 21, 22]));
        assert!(!m.put(&[3], [30, 31, 32]));
        assert!(!m.put(&[2], [25, 26, 27]));
        assert_eq!(m.get(&[2]), Some([25, 26, 27]));
        assert_eq!(m.get(&[1]), Some([10, 11, 12]));
        assert!(m.put(&[4], [40, 41, 42]));
        assert_eq!(m.get(&[3]), None);
        assert_eq!(m.get(&[1]), Some([10, 11, 12]));
        assert_eq!(m.get(&[2]), Some([25, 26, 27]));
        assert_eq!(m.get(&[4]), Some([40, 41, 42]));
        for n in 5..200u64 {
            m.put(&[n, n], [n; 3]);
            assert_eq!(m.get(&[n, n]), Some([n; 3]));
            assert_eq!(m.slots.len(), 3);
            assert_eq!(m.index.len(), 3);
            for (i, slot) in m.slots.iter().enumerate() {
                assert_eq!(m.index.get(&slot.key[..]), Some(&i));
            }
        }
        assert_eq!(MEMO_MOST, 131_072);
    }

    #[test]
    fn window_reads_exact_slices_and_rejects_out_of_bounds() {
        let mut bytes = [0u8; WINDOW_MOST];
        bytes[0..4].copy_from_slice(&0x1234_5678u32.to_le_bytes());
        bytes[16..24].copy_from_slice(&0xdead_beef_cafe_babeu64.to_le_bytes());
        let w = Window {
            at: 0x10_0000,
            len: 24,
            bytes,
        };
        assert_eq!(from_window::<u32>(&w, 0x10_0000), Some(0x1234_5678));
        assert_eq!(from_window::<u64>(&w, 0x10_0010), Some(0xdead_beef_cafe_babe));
        assert_eq!(from_window::<u32>(&w, 0x10_0016), None);
        assert_eq!(from_window::<u32>(&w, 0x0f_fffc), None);
    }

    #[test]
    fn no_positions_only_skips_copies_when_shader_replace_is_off_and_pool_unasked() {
        assert_eq!(copied_triangles_with(500, true, true, false), 0);
        assert_eq!(copied_triangles_with(500, true, false, false), 500);
        assert_eq!(copied_triangles_with(500, true, true, true), 500);
        assert_eq!(copied_triangles_with(500, false, true, false), 500);
        assert!(enabled_from(None));
        assert!(!enabled_from(Some("0")));
    }
}
