//! SSE2 comparison and sum of sixteen bytes in one fixed local view.
//!
//! # Contents
//! - Check both packet ranges, the loop limit and the remaining poll fuel.
//! - Reduce equal pairs to an unsigned sum and charge their exact count.
//!
//! # Invariants
//! A failed packet check returns the freshly checked scalar byte. There is
//! no allocation, mutation or changed deopt state in this node.

use dynasmrt::{DynasmApi, DynasmLabelApi, dynasm};

use super::{Codegen, NodeId};
use crate::graph::typed_compare_loop::{COUNT_BITS, PACKET_BYTES};

impl Codegen<'_> {
    pub(super) fn emit_uint8_equal_sum(&mut self, node: NodeId) {
        let assigned = self.allocation.node(node);
        let gp = |i| Self::gp(assigned.inputs[i]);
        let (base, len, from, to) = (gp(0), gp(1), gp(2), gp(3));
        let (index, limit, fuel, first) = (gp(4), gp(5), gp(6), gp(7));
        let out = Self::gp(assigned.result.expect("comparison packet"));
        let right = assigned.fp_temps[0];
        let count = PACKET_BYTES as i8;
        let last = count - 1;
        let bits = COUNT_BITS as i8;
        let scalar = self.ops.new_dynamic_label();
        let done = self.ops.new_dynamic_label();
        dynasm!(self.ops ; .arch x64
            ; cmp Rq(fuel), i32::from(count) ; jl =>scalar
            ; mov r10d, Rd(index) ; add r10d, BYTE last ; jo =>scalar
            ; cmp r10d, Rd(limit) ; jge =>scalar
            ; mov r10d, Rd(from) ; add r10d, BYTE last ; jo =>scalar
            ; cmp Rq(len), r10 ; jbe =>scalar
            ; mov r10d, Rd(to) ; add r10d, BYTE last ; jo =>scalar
            ; cmp Rq(len), r10 ; jbe =>scalar
            ; mov r10d, Rd(from) ; mov r11d, Rd(to)
            ; movdqu xmm15, [Rq(base) + r10]
            ; movdqu Rx(right), [Rq(base) + r11]
            ; pcmpeqb Rx(right), xmm15 ; pmovmskb r10d, Rx(right)
            ; cmp r10d, 65535 ; jne =>scalar
            ; pxor Rx(right), Rx(right)
            ; psadbw xmm15, Rx(right)
            ; movhlps Rx(right), xmm15
            ; paddq xmm15, Rx(right)
            ; movd Rd(out), xmm15
            ; shl Rd(out), BYTE bits ; or Rd(out), BYTE count ; jmp =>done
            ; =>scalar
            ; mov Rd(out), Rd(first) ; shl Rd(out), BYTE bits ; or Rd(out), 1
            ; =>done);
    }
}
