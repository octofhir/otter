//! SSE2 comparison and sum of byte runs in one fixed local view.
//!
//! # Contents
//! - Check both packet ranges, the loop limit and the remaining poll fuel.
//! - Reduce four adjacent pairs of vectors with one bounds and fuel check.
//! - Retry a single vector on a partial run or mismatch.
//!
//! # Invariants
//! A failed single-vector check returns the freshly checked scalar byte.
//! The caller still owns mismatch position, checked sums and poll semantics.

use dynasmrt::{DynamicLabel, DynasmApi, DynasmLabelApi, dynasm};

use super::{Codegen, NodeId};
use crate::graph::typed_compare_loop::{COUNT_BITS, PACKET_BYTES, VECTOR_BYTES};

impl Codegen<'_> {
    pub(super) fn emit_uint8_equal_sum(&mut self, node: NodeId) {
        let assigned = self.allocation.node(node);
        let gp = |i| Self::gp(assigned.inputs[i]);
        let (base, len, from, to) = (gp(0), gp(1), gp(2), gp(3));
        let (index, limit, fuel, first) = (gp(4), gp(5), gp(6), gp(7));
        let out = Self::gp(assigned.result.expect("comparison packet"));
        let [right, equal, sum] = assigned.fp_temps[..3].try_into().expect("packet vectors");
        let single = self.ops.new_dynamic_label();
        let scalar = self.ops.new_dynamic_label();
        let done = self.ops.new_dynamic_label();
        self.emit_equal_sum_bounds([len, from, to, index, limit, fuel], PACKET_BYTES, single);
        dynasm!(self.ops ; .arch x64
            ; movdqu xmm15, [Rq(base) + r10] ; movdqu Rx(equal), [Rq(base) + r11]
            ; pcmpeqb Rx(equal), xmm15
            ; pxor Rx(right), Rx(right) ; psadbw xmm15, Rx(right)
            ; movdqa Rx(sum), xmm15);
        for offset in (VECTOR_BYTES..PACKET_BYTES).step_by(VECTOR_BYTES) {
            let offset = offset as i32;
            dynasm!(self.ops ; .arch x64
                ; movdqu xmm15, [Rq(base) + r10 + offset]
                ; movdqu Rx(right), [Rq(base) + r11 + offset]
                ; pcmpeqb Rx(right), xmm15 ; pand Rx(equal), Rx(right)
                ; pxor Rx(right), Rx(right) ; psadbw xmm15, Rx(right)
                ; paddq Rx(sum), xmm15);
        }
        let (bits, packet, vector) = (COUNT_BITS as i8, PACKET_BYTES as i8, VECTOR_BYTES as i8);
        dynasm!(self.ops ; .arch x64
            ; pmovmskb r10d, Rx(equal) ; cmp r10d, 65535 ; jne =>single
            ; movhlps Rx(right), Rx(sum) ; paddq Rx(sum), Rx(right)
            ; movd Rd(out), Rx(sum)
            ; shl Rd(out), BYTE bits ; or Rd(out), BYTE packet ; jmp =>done
            ; =>single);
        self.emit_equal_sum_bounds([len, from, to, index, limit, fuel], VECTOR_BYTES, scalar);
        dynasm!(self.ops ; .arch x64
            ; movdqu xmm15, [Rq(base) + r10]
            ; movdqu Rx(right), [Rq(base) + r11]
            ; pcmpeqb Rx(right), xmm15 ; pmovmskb r10d, Rx(right)
            ; cmp r10d, 65535 ; jne =>scalar
            ; pxor Rx(right), Rx(right)
            ; psadbw xmm15, Rx(right)
            ; movhlps Rx(right), xmm15
            ; paddq xmm15, Rx(right)
            ; movd Rd(out), xmm15
            ; shl Rd(out), BYTE bits ; or Rd(out), BYTE vector ; jmp =>done
            ; =>scalar
            ; mov Rd(out), Rd(first) ; shl Rd(out), BYTE bits ; or Rd(out), 1
            ; =>done);
    }

    fn emit_equal_sum_bounds(
        &mut self,
        [len, from, to, index, limit, fuel]: [u8; 6],
        count: usize,
        miss: DynamicLabel,
    ) {
        let count = count as i8;
        let last = count - 1;
        dynasm!(self.ops ; .arch x64
            ; cmp Rq(fuel), i32::from(count) ; jl =>miss
            ; mov r10d, Rd(index) ; add r10d, BYTE last ; jo =>miss
            ; cmp r10d, Rd(limit) ; jge =>miss
            ; mov r10d, Rd(from) ; add r10d, BYTE last ; jo =>miss
            ; cmp Rq(len), r10 ; jbe =>miss
            ; mov r10d, Rd(to) ; add r10d, BYTE last ; jo =>miss
            ; cmp Rq(len), r10 ; jbe =>miss
            ; mov r10d, Rd(from) ; mov r11d, Rd(to));
    }
}
