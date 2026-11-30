//! x86-64 guards and poll accounting for batch char-code concatenation.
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
        self.emit_cell_guard(array, scalar);
        dynasm!(self.ops ; .arch x64
            ; cmp Rd(index), STRING_CHAR_SPAN_MAX_INDEX as i32 ; jae =>scalar
            ; cmp BYTE [Rq(array)], storage.type_tag as i8 ; jne =>scalar
            ; test BYTE [Rq(array) + storage.own_guard_byte as i32], (1 << storage.own_exotic_bit) as i8 ; jnz =>scalar
            ; cmp BYTE [Rq(array) + storage.numeric.kind_byte as i32], storage.packed_int32_kind as i8 ; jne =>scalar
            ; mov Rd(count), [Rq(array) + storage.length_byte as i32]
            ; cmp Rd(count), Rd(bound) ; cmova Rd(count), Rd(bound)
            ; sub Rd(count), Rd(index) ; jb =>scalar
            ; cmp Rd(count), 1 ; jbe =>scalar
            ; mov r11d, STRING_CHAR_SPAN_MAX as i32
            ; cmp Rd(count), r11d ; cmova Rd(count), r11d);
        crate::x86_64::values::emit_load_backedge_fuel_cell(
            &mut self.ops,
            &mut self.relocations,
            10,
            self.view.backedge_fuel_cell,
        );
        dynasm!(self.ops ; .arch x64
            ; cmp [r10], Rq(count) ; jl =>scalar
            ; mov r11d, Rd(index) ; shl r11d, STRING_CHAR_SPAN_SHIFT as i8
            ; or r11d, Rd(count) ; mov Rd(span), r11d ; jmp =>done
            ; =>scalar ; mov Rd(span), 1
            ; =>done);
    }

    pub(super) fn emit_array_char_code_span_charge(&mut self, span: u8, scratch: u8) {
        crate::x86_64::values::emit_load_backedge_fuel_cell(
            &mut self.ops,
            &mut self.relocations,
            10,
            self.view.backedge_fuel_cell,
        );
        dynasm!(self.ops ; .arch x64
            ; mov Rd(scratch), Rd(span) ; and Rd(scratch), STRING_CHAR_SPAN_MASK as i32
            ; sub Rd(scratch), 1
            ; mov r11, [r10]
            ; sub r11, Rq(scratch)
            ; mov Rd(scratch), 0
            ; cmovs r11, Rq(scratch)
            ; mov [r10], r11);
    }
}
