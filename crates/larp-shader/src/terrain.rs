// Copyright (C) 2026 the Kelvaroq contributors.
// SPDX-License-Identifier: GPL-3.0-or-later
//
// Terrain 24 producer containers: EXECZ wave-skip hoisting (`LARP_TERRAIN_EXECZ`,
// default on; `=0` disables).

use crate::wave_skip::{self, Mode};
use std::sync::OnceLock;

const PRODUCERS: &[u64] = &[
    0x0cab_2df5_2637_00b8,
    0x1bc3_0d0a_a256_7f45,
    0x2910_93ba_fc87_37b0,
    0x45b3_0d12_7989_d5b6,
    0x4929_4915_0c83_ef8c,
    0x49fb_3780_1c72_7142,
    0x4a61_ecb2_d9d2_b19e,
    0x4f84_1264_02d1_c93f,
    0x56c0_a384_01e1_508f,
    0x5f2c_4cfa_8e5d_40d3,
    0x773a_fa98_1cc5_2a18,
    0x81fa_fbc3_c8d7_bb76,
    0x9181_6a72_91f9_f729,
    0xa677_9788_7582_45e1,
    0xaad8_a460_9fc0_a232,
    0xab7d_f883_c07b_9149,
    0xb36b_ceb4_2bc1_8359,
    0xbb59_2eba_b15e_2c4b,
    0xc7e8_d210_5d2a_5e58,
    0xc951_05cd_c67c_2fb3,
    0xd413_8679_ab98_6ea5,
    0xdcb7_b180_1047_743b,
    0xe73f_844e_996f_e0ac,
    0xf932_66e6_1e93_cce5,
];

pub(crate) const RULE: &[u8] = b"terrain producer EXECZ vote";

pub fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        let value = std::env::var("LARP_TERRAIN_EXECZ").ok();
        !matches!(
            value.as_deref().map(str::trim).map(str::to_ascii_lowercase).as_deref(),
            Some("0" | "off" | "false" | "no")
        )
    })
}

pub(crate) fn selected(container: &[u8]) -> bool {
    if !enabled() {
        return false;
    }
    let digest = blake3::hash(container);
    let hash = u64::from_be_bytes(digest.as_bytes()[..8].try_into().expect("eight bytes"));
    PRODUCERS.binary_search(&hash).is_ok()
}

/// Runs `f` with the EXECZ wave-skip mode on when `container` is one of the 24
/// terrain producers.
pub(crate) fn translate<T>(container: &[u8], f: impl FnOnce() -> T) -> T {
    if !selected(container) {
        return f();
    }
    wave_skip::with_mode(Mode::Auto, f)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_producer_table_is_sorted_and_has_twenty_four_entries() {
        assert_eq!(PRODUCERS.len(), 24);
        let mut sorted = PRODUCERS.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.as_slice(), PRODUCERS);
    }
}
