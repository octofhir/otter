//! NEON comparison and sum of byte runs in one fixed local view.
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
        let [right, difference, sum] = assigned.fp_temps[..3].try_into().expect("packet vectors");
        let single = self.ops.new_dynamic_label();
        let scalar = self.ops.new_dynamic_label();
        let done = self.ops.new_dynamic_label();
        self.emit_equal_sum_bounds(
            [base, len, from, to, index, limit, fuel],
            PACKET_BYTES,
            single,
        );
        dynasm!(self.ops ; .arch aarch64
            ; ldr q31, [x16] ; ldr Q(right), [x17]
            ; eor V(difference).b16, V(right).b16, v31.b16
            ; uaddlp V(sum).h8, v31.b16);
        for offset in (VECTOR_BYTES..PACKET_BYTES).step_by(VECTOR_BYTES) {
            let offset = offset as u32;
            dynasm!(self.ops ; .arch aarch64
                ; ldr q31, [x16, offset] ; ldr Q(right), [x17, offset]
                ; eor V(right).b16, V(right).b16, v31.b16
                ; orr V(difference).b16, V(difference).b16, V(right).b16
                ; uadalp V(sum).h8, v31.b16);
        }
        let (bits, packet, vector) = (COUNT_BITS as u32, PACKET_BYTES as u32, VECTOR_BYTES as u32);
        dynasm!(self.ops ; .arch aarch64
            ; umaxv B(difference), V(difference).b16
            ; umov w16, V(difference).b[0] ; cbnz w16, =>single
            ; uaddlv s31, V(sum).h8
            ; umov W(out), v31.s[0]
            ; lsl W(out), W(out), bits
            ; orr WSP(out), W(out), packet ; b =>done
            ; =>single);
        self.emit_equal_sum_bounds(
            [base, len, from, to, index, limit, fuel],
            VECTOR_BYTES,
            scalar,
        );
        dynasm!(self.ops ; .arch aarch64
            ; ldr q31, [x16] ; ldr Q(right), [x17]
            ; eor V(right).b16, V(right).b16, v31.b16
            ; umaxv B(right), V(right).b16
            ; umov w17, V(right).b[0] ; cbnz w17, =>scalar
            ; uaddlv h31, v31.b16
            ; umov W(out), v31.h[0]
            ; lsl W(out), W(out), bits
            ; orr WSP(out), W(out), vector ; b =>done
            ; =>scalar
            ; lsl W(out), W(first), bits
            ; orr WSP(out), W(out), 1
            ; =>done);
    }

    fn emit_equal_sum_bounds(
        &mut self,
        [base, len, from, to, index, limit, fuel]: [u8; 7],
        count: usize,
        miss: DynamicLabel,
    ) {
        let count = count as u32;
        let last = count - 1;
        dynasm!(self.ops ; .arch aarch64
            ; cmp XSP(fuel), count ; b.lt =>miss
            ; adds w17, WSP(index), last ; b.vs =>miss
            ; cmp w17, W(limit) ; b.ge =>miss
            ; add w16, WSP(from), last ; tbnz w16, #31, =>miss
            ; cmp XSP(len), w16, uxtw ; b.ls =>miss
            ; add w17, WSP(to), last ; tbnz w17, #31, =>miss
            ; cmp XSP(len), w17, uxtw ; b.ls =>miss
            ; add x16, XSP(base), W(from), uxtw
            ; add x17, XSP(base), W(to), uxtw);
    }
}
