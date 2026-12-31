//! AArch64 single-byte and sixteen-byte steps for fixed typed-view copies.
//!
//! # Invariants
//! The first byte is already checked and loaded. Wider writes explicitly
//! prove their bounds, loop limit, poll budget and forward-copy ordering.

use dynasmrt::{DynasmApi, DynasmLabelApi, dynasm};

use super::{Codegen, NodeId, Repr};

impl Codegen<'_> {
    pub(super) fn emit_copy_uint8_step(&mut self, node: NodeId, within: bool) {
        let assigned = self.allocation.node(node);
        let gp = |index: usize| Self::gp(assigned.inputs[index]);
        let (source, target, source_len, target_len) = (gp(0), gp(1), gp(2), gp(3));
        let (index, fuel, first) = (gp(4), gp(6), gp(7));
        let result = Self::gp(assigned.result.expect("copy step"));
        let scalar = self.ops.new_dynamic_label();
        let done = self.ops.new_dynamic_label();
        dynasm!(self.ops ; .arch aarch64 ; cmp XSP(fuel), #16 ; b.lt =>scalar);
        if self.graph.node(self.graph.node(node).inputs[5]).repr == Repr::Float64 {
            let limit = Self::fp(assigned.inputs[5]);
            dynasm!(self.ops ; .arch aarch64
                ; fcvtzs w17, D(limit)
                ; scvtf d31, w17 ; fcmp d31, D(limit) ; b.ne =>scalar);
        } else {
            let limit = gp(5);
            dynasm!(self.ops ; .arch aarch64 ; mov w17, W(limit));
        }
        dynasm!(self.ops ; .arch aarch64
            ; sub w17, w17, W(index) ; cmp w17, #16 ; b.lt =>scalar);
        if within {
            self.emit_within_uint8_packet(
                [source, target, source_len, target_len],
                first,
                result,
                scalar,
                done,
            );
            return;
        }
        dynasm!(self.ops ; .arch aarch64
            ; add w16, WSP(index), #15
            ; cmp XSP(source_len), w16, uxtw ; b.ls =>scalar
            ; cmp XSP(target_len), w16, uxtw ; b.ls =>scalar
            // Negative deltas compare above 16 unsigned. A small positive
            // delta would overwrite a byte this packet had not read yet.
            ; sub x17, X(target), X(source) ; cmp x17, #16 ; b.lo =>scalar
            ; add x16, XSP(source), W(index), uxtw
            ; add x17, XSP(target), W(index), uxtw
            ; ldr q31, [x16] ; str q31, [x17]
            ; mov W(result), #16 ; b =>done
            ; =>scalar ; strb W(first), [X(target), W(index), uxtw]
            ; mov W(result), #1 ; =>done);
    }
    /// A same-view copy may read bytes already produced in this packet.
    /// Keep forward load/store order for those overlap distances.
    fn emit_within_uint8_packet(
        &mut self,
        [base, length, from, to]: [u8; 4],
        first: u8,
        result: u8,
        scalar: dynasmrt::DynamicLabel,
        done: dynasmrt::DynamicLabel,
    ) {
        let vector = self.ops.new_dynamic_label();
        let fill = self.ops.new_dynamic_label();
        let written = self.ops.new_dynamic_label();
        dynasm!(self.ops ; .arch aarch64
            ; add w16, WSP(from), #15 ; tbnz w16, #31, =>scalar
            ; cmp XSP(length), w16, uxtw ; b.ls =>scalar
            ; add w17, WSP(to), #16 ; tbnz w17, #31, =>scalar
            ; sub w17, w17, #1
            ; cmp XSP(length), w17, uxtw ; b.ls =>scalar
            ; add x16, XSP(base), W(from), uxtw
            ; add x17, XSP(base), W(to), uxtw
            // Every operand has been consumed before using the result as scratch.
            ; sub X(result), x17, x16
            ; cbz X(result), =>written
            ; cmp XSP(result), #16 ; b.hs =>vector
            ; cmp XSP(result), #1 ; b.eq =>fill);
        for offset in 0..16 {
            dynasm!(self.ops ; .arch aarch64
                ; ldrb W(result), [x16, offset] ; strb W(result), [x17, offset]);
        }
        dynasm!(self.ops ; .arch aarch64
            ; b =>written
            ; =>vector
            ; ldr q31, [x16] ; str q31, [x17] ; b =>written
            ; =>fill
            ; ldrb W(result), [x16] ; dup v31.b16, W(result) ; str q31, [x17]
            ; =>written
            ; mov W(result), #16 ; b =>done
            ; =>scalar ; strb W(first), [X(base), W(to), uxtw]
            ; mov W(result), #1 ; =>done);
    }
}
