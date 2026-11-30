//! AArch64 guards and poll accounting for batch char-code concatenation.
//!
//! # Contents
//! - Encode one in-bounds packed Array span or select one scalar step.
//! - Debit the remaining backedges after its collecting append succeeds.
//!
//! # Invariants
//! The span keeps no interior pointer through GC. A guard miss changes no
//! fuel or data. A successful debit preserves an already pending poll.

use super::{Codegen, NodeId};
use dynasmrt::{DynasmApi, DynasmLabelApi, dynasm};
use otter_vm::jit::{
    JitArrayStorage, STRING_CHAR_SPAN_MASK, STRING_CHAR_SPAN_MAX, STRING_CHAR_SPAN_MAX_INDEX,
    STRING_CHAR_SPAN_SHIFT,
};

impl Codegen<'_> {
    pub(super) fn emit_array_char_code_span(&mut self, node: NodeId) {
        let assigned = self.allocation.node(node);
        let array = Self::gp(assigned.inputs[0]);
        let index = Self::gp(assigned.inputs[1]);
        let bound = Self::gp(assigned.inputs[2]);
        let count = assigned.gp_temps[0];
        let span = Self::gp(assigned.result.expect("char code span"));
        let storage = JitArrayStorage::current();
        let scalar = self.ops.new_dynamic_label();
        let done = self.ops.new_dynamic_label();
        self.emit_cell_receiver(array, scalar);
        dynasm!(self.ops ; .arch aarch64
            ; lsr w16, W(index), STRING_CHAR_SPAN_MAX_INDEX.trailing_zeros()
            ; cbnz w16, =>scalar
            ; ldrb w16, [X(array)] ; cmp w16, u32::from(storage.type_tag) ; b.ne =>scalar
            ; ldrb w16, [X(array), storage.own_guard_byte]
            ; tbnz w16, storage.own_exotic_bit, =>scalar
            ; ldrb w16, [X(array), storage.numeric.kind_byte]
            ; cmp w16, u32::from(storage.packed_int32_kind) ; b.ne =>scalar
            ; ldr W(count), [X(array), storage.length_byte]
            ; cmp W(count), W(bound) ; csel W(count), W(count), W(bound), ls
            ; subs W(count), W(count), W(index) ; b.lo =>scalar
            ; cmp WSP(count), 1 ; b.ls =>scalar
            ; mov w16, STRING_CHAR_SPAN_MAX
            ; cmp W(count), w16 ; csel W(count), W(count), w16, ls);
        crate::arm64::emit_load_backedge_fuel_cell(
            &mut self.ops,
            &mut self.relocations,
            16,
            self.view.backedge_fuel_cell,
        );
        dynasm!(self.ops ; .arch aarch64
            ; ldr x17, [x16] ; cmp x17, X(count) ; b.lt =>scalar
            ; orr W(span), W(count), W(index), lsl STRING_CHAR_SPAN_SHIFT
            ; b =>done
            ; =>scalar ; mov W(span), 1
            ; =>done);
    }

    pub(super) fn emit_array_char_code_span_charge(&mut self, span: u8, scratch: u8) {
        crate::arm64::emit_load_backedge_fuel_cell(
            &mut self.ops,
            &mut self.relocations,
            16,
            self.view.backedge_fuel_cell,
        );
        dynasm!(self.ops ; .arch aarch64
            ; and WSP(scratch), W(span), STRING_CHAR_SPAN_MASK
            ; sub WSP(scratch), WSP(scratch), 1
            ; ldr x17, [x16] ; subs x17, x17, X(scratch)
            ; csel x17, x17, xzr, ge ; str x17, [x16]);
    }
}
