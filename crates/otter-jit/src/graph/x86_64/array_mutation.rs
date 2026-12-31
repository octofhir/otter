//! x86-64 dense splice and reuse of a private packed slice receiver.
//!
//! # Contents
//! - Prove the array, default species, free capacity and active prototype.
//! - Move dense words in overlap-safe order for a growing splice suffix
//!   or a private returned slice, sixteen words per full iteration.
//!
//! # Invariants
//! All refusals precede the first write. Only an idle marker permits raw
//! movement. Existing edges stay in the slab and enter its dirty interval.
//! Int32 insertions add no GC edges, and the cold call owns every refusal.
//!
//! # See also
//! - `crate::graph::array_mutation` proves the fixed deletion and insertion types.

use super::Codegen;
use crate::{
    Unsupported,
    artifact::relocation::RelocationTarget,
    entry,
    graph::{ir::NodeId, regalloc::Location},
    x86_64::values::emit_load_symbol_u64,
};
use dynasmrt::{DynasmApi, DynasmLabelApi, dynasm};
use otter_vm::{jit::JitArrayStorage, native_abi as abi, value::tag};

impl Codegen<'_> {
    /// Prove the original realm's writable, private element storage, and
    /// that neither the prototype chain nor the array species intercepts.
    fn emit_dense_mutation_guard(&mut self, receiver: u8, kind: u8, slow: dynasmrt::DynamicLabel) {
        let storage = JitArrayStorage::current();
        let species_cell = std::mem::offset_of!(abi::VmThread, array_species_cell) as i32;
        let realm_cell = std::mem::offset_of!(abi::VmThread, active_realm_cell) as i32;
        self.emit_cell_guard(receiver, slow);
        dynasm!(self.ops ; .arch x64
            ; cmp BYTE [Rq(receiver)], storage.type_tag as i8 ; jne =>slow
            ; cmp QWORD [Rq(receiver) + storage.exotic_byte as i32], 0 ; jne =>slow
            ; cmp WORD [Rq(receiver) + storage.numeric.kind_byte as i32], i16::from(kind) ; jne =>slow
            ; mov r11, [r15 + entry::THREAD_OFFSET as i32]
            ; mov r10, [r11 + species_cell] ; test r10, r10 ; jz =>slow
            ; cmp BYTE [r10], abi::ARRAY_DEFAULT_SPECIES as i8 ; jne =>slow
            ; mov r10, [r11 + realm_cell] ; cmp DWORD [r10], 0 ; jne =>slow
            ; mov r10, [r11 + entry::VM_THREAD_ARRAY_INDEX_PROTECTOR_CELL_OFFSET as i32]
            ; cmp BYTE [r10], 0 ; jne =>slow
            ; mov r10, [r11 + entry::VM_THREAD_MARKING_FLAG_CELL_OFFSET as i32]
            ; cmp BYTE [r10], 0 ; jne =>slow);
    }

    pub(super) fn emit_array_splice(
        &mut self,
        node: NodeId,
        delete: u8,
    ) -> Result<(), Unsupported> {
        let assigned = self.loc(node);
        let receiver = Self::gp(assigned.inputs[0]);
        let index = Self::gp(assigned.inputs[1]);
        let destination = Self::gp(assigned.result.expect("splice result"));
        let [base, length, start] = assigned.gp_temps[..3]
            .try_into()
            .expect("splice temporaries");
        let insert = (assigned.inputs.len() - 3) as i32;
        let delete = i32::from(delete);
        let growth = insert - delete;
        let storage = JitArrayStorage::current();
        let slow = self.ops.new_dynamic_label();
        let done = self.ops.new_dynamic_label();
        self.emit_dense_mutation_guard(receiver, storage.tagged_kind, slow);
        dynasm!(self.ops ; .arch x64
            ; mov r10, Rq(index) ; sar r10, 49 ; cmp r10, -1 ; jne =>slow
            ; mov Rd(start), Rd(index)
            ; mov Rd(length), [Rq(receiver) + storage.logical_length_byte as i32]
            ; cmp Rd(length), [Rq(receiver) + storage.length_byte as i32] ; jne =>slow
            ; mov r10d, Rd(length) ; sub r10d, delete ; jc =>slow
            ; cmp Rd(start), r10d ; ja =>slow);
        if growth != 0 {
            dynasm!(self.ops ; .arch x64
                ; cmp Rd(length), storage.max_dense_len as i32 - growth ; ja =>slow
                ; lea r11d, [Rq(length) + growth]
                ; cmp r11d, [Rq(receiver) + storage.capacity_byte as i32] ; ja =>slow);
        }
        crate::x86_64::fields::emit_dense_data(&mut self.ops, receiver, base);
        dynasm!(self.ops ; .arch x64
            ; lea r11, [Rq(base) + Rq(start) * 8]);
        for slot in 0..delete {
            dynasm!(self.ops ; .arch x64
                ; cmp QWORD [r11 + slot * 8], tag::VALUE_HOLE as i32 ; je =>slow);
        }
        if growth != 0 {
            let fp = assigned.fp_temps[0];
            let step_bytes = growth * 8;
            // A pair's source is complete before either overlapping store.
            // Visit the high pair before the low pair.
            macro_rules! shift_four {
                ($offset:expr) => {
                    dynasm!(self.ops ; .arch x64
                        ; movdqu xmm15, [r11 + $offset] ; movdqu Rx(fp), [r11 + $offset + 16]
                        ; movdqu [r11 + $offset + step_bytes], xmm15
                        ; movdqu [r11 + $offset + step_bytes + 16], Rx(fp));
                };
            }
            dynasm!(self.ops ; .arch x64
                ; mov r10d, Rd(length) ; sub r10d, Rd(start) ; sub r10d, delete
                ; lea r11, [Rq(base) + Rq(length) * 8]
                ; sub r10d, 16 ; jb >remainder_eight
                ; shift_sixteen: ; sub r11, 128);
            for offset in [96, 64, 32, 0] {
                shift_four!(offset);
            }
            dynasm!(self.ops ; .arch x64
                // Borrow ends the loop. The low four bits still name the tail.
                ; sub r10d, 16 ; jae <shift_sixteen
                ; remainder_eight: ; test r10b, 8 ; jz >remainder
                ; sub r11, 64);
            shift_four!(32);
            shift_four!(0);
            dynasm!(self.ops ; .arch x64
                ; remainder: ; test r10b, 4 ; jz >shift_pair
                ; sub r11, 32);
            shift_four!(0);
            dynasm!(self.ops ; .arch x64
                ; shift_pair: ; test r10b, 2 ; jz >shift_one
                ; sub r11, 16 ; movdqu xmm15, [r11] ; movdqu [r11 + step_bytes], xmm15
                ; shift_one: ; test r10b, 1 ; jz >moved
                ; sub r11, 8 ; movsd xmm15, [r11] ; movsd [r11 + step_bytes], xmm15
                ; moved:
                ; add Rd(length), growth
                ; mov r11d, Rd(length));
        } else {
            dynasm!(self.ops ; .arch x64 ; lea r11d, [Rq(start) + insert]);
        }
        dynasm!(self.ops ; .arch x64
            ; mov r10d, [Rq(base) + storage.slab_dirty_start_from_base]
            ; cmp Rd(start), r10d ; cmovb r10d, Rd(start)
            ; mov [Rq(base) + storage.slab_dirty_start_from_base], r10d
            ; mov r10d, [Rq(base) + storage.slab_dirty_end_from_base]
            ; cmp r11d, r10d ; cmova r10d, r11d
            ; mov [Rq(base) + storage.slab_dirty_end_from_base], r10d
            ; lea Rq(start), [Rq(base) + Rq(start) * 8]);
        for (slot, &arg) in assigned.inputs[3..].iter().enumerate() {
            self.emit_move(arg, Location::Gp(10));
            dynasm!(self.ops ; .arch x64 ; mov [Rq(start) + slot as i32 * 8], r10);
        }
        if growth != 0 {
            dynasm!(self.ops ; .arch x64
                ; mov [Rq(base) + storage.slab_length_from_base], Rd(length)
                ; mov [Rq(receiver) + storage.length_byte as i32], Rd(length)
                ; mov [Rq(receiver) + storage.logical_length_byte as i32], Rd(length));
        }
        self.load_immediate(destination, tag::VALUE_UNDEFINED);
        dynasm!(self.ops ; .arch x64 ; =>done);
        self.defer(move |codegen| {
            dynasm!(codegen.ops ; .arch x64 ; =>slow);
            codegen.emit_committed_span_call(
                node,
                abi::STUB_JIT_ARRAY_SPLICE_DISCARD,
                &assigned.inputs,
                destination,
            )?;
            dynasm!(codegen.ops ; .arch x64 ; jmp =>done);
            Ok(())
        });
        Ok(())
    }

    pub(super) fn emit_slice_fit(&mut self, node: NodeId, byte_pc: u32) {
        let assigned = self.loc(node);
        let receiver = Self::gp(assigned.inputs[0]);
        let index = Self::gp(assigned.inputs[1]);
        let owned = Self::gp(assigned.inputs[2]);
        let callee = Self::gp(assigned.inputs[3]);
        let result = Self::gp(assigned.result.expect("slice fit result"));
        let storage = JitArrayStorage::current();
        let miss = self.ops.new_dynamic_label();
        let done = self.ops.new_dynamic_label();
        dynasm!(self.ops ; .arch x64 ; test Rd(owned), Rd(owned) ; jz =>miss);
        let source = self.view_of(node);
        let cell = crate::graph::array_mutation::slice_cell(source, byte_pc)
            .expect("selected slice callable");
        let target = RelocationTarget::CalleeIdentityCell {
            function_id: source.code_block.id,
            call_pc: self.graph.node(node).pc,
        };
        emit_load_symbol_u64(&mut self.ops, &mut self.relocations, 11, cell, target);
        dynasm!(self.ops ; .arch x64 ; cmp Rq(callee), [r11] ; jne =>miss);
        self.emit_dense_mutation_guard(receiver, storage.packed_int32_kind, miss);
        dynasm!(self.ops ; .arch x64
            ; mov r10, Rq(index) ; sar r10, 49 ; cmp r10, -1 ; jne =>miss
            ; mov r10d, [Rq(receiver) + storage.logical_length_byte as i32]
            ; cmp r10d, [Rq(receiver) + storage.length_byte as i32] ; jne =>miss
            ; mov Rd(result), 1 ; jmp =>done
            ; =>miss ; xor Rd(result), Rd(result)
            ; =>done);
    }

    pub(super) fn emit_private_array_slice(&mut self, node: NodeId) {
        let assigned = self.loc(node);
        let (receiver, index) = (Self::gp(assigned.inputs[0]), Self::gp(assigned.inputs[1]));
        let destination = Self::gp(assigned.result.expect("private slice result"));
        let [base, length, from] = assigned.gp_temps[..3]
            .try_into()
            .expect("slice temporaries");
        let pair = assigned.fp_temps[0];
        let storage = JitArrayStorage::current();
        macro_rules! copy_four {
            ($offset:expr) => {
                dynasm!(self.ops ; .arch x64
                    ; movdqu xmm15, [r10 + $offset] ; movdqu Rx(pair), [r10 + $offset + 16]
                    ; movdqu [r11 + $offset], xmm15 ; movdqu [r11 + $offset + 16], Rx(pair));
            };
        }
        dynasm!(self.ops ; .arch x64
            ; mov Rd(length), [Rq(receiver) + storage.logical_length_byte as i32]
            ; mov Rd(from), Rd(index)
            ; test Rd(from), Rd(from) ; js >negative
            ; cmp Rd(from), Rd(length) ; cmova Rd(from), Rd(length) ; jmp >start
            ; negative:
            ; xor r10d, r10d ; add Rd(from), Rd(length) ; cmovs Rd(from), r10d
            ; start: ; test Rd(from), Rd(from) ; jz >done
            ; sub Rd(length), Rd(from));
        crate::x86_64::fields::emit_dense_data(&mut self.ops, receiver, base);
        dynasm!(self.ops ; .arch x64
            ; lea r10, [Rq(base) + Rq(from) * 8]
            ; mov r11, Rq(base)
            ; mov Rd(from), Rd(length)
            ; sub Rd(from), 16 ; jb >remainder_eight
            ; copy_sixteen:);
        for offset in [0, 32, 64, 96] {
            copy_four!(offset);
        }
        dynasm!(self.ops ; .arch x64
            ; add r10, 128 ; add r11, 128
            ; sub Rd(from), 16 ; jae <copy_sixteen
            ; remainder_eight: ; test Rb(from), 8 ; jz >remainder);
        copy_four!(0);
        copy_four!(32);
        dynasm!(self.ops ; .arch x64
            ; add r10, 64 ; add r11, 64
            ; remainder: ; test Rb(from), 4 ; jz >copy_pair);
        copy_four!(0);
        dynasm!(self.ops ; .arch x64
            ; add r10, 32 ; add r11, 32
            ; copy_pair: ; test Rb(from), 2 ; jz >copy_one
            ; movdqu xmm15, [r10] ; movdqu [r11], xmm15
            ; add r10, 16 ; add r11, 16
            ; copy_one: ; test Rb(from), 1 ; jz >publish
            ; movsd xmm15, [r10] ; movsd [r11], xmm15
            ; publish:
            ; mov [Rq(base) + storage.slab_length_from_base], Rd(length)
            ; mov [Rq(receiver) + storage.length_byte as i32], Rd(length)
            ; mov [Rq(receiver) + storage.logical_length_byte as i32], Rd(length)
            ; done: ; mov Rq(destination), Rq(receiver));
    }
}
