//! Scan a Latin-1 repeat with a small exact set of stopping bytes.
//!
//! # Contents
//! - Sixteen-byte NEON comparisons with exact first-rejection extraction.
//! - The bounded scalar remainder over the same constants.
//!
//! # Invariants
//! - x19 is the subject, x20 its byte length, x21 the current position.
//! - A vector load is wholly inside the subject. The next position denotes
//!   the first rejected byte or the subject end, as in the scalar matcher.
//! - Only volatile x9–x11 and v0–v5 are used as scratch; x14 retains the
//!   repeat's start. Scanning makes no calls and takes no backtrack steps.

use dynasmrt::{DynamicLabel, DynasmApi, DynasmLabelApi, aarch64::Assembler, dynasm};

pub(super) fn emit(ops: &mut Assembler, stops: &[u8], done: DynamicLabel) {
    let [first, rest @ ..] = stops else {
        dynasm!(ops ; .arch aarch64 ; mov x21, x20);
        return;
    };
    let loop_vector = ops.new_dynamic_label();
    let found = ops.new_dynamic_label();
    let scalar = ops.new_dynamic_label();
    let first = u32::from(*first);
    dynasm!(ops ; .arch aarch64
        ; sub x11, x20, x21
        ; cmp x11, #16
        ; b.lo =>scalar
        ; sub x11, x20, #16
        ; movi v2.b16, first);
    for (index, &byte) in rest.iter().enumerate() {
        let vector = 3 + index as u8;
        dynasm!(ops ; .arch aarch64 ; movi V(vector).b16, u32::from(byte));
    }
    dynasm!(ops ; .arch aarch64
        ; =>loop_vector
        ; ldr q0, [x19, x21]
        ; cmeq v1.b16, v0.b16, v2.b16);
    for index in 0..rest.len() {
        let vector = 3 + index as u8;
        dynasm!(ops ; .arch aarch64
            ; cmeq v5.b16, v0.b16, V(vector).b16
            ; orr v1.b16, v1.b16, v5.b16);
    }
    // Narrow each pair of byte masks to a pair of nibbles. The first set
    // bit in the resulting doubleword is four times the first rejected lane.
    dynasm!(ops ; .arch aarch64
        ; shrn v1.b8, v1.h8, #4
        ; fmov x9, d1
        ; cbnz x9, =>found
        ; add x21, x21, #16
        ; cmp x21, x11
        ; b.ls =>loop_vector
        ; b =>scalar
        ; =>found
        ; rbit x9, x9
        ; clz x9, x9
        ; add x21, x21, x9, lsr #2
        ; b =>done
        ; =>scalar
        ; cmp x21, x20
        ; b.hs =>done
        ; ldrb w9, [x19, x21]);
    for &byte in stops {
        dynasm!(ops ; .arch aarch64 ; cmp w9, u32::from(byte) ; b.eq =>done);
    }
    dynasm!(ops ; .arch aarch64 ; add x21, x21, #1 ; b =>scalar);
}
