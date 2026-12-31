//! AArch64 dense splice and reuse of a private packed slice receiver.
//!
//! # Contents
//! - Check the current array layout, default species and prototype state.
//! - Move dense words in overlap-safe order for a growing splice suffix
//!   or a private returned slice, sixteen words per full iteration.
//!
//! # Invariants
//! Refusals precede every write. When marking is idle, moving existing
//! edges inside their slab only extends the dirty interval. Int32 insertions
//! add no GC edges. No pointer to the slab survives a collecting call.
//!
//! # See also
//! - `crate::graph::array_mutation` proves the fixed deletion and insertion types.

use super::{
    ARRAY_INDEX_PROTECTOR, Codegen, NodeId, THREAD_OFFSET, VALUE_HOLE, VALUE_UNDEFINED, abi,
    emit_load_symbol_u64,
};
use crate::arm64::array::emit_dense_base;
use crate::{
    Unsupported, artifact::relocation::RelocationTarget, entry::VM_THREAD_MARKING_FLAG_CELL_OFFSET,
    graph::regalloc::Location,
};
use dynasmrt::{DynasmApi, DynasmLabelApi, dynasm};
use otter_vm::jit::JitArrayStorage;

impl Codegen<'_> {
    /// Prove the original realm's writable, private element storage, and
    /// that neither the prototype chain nor the array species intercepts.
    fn emit_dense_mutation_guard(&mut self, receiver: u8, kind: u8, slow: dynasmrt::DynamicLabel) {
        let storage = JitArrayStorage::current();
        let species_cell = std::mem::offset_of!(abi::VmThread, array_species_cell) as u32;
        let realm_cell = std::mem::offset_of!(abi::VmThread, active_realm_cell) as u32;
        self.emit_cell_receiver(receiver, slow);
        dynasm!(self.ops ; .arch aarch64
            ; ldrb w16, [X(receiver)] ; cmp w16, u32::from(storage.type_tag) ; b.ne =>slow
            // The adjacent exotic and named-property handles must both be null.
            ; ldr x16, [X(receiver), storage.exotic_byte] ; cbnz x16, =>slow
            ; ldrh w16, [X(receiver), storage.numeric.kind_byte]
            ; cmp w16, u32::from(kind) ; b.ne =>slow
            ; ldr x17, [x20, THREAD_OFFSET]
            ; ldr x16, [x17, species_cell] ; cbz x16, =>slow
            ; ldrb w16, [x16] ; cmp w16, u32::from(abi::ARRAY_DEFAULT_SPECIES) ; b.ne =>slow
            ; ldr x16, [x17, realm_cell] ; ldr w16, [x16] ; cbnz w16, =>slow
            ; ldr x16, [x17, ARRAY_INDEX_PROTECTOR] ; ldrb w16, [x16] ; cbnz w16, =>slow
            ; ldr x16, [x17, VM_THREAD_MARKING_FLAG_CELL_OFFSET] ; ldrb w16, [x16] ; cbnz w16, =>slow);
    }

    pub(super) fn emit_array_splice(
        &mut self,
        node: NodeId,
        delete: u8,
    ) -> Result<(), Unsupported> {
        let assigned = self.allocation.node(node);
        let receiver = Self::gp(assigned.inputs[0]);
        let index = Self::gp(assigned.inputs[1]);
        let destination = Self::gp(assigned.result.expect("splice result"));
        let [base, length, start] = assigned.gp_temps[..3]
            .try_into()
            .expect("splice temporaries");
        let insert = (assigned.inputs.len() - 3) as u32;
        let delete = u32::from(delete);
        let growth = insert - delete;
        let storage = JitArrayStorage::current();
        let slow = self.ops.new_dynamic_label();
        let done = self.ops.new_dynamic_label();
        self.emit_dense_mutation_guard(receiver, storage.tagged_kind, slow);
        dynasm!(self.ops ; .arch aarch64
            ; asr x16, X(index), #49 ; cmn x16, #1 ; b.ne =>slow
            ; mov W(start), W(index)
            ; ldr W(length), [X(receiver), storage.logical_length_byte]
            ; ldr w16, [X(receiver), storage.length_byte] ; cmp w16, W(length) ; b.ne =>slow
            ; subs w16, WSP(length), delete ; b.lo =>slow
            ; cmp W(start), w16 ; b.hi =>slow);
        if growth != 0 {
            self.load_word32(16, storage.max_dense_len - growth);
            dynasm!(self.ops ; .arch aarch64
                ; cmp W(length), w16 ; b.hi =>slow
                ; add w17, WSP(length), growth
                ; ldr w16, [X(receiver), storage.capacity_byte]
                ; cmp w17, w16 ; b.hi =>slow);
        }
        emit_dense_base(&mut self.ops, receiver, base);
        dynasm!(self.ops ; .arch aarch64
            ; add x17, X(base), X(start), lsl #3);
        for slot in 0..delete {
            dynasm!(self.ops ; .arch aarch64
                ; ldr x16, [x17, slot * 8] ; cmp x16, VALUE_HOLE as u32 ; b.eq =>slow);
        }
        if growth != 0 {
            let fp = assigned.fp_temps[0];
            let step_bytes = (growth * 8) as i32;
            // Each pair loads its complete source before an overlapping
            // store. Emit the highest four words first in every block.
            macro_rules! shift_four {
                () => {{
                    dynasm!(self.ops ; .arch aarch64 ; ldp q31, Q(fp), [x17, #-32]!);
                    if growth == 1 {
                        // Pair stores cannot encode an eight-byte displacement.
                        dynasm!(self.ops ; .arch aarch64
                            ; stur q31, [x17, #8] ; stur Q(fp), [x17, #24]);
                    } else {
                        dynasm!(self.ops ; .arch aarch64 ; stp q31, Q(fp), [x17, #16]);
                    }
                }};
            }
            dynasm!(self.ops ; .arch aarch64
                ; sub w16, W(length), W(start) ; sub w16, w16, delete
                ; add x17, X(base), X(length), lsl #3
                ; subs w16, w16, #16 ; b.lo >remainder_eight
                ; shift_sixteen:);
            shift_four!();
            shift_four!();
            shift_four!();
            shift_four!();
            dynasm!(self.ops ; .arch aarch64
                // Borrow ends the loop. The low four bits still name the tail.
                ; subs w16, w16, #16 ; b.hs <shift_sixteen
                ; remainder_eight: ; tbz w16, #3, >remainder);
            shift_four!();
            shift_four!();
            dynasm!(self.ops ; .arch aarch64
                ; remainder: ; tbz w16, #2, >shift_pair);
            shift_four!();
            dynasm!(self.ops ; .arch aarch64
                ; shift_pair: ; tbz w16, #1, >shift_one
                ; ldr q31, [x17, #-16]! ; stur q31, [x17, step_bytes]
                ; shift_one: ; tbz w16, #0, >moved
                ; ldr d31, [x17, #-8]! ; stur d31, [x17, step_bytes]
                ; moved:
                ; add WSP(length), WSP(length), growth
                ; mov w17, W(length));
        } else {
            dynasm!(self.ops ; .arch aarch64 ; add w17, WSP(start), insert);
        }
        dynasm!(self.ops ; .arch aarch64
            ; ldur w16, [X(base), storage.slab_dirty_start_from_base]
            ; cmp W(start), w16 ; csel w16, W(start), w16, lo
            ; stur w16, [X(base), storage.slab_dirty_start_from_base]
            ; ldur w16, [X(base), storage.slab_dirty_end_from_base]
            ; cmp w17, w16 ; csel w16, w17, w16, hi
            ; stur w16, [X(base), storage.slab_dirty_end_from_base]
            ; add X(start), X(base), X(start), lsl #3);
        for (slot, &arg) in assigned.inputs[3..].iter().enumerate() {
            self.emit_move(arg, Location::Gp(16));
            dynasm!(self.ops ; .arch aarch64 ; str x16, [X(start), slot as u32 * 8]);
        }
        if growth != 0 {
            dynasm!(self.ops ; .arch aarch64
                ; stur W(length), [X(base), storage.slab_length_from_base]
                ; str W(length), [X(receiver), storage.length_byte]
                ; str W(length), [X(receiver), storage.logical_length_byte]);
        }
        self.load_immediate(destination, VALUE_UNDEFINED);
        dynasm!(self.ops ; .arch aarch64 ; =>done);
        self.defer(move |codegen| {
            dynasm!(codegen.ops ; .arch aarch64 ; =>slow);
            codegen.emit_committed_span_call(
                node,
                abi::STUB_JIT_ARRAY_SPLICE_DISCARD,
                &assigned.inputs,
                destination,
            )?;
            dynasm!(codegen.ops ; .arch aarch64 ; b =>done);
            Ok(())
        });
        Ok(())
    }

    pub(super) fn emit_slice_fit(&mut self, node: NodeId, byte_pc: u32) {
        let assigned = self.allocation.node(node);
        let receiver = Self::gp(assigned.inputs[0]);
        let index = Self::gp(assigned.inputs[1]);
        let owned = Self::gp(assigned.inputs[2]);
        let callee = Self::gp(assigned.inputs[3]);
        let result = Self::gp(assigned.result.expect("slice fit result"));
        let storage = JitArrayStorage::current();
        let miss = self.ops.new_dynamic_label();
        let done = self.ops.new_dynamic_label();
        dynasm!(self.ops ; .arch aarch64 ; cbz W(owned), =>miss);
        let source = self.view_of(node);
        let cell = crate::graph::array_mutation::slice_cell(source, byte_pc)
            .expect("selected slice callable");
        let target = RelocationTarget::CalleeIdentityCell {
            function_id: source.code_block.id,
            call_pc: self.graph.node(node).pc,
        };
        emit_load_symbol_u64(&mut self.ops, &mut self.relocations, 16, cell, target);
        dynasm!(self.ops ; .arch aarch64 ; ldr x16, [x16] ; cmp X(callee), x16 ; b.ne =>miss);
        self.emit_dense_mutation_guard(receiver, storage.packed_int32_kind, miss);
        dynasm!(self.ops ; .arch aarch64
            ; asr x16, X(index), #49 ; cmn x16, #1 ; b.ne =>miss
            ; ldr w16, [X(receiver), storage.logical_length_byte]
            ; ldr w17, [X(receiver), storage.length_byte] ; cmp w16, w17 ; b.ne =>miss
            ; mov W(result), #1 ; b =>done
            ; =>miss ; mov W(result), wzr
            ; =>done);
    }

    pub(super) fn emit_private_array_slice(&mut self, node: NodeId) {
        let assigned = self.allocation.node(node);
        let (receiver, index) = (Self::gp(assigned.inputs[0]), Self::gp(assigned.inputs[1]));
        let destination = Self::gp(assigned.result.expect("private slice result"));
        let [base, length, from] = assigned.gp_temps[..3]
            .try_into()
            .expect("slice temporaries");
        let pair = assigned.fp_temps[0];
        let storage = JitArrayStorage::current();
        dynasm!(self.ops ; .arch aarch64
            ; ldr W(length), [X(receiver), storage.logical_length_byte]
            ; mov W(from), W(index)
            ; tbnz W(from), #31, >negative
            ; cmp W(from), W(length) ; csel W(from), W(from), W(length), ls ; b >start
            ; negative:
            ; adds W(from), W(length), W(from) ; csel W(from), W(from), wzr, ge
            ; start: ; cbz W(from), >done
            ; sub W(length), W(length), W(from)
        );
        emit_dense_base(&mut self.ops, receiver, base);
        dynasm!(self.ops ; .arch aarch64
            ; add x16, X(base), X(from), lsl #3
            ; mov x17, X(base)
            ; mov W(from), W(length)
            ; subs W(from), WSP(from), #16 ; b.lo >remainder_eight
            ; copy_sixteen:
            ; ldp q31, Q(pair), [x16], #32 ; stp q31, Q(pair), [x17], #32
            ; ldp q31, Q(pair), [x16], #32 ; stp q31, Q(pair), [x17], #32
            ; ldp q31, Q(pair), [x16], #32 ; stp q31, Q(pair), [x17], #32
            ; ldp q31, Q(pair), [x16], #32 ; stp q31, Q(pair), [x17], #32
            ; subs W(from), WSP(from), #16 ; b.hs <copy_sixteen
            ; remainder_eight: ; tbz W(from), #3, >remainder
            ; ldp q31, Q(pair), [x16], #32 ; stp q31, Q(pair), [x17], #32
            ; ldp q31, Q(pair), [x16], #32 ; stp q31, Q(pair), [x17], #32
            ; remainder: ; tbz W(from), #2, >copy_pair
            ; ldp q31, Q(pair), [x16], #32 ; stp q31, Q(pair), [x17], #32
            ; copy_pair: ; tbz W(from), #1, >copy_one
            ; ldr q31, [x16], #16 ; str q31, [x17], #16
            ; copy_one: ; tbz W(from), #0, >publish
            ; ldr d31, [x16], #8 ; str d31, [x17], #8
            ; publish:
            ; stur W(length), [X(base), storage.slab_length_from_base]
            ; str W(length), [X(receiver), storage.length_byte]
            ; str W(length), [X(receiver), storage.logical_length_byte]
            ; done: ; mov X(destination), X(receiver));
    }
}
