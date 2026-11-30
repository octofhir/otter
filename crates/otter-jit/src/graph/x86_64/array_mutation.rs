//! x86-64 dense splice and reuse of a private packed slice receiver.
//!
//! # Contents
//! - Prove the array, default species, free capacity and active prototype.
//! - Shift tagged suffixes backward and private numeric slices forward.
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
        let assigned = self.loc(node).clone();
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
        dynasm!(self.ops ; .arch x64
            ; mov Rq(base), [Rq(receiver) + storage.base_byte as i32]
            ; lea r11, [Rq(base) + Rq(start) * 8]);
        for slot in 0..delete {
            dynasm!(self.ops ; .arch x64
                ; cmp QWORD [r11 + slot * 8], tag::VALUE_HOLE as i32 ; je =>slow);
        }
        if growth != 0 {
            let fp = assigned.fp_temps[0];
            let step_bytes = growth * 8;
            dynasm!(self.ops ; .arch x64
                ; mov r10d, Rd(length) ; sub r10d, Rd(start) ; sub r10d, delete
                ; lea r11, [Rq(base) + Rq(length) * 8]
                ; cmp r10d, 4 ; jb >remainder
                ; move_four:
                ; sub r11, 32 ; movdqu xmm15, [r11] ; movdqu Rx(fp), [r11 + 16]
                ; movdqu [r11 + step_bytes], xmm15 ; movdqu [r11 + step_bytes + 16], Rx(fp)
                ; sub r10d, 4 ; cmp r10d, 4 ; jae <move_four
                ; remainder: ; test r10d, r10d ; jz >moved
                ; move_one:
                ; sub r11, 8 ; movsd xmm15, [r11] ; movsd [r11 + step_bytes], xmm15
                ; dec r10d ; jnz <move_one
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
        dynasm!(self.ops ; .arch x64
            ; mov Rd(length), [Rq(receiver) + storage.logical_length_byte as i32]
            ; mov Rd(from), Rd(index)
            ; test Rd(from), Rd(from) ; js >negative
            ; cmp Rd(from), Rd(length) ; cmova Rd(from), Rd(length) ; jmp >start
            ; negative:
            ; xor r10d, r10d ; add Rd(from), Rd(length) ; cmovs Rd(from), r10d
            ; start: ; test Rd(from), Rd(from) ; jz >done
            ; sub Rd(length), Rd(from)
            ; mov Rq(base), [Rq(receiver) + storage.base_byte as i32]
            ; lea r10, [Rq(base) + Rq(from) * 8]
            ; mov r11, Rq(base)
            ; mov Rd(from), Rd(length)
            ; cmp Rd(from), 4 ; jb >remainder
            ; copy_four:
            ; movdqu xmm15, [r10] ; movdqu Rx(pair), [r10 + 16]
            ; movdqu [r11], xmm15 ; movdqu [r11 + 16], Rx(pair)
            ; add r10, 32 ; add r11, 32
            ; sub Rd(from), 4 ; cmp Rd(from), 4 ; jae <copy_four
            ; remainder: ; test Rd(from), Rd(from) ; jz >publish
            ; copy_one:
            ; movsd xmm15, [r10] ; movsd [r11], xmm15
            ; add r10, 8 ; add r11, 8
            ; dec Rd(from) ; jnz <copy_one
            ; publish:
            ; mov [Rq(base) + storage.slab_length_from_base], Rd(length)
            ; mov [Rq(receiver) + storage.length_byte as i32], Rd(length)
            ; mov [Rq(receiver) + storage.logical_length_byte as i32], Rd(length)
            ; done: ; mov Rq(destination), Rq(receiver));
    }
}
