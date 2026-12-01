//! NEON comparison and sum of sixteen bytes in one fixed local view.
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
        let count = PACKET_BYTES as u32;
        let last = count - 1;
        let bits = COUNT_BITS as u32;
        let scalar = self.ops.new_dynamic_label();
        let done = self.ops.new_dynamic_label();
        dynasm!(self.ops ; .arch aarch64
            ; cmp XSP(fuel), count ; b.lt =>scalar
            ; adds w17, WSP(index), last ; b.vs =>scalar
            ; cmp w17, W(limit) ; b.ge =>scalar
            ; add w16, WSP(from), last ; tbnz w16, #31, =>scalar
            ; cmp XSP(len), w16, uxtw ; b.ls =>scalar
            ; add w17, WSP(to), last ; tbnz w17, #31, =>scalar
            ; cmp XSP(len), w17, uxtw ; b.ls =>scalar
            ; add x16, XSP(base), W(from), uxtw
            ; add x17, XSP(base), W(to), uxtw
            ; ldr q31, [x16] ; ldr Q(right), [x17]
            ; eor V(right).b16, V(right).b16, v31.b16
            ; umaxv B(right), V(right).b16
            ; umov w17, V(right).b[0] ; cbnz w17, =>scalar
            ; uaddlv h31, v31.b16
            ; umov W(out), v31.h[0]
            ; lsl W(out), W(out), bits
            ; orr WSP(out), W(out), count ; b =>done
            ; =>scalar
            ; lsl W(out), W(first), bits
            ; orr WSP(out), W(out), 1
            ; =>done);
    }
}
