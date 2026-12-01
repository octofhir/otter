//! Comparisons against retained compressed map words on AArch64.
//!
//! # Contents
//! - Load one map word and normalize a set from one encodable page.
//! - Compare that word against any selected map without changing the word.
//!
//! # Invariants
//! - The caller proves a live cell before the map read.
//! - Subtraction is modulo 2^32, so an out-of-page map cannot alias a hit.
//! - The loaded word lives in `w16`; comparisons may clobber `w17`.

use dynasmrt::{DynasmApi, aarch64::Assembler, dynasm};

pub(crate) fn load(ops: &mut Assembler, cell: u8, maps: &[u32]) -> u32 {
    dynasm!(ops ; .arch aarch64 ; ldr w16, [X(cell), otter_vm::jit::JIT_MAP_WORD_BYTE]);
    let Some(first) = maps.first() else {
        return 0;
    };
    let page = first >> 12;
    if maps.len() > 1 && (1..4096).contains(&page) && maps.iter().all(|map| map >> 12 == page) {
        dynasm!(ops ; .arch aarch64 ; sub w16, w16, page, lsl #12);
        page << 12
    } else {
        0
    }
}

/// Set the flags for `w16 - map`, using its already subtracted bias.
pub(crate) fn compare(ops: &mut Assembler, map: u32) {
    let (high, low) = (map >> 12, map & 0xfff);
    if high == 0 {
        dynasm!(ops ; .arch aarch64 ; cmp w16, low);
    } else if high < 4096 {
        dynasm!(ops ; .arch aarch64 ; sub w17, w16, high, lsl #12 ; cmp w17, low);
    } else {
        crate::template::arm64::values::emit_load_u64(ops, 17, u64::from(map));
        dynasm!(ops ; .arch aarch64 ; cmp w16, w17);
    }
}
