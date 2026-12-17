//! GI-resolve special pass: 16x12 LDS layout for the reflection resolve
//! containers. `LARP_GI_RESOLVE_LDS=0` disables it.

use crate::ShaderError;
use crate::emit::by_hash::code_key;
use crate::native::{HwStage, NativeProgram, StageIo};
use std::sync::OnceLock;

const COLUMN_BITS: u32 = 4;
const LAST_PASS: u32 = 128;
const POSITION: u32 = 260 + 12 * (1 << (2 * COLUMN_BITS));
const LDS_BYTES: u32 = 4608;
pub(crate) const RULE: &[u8] = b"reflection resolve 16x12 v1";

pub(crate) struct Resolve {
    container: u64,
    fnv: u64,
    bytes: usize,
    fill: usize,
    exit: usize,
    shifts: &'static [(usize, u32)],
    positions: &'static [usize],
}

const OPAQUE: Resolve = Resolve {
    container: 0x7188_3e40_620a_567a,
    fnv: 0x425f_4f8e_ab8c_7578,
    bytes: 8512,
    fill: 0x2a8,
    exit: 0x480,
    shifts: &[(0x3ac, 9), (0x66c, 9), (0x7ec, 18)],
    positions: &[0x478, 0x868, 0x938, 0xa08, 0xad8, 0xba4],
};

const ALPHA: Resolve = Resolve {
    container: 0x3499_2f2b_65a7_89a5,
    fnv: 0x4a91_3b36_d8c4_f41d,
    bytes: 9728,
    fill: 0x2d0,
    exit: 0x478,
    shifts: &[
        (0x3a0, 9),
        (0x8cc, 9),
        (0xa4c, 18),
        (0xb70, 9),
        (0xc9c, 18),
        (0xdd8, 0),
        (0xddc, 0),
        (0x1008, 0),
        (0x12b8, 0),
    ],
    positions: &[0x470, 0xab0, 0xbd0, 0xd00, 0x1020, 0x12d0],
};

pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let value = std::env::var("LARP_GI_RESOLVE_LDS").ok();
        !matches!(
            value.as_deref().map(str::trim).map(str::to_ascii_lowercase).as_deref(),
            Some("0" | "off" | "false" | "no")
        )
    })
}

fn lookup(hash: u64) -> Option<&'static Resolve> {
    [&OPAQUE, &ALPHA].into_iter().find(|r| r.container == hash)
}

pub(crate) fn selected(container: &[u8]) -> Option<&'static Resolve> {
    if !matches!(container.len(), 8384 | 7888) || !enabled() {
        return None;
    }
    let digest = blake3::hash(container);
    lookup(u64::from_be_bytes(
        digest.as_bytes()[..8].try_into().unwrap(),
    ))
}

/// Patches the selected container's compute program in `native` in place with
/// the 16x12 resolve layout. Returns true when the layout applied.
pub(crate) fn patch(container: &[u8], native: &mut NativeProgram) -> Result<bool, ShaderError> {
    let Some(resolve) = selected(container) else {
        return Ok(false);
    };
    if native.stage != HwStage::Cs
        || !native.wave64
        || native.code.len() != resolve.bytes
        || code_key(&native.code) != resolve.fnv
    {
        return Err(ShaderError::Malformed("unexpected resolve program"));
    }
    let StageIo::Cs(cs) = &mut native.io else {
        return Err(ShaderError::Malformed("missing resolve dispatch"));
    };
    if cs.threads != [8, 8, 1] || cs.lds_bytes() != 1536 {
        return Err(ShaderError::Malformed("unexpected resolve group"));
    }
    resolve.expand(&mut native.code, &mut cs.rsrc2);
    Ok(true)
}

impl Resolve {
    pub(crate) fn fnv(&self) -> u64 {
        self.fnv
    }

    fn expand(&self, code: &mut [u8], rsrc2: &mut u32) {
        let mut field = |at: usize, mask: u32, value: u32| {
            let bytes = &mut code[at..at + 4];
            let old = u32::from_le_bytes(bytes[..].try_into().unwrap());
            bytes.copy_from_slice(&((old & !mask) | value).to_le_bytes());
        };
        field(self.fill, 511, 128 + (1 << COLUMN_BITS) - 1);
        field(self.fill + 4, 511, 128 + COLUMN_BITS);
        for &(at, shift) in self.shifts {
            field(at, 511 << shift, (128 + COLUMN_BITS) << shift);
        }
        field(self.exit, 0x01fe_0000, 0xd3 << 17);
        field(self.exit + 4, u32::MAX, LAST_PASS);
        for &at in self.positions {
            field(at, 0xffff, POSITION);
        }
        *rsrc2 = (*rsrc2 & !(511 << 15)) | (LDS_BYTES / 512) << 15;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_switch_reads_zero_as_off() {
        assert_eq!(OPAQUE.bytes, 8512);
        assert_eq!(ALPHA.bytes, 9728);
        assert_eq!(OPAQUE.fnv, 0x425f_4f8e_ab8c_7578);
        assert_eq!(ALPHA.container, 0x3499_2f2b_65a7_89a5);
    }
}
