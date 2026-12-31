//! Scan a Latin-1 repeat with a small exact set of stopping bytes.
//!
//! # Contents
//! - Sixteen-byte SSE2 comparisons, with a lane mask for the first rejection.
//! - The bounded scalar remainder over the same constants.
//!
//! # Invariants
//! - r12 is the subject, r13 its byte length, r14 the current position.
//! - A vector load is wholly inside the subject. The next position denotes
//!   the first rejected byte or the subject end, as in the scalar matcher.
//! - Only volatile rax, rdx and xmm0–xmm5 are used as scratch; rdi retains
//!   the repeat's start. Scanning makes no calls and takes no backtrack steps.

use dynasmrt::{DynamicLabel, DynasmApi, DynasmLabelApi, dynasm, x64::Assembler};

pub(super) fn emit(ops: &mut Assembler, stops: &[u8], done: DynamicLabel) {
    if stops.is_empty() {
        dynasm!(ops ; .arch x64 ; mov r14, r13);
        return;
    }
    let loop_vector = ops.new_dynamic_label();
    let found = ops.new_dynamic_label();
    let scalar = ops.new_dynamic_label();
    dynasm!(ops ; .arch x64
        ; mov rdx, r13
        ; sub rdx, r14
        ; cmp rdx, 16
        ; jb =>scalar
        ; lea rdx, [r13 - 16]);
    for (index, &byte) in stops.iter().enumerate() {
        let vector = 2 + index as u8;
        let word = i32::from_le_bytes([byte; 4]);
        dynasm!(ops ; .arch x64
            ; mov eax, word
            ; movd Rx(vector), eax
            ; pshufd Rx(vector), Rx(vector), 0);
    }
    dynasm!(ops ; .arch x64
        ; =>loop_vector
        ; movdqu xmm0, [r12 + r14]
        ; movdqa xmm1, xmm0
        ; pcmpeqb xmm1, xmm2);
    for index in 1..stops.len() {
        let vector = 2 + index as u8;
        dynasm!(ops ; .arch x64
            ; movdqa xmm5, xmm0
            ; pcmpeqb xmm5, Rx(vector)
            ; por xmm1, xmm5);
    }
    dynasm!(ops ; .arch x64
        ; pmovmskb eax, xmm1
        ; test eax, eax
        ; jnz =>found
        ; add r14, 16
        ; cmp r14, rdx
        ; jbe =>loop_vector
        ; jmp =>scalar
        ; =>found
        ; bsf eax, eax
        ; add r14, rax
        ; jmp =>done
        ; =>scalar
        ; cmp r14, r13
        ; jae =>done
        ; movzx eax, BYTE [r12 + r14]);
    for &byte in stops {
        dynasm!(ops ; .arch x64 ; cmp eax, i32::from(byte) ; je =>done);
    }
    dynasm!(ops ; .arch x64 ; add r14, 1 ; jmp =>scalar);
}
