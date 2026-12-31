//! x86-64 inline `Array.prototype.push` and `pop` with a proved builtin identity.
//!
//! # Contents
//! - `Codegen::emit_array_push_many` publishes a complete tagged argument span.
//! - `Codegen::emit_array_append_code_units` appends Latin-1 or UTF-16 spans.
//! - [`Codegen::emit_array_method`] appends to tagged storage, growing it
//!   when full, or a Number to packed numeric storage with spare capacity,
//!   or removes a present tagged or packed numeric last element; any other
//!   dense state goes through the VM's allocating push or its pop leaf.
//!
//! # Invariants
//! - Growing storage and the VM's push are deferred code: the body holds
//!   only the append into spare capacity.
//! - A method call proves the builtin on the pinned `%Array.prototype%`
//!   before any effect. An append with a checked loaded callable proves the
//!   receiver's ordinary indexed state here. A failed proof or an invalid
//!   array-index protector leaves through the eager deopt.
//! - The inline paths cover an Array whose dense prefix is its whole length:
//!   an append to tagged storage, which grows full or absent storage into a
//!   nursery slab while no marking runs, an append of a Number to packed
//!   numeric storage with spare capacity, and the removal of a present tagged
//!   or packed numeric last element. Any other dense state completes in the
//!   VM's allocating push or its pop leaf, neither of which runs JavaScript;
//!   a state those refuse leaves through the eager deopt before any effect.
//!   Neither node therefore writes more than element storage and lengths.
//! - Grown storage is young, so its copied words owe no barrier; the Array
//!   takes the barrier for the slab it now holds.
//! - The appended value takes the element write barrier before the lengths
//!   publish it if the value can hold a GC edge. String code units are immediate
//!   Int32 values. A removed slot is cleared to `undefined`.
//! - A string span charges its backedges and publishes the live prefix
//!   together after the last write. The collecting path uses one rooted reservation.
//! - The Array's dense length, its slab's length and its `length` move
//!   together, as the VM's own append and truncation do.
//! - Storage shared with a literal boilerplate reports no capacity, so an
//!   append reserves at least `length + 1` words before copying the full
//!   prefix into private storage and clearing the shared mark; a
//!   removal from it completes in the builtin, which copies it out.
//!
//! # See also
//! - `crate::graph::arm64::array_method` for the same operations on AArch64.
//! - `otter_vm::jit::JitArrayStorage` for the words read and written.

use dynasmrt::{DynamicLabel, DynasmApi, DynasmLabelApi, dynasm};
use otter_vm::jit::{JitArrayStorage, JitGuardedReceiver, JitMethodHolder};
use otter_vm::value::tag;

use super::Codegen;
use super::scalar::conversions::emit_tagged_number_to_float;
use crate::allocation::LabRegisters;
use crate::x86_64::allocation::emit_grow_tagged_slab;
use crate::{
    Unsupported,
    graph::{
        call::IntrinsicMethod,
        ir::{DeoptReason, Kind, NodeId},
        regalloc::Location,
    },
};

impl Codegen<'_> {
    /// One lowering for a private indexed writer and a guarded push loop.
    fn emit_array_append_code_units(
        &mut self,
        node: NodeId,
        indexed: bool,
    ) -> Result<(), Unsupported> {
        use otter_vm::jit::{
            STRING_CHAR_SPAN_MAX, STRING_CHAR_SPAN_MAX_INDEX, STRING_CHAR_SPAN_SHIFT,
        };
        use otter_vm::native_abi::STUB_ARRAY_APPEND_CODE_UNITS;

        let assigned = self.loc(node);
        let [array, first, index, bound, source] =
            std::array::from_fn(|i| Self::gp(assigned.inputs[i]));
        let [length, base, count] = assigned.gp_temps[..3].try_into().expect("span temporaries");
        let [pair, mask, zero] = assigned.fp_temps[..3].try_into().expect("span vectors");
        let result = Self::gp(assigned.result.expect("span step"));
        let storage = JitArrayStorage::current();
        let string = self.view.string_layout;
        let exit = self.eager_exit(node, DeoptReason::WrongShape);
        let slow = self.ops.new_dynamic_label();
        let single = self.ops.new_dynamic_label();
        let wide = self.ops.new_dynamic_label();
        let publish = self.ops.new_dynamic_label();
        let done = self.ops.new_dynamic_label();
        if indexed {
            dynasm!(self.ops ; .arch x64 ; mov Rd(length), Rd(index));
        } else {
            self.emit_cell_guard(array, exit);
            dynasm!(self.ops ; .arch x64
                ; cmp BYTE [Rq(array)], storage.type_tag as i8 ; jne =>exit
                ; cmp DWORD [Rq(array) + storage.exotic_byte as i32], 0 ; jne =>exit
                ; mov Rd(length), [Rq(array) + storage.length_byte as i32]
                ; cmp Rd(length), [Rq(array) + storage.logical_length_byte as i32] ; jne =>exit);
            if !self.view.array_index_push_protected {
                dynasm!(self.ops ; .arch x64
                    ; mov r10, [r15 + crate::entry::THREAD_OFFSET as i32]
                    ; mov r10, [r10 + crate::entry::VM_THREAD_ARRAY_INDEX_PROTECTOR_CELL_OFFSET as i32]
                    ; cmp BYTE [r10], 0 ; jne =>exit);
            }
        }
        dynasm!(self.ops ; .arch x64
            ; mov Rd(count), [Rq(source) + string.string_len_byte as i32]
            ; cmp Rd(count), Rd(bound) ; cmova Rd(count), Rd(bound)
            ; sub Rd(count), Rd(index) ; jbe =>exit
            ; mov r10d, STRING_CHAR_SPAN_MAX as i32
            ; cmp Rd(count), r10d ; cmova Rd(count), r10d
            ; lea r11d, [Rq(length) + Rq(count)]
            ; cmp r11d, [Rq(array) + storage.capacity_byte as i32] ; ja =>slow);
        if !indexed {
            dynasm!(self.ops ; .arch x64
                ; xor r11d, r11d
                ; cmp BYTE [Rq(array) + storage.numeric.kind_byte as i32], storage.packed_int32_kind as i8
                ; je >kind_ready
                ; cmp BYTE [Rq(array) + storage.numeric.kind_byte as i32], storage.tagged_kind as i8
                ; jne =>slow);
            self.load_immediate(11, tag::NUMBER_TAG);
            dynasm!(self.ops ; .arch x64
                ; kind_ready:
                ; movq Rx(mask), r11 ; punpcklqdq Rx(mask), Rx(mask));
        }
        dynasm!(self.ops ; .arch x64
            ; cmp Rd(count), 1 ; je =>single
            ; movzx Rd(base), BYTE [Rq(source) + string.string_repr_byte as i32]
            ; cmp Rd(base), i32::from(string.seq_latin1_tag) ; je >flat
            ; cmp Rd(base), i32::from(string.seq_flat_tag) ; jne =>slow
            ; flat:);
        crate::x86_64::values::emit_load_backedge_fuel_cell(
            &mut self.ops,
            &mut self.relocations,
            10,
            self.view.backedge_fuel_cell,
        );
        dynasm!(self.ops ; .arch x64
            ; mov r11, [r10] ; sub r11, Rq(count) ; js =>single
            ; add r11, 1 ; mov [r10], r11
            ; mov r10d, Rd(base));
        crate::x86_64::fields::emit_dense_data(&mut self.ops, array, base);
        dynasm!(self.ops ; .arch x64
            ; cmp r10d, i32::from(string.seq_flat_tag)
            ; mov r10d, Rd(index)
            ; lea Rq(base), [Rq(base) + Rq(length) * 8]
            ; mov Rd(length), Rd(count)
            ; pxor Rx(zero), Rx(zero)
            ; je =>wide
            ; lea r10, [Rq(source) + r10 + string.tail_byte as i32]);
        self.emit_store_code_unit_span(base, length, [pair, mask, zero], indexed, false);
        dynasm!(self.ops ; .arch x64
            ; jmp >copied
            ; =>wide
            ; lea r10, [Rq(source) + r10 * 2 + string.tail_byte as i32]);
        self.emit_store_code_unit_span(base, length, [pair, mask, zero], indexed, true);
        dynasm!(self.ops ; .arch x64
            ; copied:
            ; mov Rd(length), [Rq(array) + storage.length_byte as i32]);
        crate::x86_64::fields::emit_dense_data(&mut self.ops, array, base);
        dynasm!(self.ops ; .arch x64 ; jmp =>publish
            ; =>single
            ; mov Rd(count), 1);
        crate::x86_64::fields::emit_dense_data(&mut self.ops, array, base);
        dynasm!(self.ops ; .arch x64
            ; mov r11d, Rd(first));
        if !indexed {
            dynasm!(self.ops ; .arch x64 ; movq r10, Rx(mask) ; or r11, r10);
        }
        dynasm!(self.ops ; .arch x64
            ; mov [Rq(base) + Rq(length) * 8], r11
            ; =>publish
            ; add Rd(length), Rd(count)
            ; mov [Rq(base) + storage.slab_length_from_base], Rd(length)
            ; mov [Rq(array) + storage.length_byte as i32], Rd(length)
            ; mov [Rq(array) + storage.logical_length_byte as i32], Rd(length)
            ; mov Rd(result), Rd(count)
            ; =>done);
        self.defer(move |codegen| {
            use crate::allocation::AllocationValue::Register;

            dynasm!(codegen.ops ; .arch x64
                ; =>slow
                ; mov r10d, Rd(index) ; shr r10d, (STRING_CHAR_SPAN_MAX_INDEX.trailing_zeros()) as i8
                ; jnz =>exit);
            crate::x86_64::values::emit_load_backedge_fuel_cell(
                &mut codegen.ops,
                &mut codegen.relocations,
                10,
                codegen.view.backedge_fuel_cell,
            );
            dynasm!(codegen.ops ; .arch x64
                ; cmp [r10], Rq(count)
                ; mov r11d, 1 ; cmovl Rd(count), r11d
                ; mov r11d, Rd(index) ; shl r11d, STRING_CHAR_SPAN_SHIFT as i8
                ; or Rd(count), r11d);
            crate::x86_64::values::emit_box_int32(&mut codegen.ops, count, count, 10);
            codegen.emit_probe_allocation(
                node,
                STUB_ARRAY_APPEND_CODE_UNITS,
                [Register(array), Register(source), Register(count)],
                Some(result),
            )?;
            crate::x86_64::values::emit_load_backedge_fuel_cell(
                &mut codegen.ops,
                &mut codegen.relocations,
                10,
                codegen.view.backedge_fuel_cell,
            );
            dynasm!(codegen.ops ; .arch x64
                ; mov Rd(result), Rd(result)
                ; mov r11, [r10] ; sub r11, Rq(result)
                ; add r11, 1 ; mov [r10], r11
                ; jmp =>done);
            Ok(())
        });
        Ok(())
    }

    /// SSE2 widening to four eight-byte slab words without overreading.
    fn emit_store_code_unit_span(
        &mut self,
        destination: u8,
        remaining: u8,
        [pair, mask, zero]: [u8; 3],
        raw: bool,
        wide: bool,
    ) {
        let source_step = if wide { 8 } else { 4 };
        dynasm!(self.ops ; .arch x64 ; cmp Rd(remaining), 4 ; jb >tail ; vector:);
        if wide {
            dynasm!(self.ops ; .arch x64 ; movq xmm15, [r10]);
        } else {
            dynasm!(self.ops ; .arch x64 ; movd xmm15, [r10] ; punpcklbw xmm15, Rx(zero));
        }
        dynasm!(self.ops ; .arch x64
            ; punpcklwd xmm15, Rx(zero)
            ; movdqa Rx(pair), xmm15
            ; punpckldq xmm15, Rx(zero)
            ; punpckhdq Rx(pair), Rx(zero));
        if !raw {
            dynasm!(self.ops ; .arch x64 ; por xmm15, Rx(mask) ; por Rx(pair), Rx(mask));
        }
        dynasm!(self.ops ; .arch x64
            ; movdqu [Rq(destination)], xmm15 ; movdqu [Rq(destination) + 16], Rx(pair)
            ; add r10, source_step ; add Rq(destination), 32
            ; sub Rd(remaining), 4 ; cmp Rd(remaining), 4 ; jae <vector
            ; tail:
            ; test Rd(remaining), Rd(remaining) ; jz >finish
            ; scalar:);
        if wide {
            dynasm!(self.ops ; .arch x64 ; movzx r11d, WORD [r10] ; add r10, 2);
        } else {
            dynasm!(self.ops ; .arch x64 ; movzx r11d, BYTE [r10] ; add r10, 1);
        }
        if raw {
            dynasm!(self.ops ; .arch x64 ; mov [Rq(destination)], r11);
        } else {
            dynasm!(self.ops ; .arch x64
                ; movq xmm15, r11 ; por xmm15, Rx(mask) ; movq [Rq(destination)], xmm15);
        }
        dynasm!(self.ops ; .arch x64
            ; add Rq(destination), 8
            ; sub Rd(remaining), 1 ; jnz <scalar
            ; finish:);
    }

    fn emit_array_push_many(&mut self, node: NodeId, byte_pc: u32) -> Result<(), Unsupported> {
        let assigned = self.allocation.node(node);
        let receiver = Self::gp(assigned.inputs[0]);
        let destination = Self::gp(assigned.result.expect("array push result"));
        let [length, base, new_len] = assigned.gp_temps[..3].try_into().expect("push temporaries");
        let count = (assigned.inputs.len() - 1) as u32;
        let storage = JitArrayStorage::current();
        let barrier = otter_vm::jit::JitGcBarrierLayout::current();
        let exit = self.eager_exit(node, DeoptReason::WrongShape);
        let slow = self.ops.new_dynamic_label();
        let fit = self.ops.new_dynamic_label();
        let done = self.ops.new_dynamic_label();
        self.emit_array_method_guard(node, byte_pc, receiver, base, exit)?;
        dynasm!(self.ops ; .arch x64
            ; mov Rd(length), [Rq(receiver) + storage.logical_length_byte as i32]
            ; cmp Rd(length), (storage.max_dense_len - count) as i32 ; ja =>exit
            ; cmp Rd(length), [Rq(receiver) + storage.length_byte as i32] ; jne =>exit
            ; mov r10, [r15 + crate::entry::THREAD_OFFSET as i32]
            ; mov r11, [r10 + crate::entry::VM_THREAD_ARRAY_INDEX_PROTECTOR_CELL_OFFSET as i32]
            ; cmp BYTE [r11], 0 ; jne =>exit
            ; cmp BYTE [Rq(receiver) + storage.numeric.kind_byte as i32], storage.tagged_kind as i8
            ; jne =>slow
            ; lea Rd(new_len), [Rq(length) + count as i32]
            ; cmp Rd(new_len), [Rq(receiver) + storage.capacity_byte as i32] ; ja =>slow);
        crate::x86_64::fields::emit_dense_data(&mut self.ops, receiver, base);
        dynasm!(self.ops ; .arch x64
            ; mov r11, [r10 + crate::entry::VM_THREAD_MARKING_FLAG_CELL_OFFSET as i32]
            ; cmp BYTE [r11], 0 ; jne =>slow
            ; test BYTE [Rq(base) + storage.slab_header_from_base + barrier.header_flags_byte as i32],
                (barrier.young_flag | barrier.remembered_flag) as i8 ; jnz =>fit
        );
        self.load_immediate(11, tag::NOT_CELL_MASK);
        for &value in &assigned.inputs[1..] {
            let next = self.ops.new_dynamic_label();
            self.emit_move(value, Location::Gp(10));
            dynasm!(self.ops ; .arch x64
                ; test r10, r11 ; jnz =>next
                ; test r10, r10 ; jz =>next
                ; test BYTE [r10 + barrier.header_flags_byte as i32], barrier.young_flag as i8
                ; jnz =>slow
                ; =>next);
        }
        dynasm!(self.ops ; .arch x64 ; =>fit
            ; mov r10d, [Rq(base) + storage.slab_dirty_start_from_base]
            ; cmp Rd(length), r10d ; cmovb r10d, Rd(length)
            ; mov [Rq(base) + storage.slab_dirty_start_from_base], r10d
            ; mov r10d, [Rq(base) + storage.slab_dirty_end_from_base]
            ; cmp Rd(new_len), r10d ; cmova r10d, Rd(new_len)
            ; mov [Rq(base) + storage.slab_dirty_end_from_base], r10d
            ; lea Rq(length), [Rq(base) + Rq(length) * 8]);
        for (index, &value) in assigned.inputs[1..].iter().enumerate() {
            self.emit_move(value, Location::Gp(10));
            dynasm!(self.ops ; .arch x64 ; mov [Rq(length) + index as i32 * 8], r10);
        }
        dynasm!(self.ops ; .arch x64
            ; mov [Rq(base) + storage.slab_length_from_base], Rd(new_len)
            ; mov [Rq(receiver) + storage.length_byte as i32], Rd(new_len)
            ; mov [Rq(receiver) + storage.logical_length_byte as i32], Rd(new_len));
        crate::x86_64::values::emit_box_int32(&mut self.ops, new_len, destination, 11);
        dynasm!(self.ops ; .arch x64 ; =>done);
        self.defer(move |codegen| {
            dynasm!(codegen.ops ; .arch x64 ; =>slow);
            codegen.emit_committed_span_call(
                node,
                otter_vm::native_abi::STUB_JIT_ARRAY_PUSH_MANY,
                &assigned.inputs,
                destination,
            )?;
            dynasm!(codegen.ops ; .arch x64 ; jmp =>done);
            Ok(())
        });
        Ok(())
    }

    pub(super) fn emit_array_method(&mut self, node: NodeId) -> Result<bool, Unsupported> {
        let (method, push) = match self.graph.node(node).kind {
            Kind::ArrayPush(method) => (method, true),
            Kind::ArrayAppendCodeUnits { indexed } => {
                self.emit_array_append_code_units(node, indexed)?;
                return Ok(true);
            }
            Kind::ArrayPushMany(byte_pc) => {
                self.emit_array_push_many(node, byte_pc)?;
                return Ok(true);
            }
            Kind::ArrayPop(byte_pc) => (Some(byte_pc), false),
            _ => return Ok(false),
        };
        let assigned = self.allocation.node(node);
        let receiver = Self::gp(assigned.inputs[0]);
        let destination = Self::gp(assigned.result.expect("an array method result"));
        let [length, base, temp] = [
            assigned.gp_temps[0],
            assigned.gp_temps[1],
            assigned.gp_temps[2],
        ];
        let storage = JitArrayStorage::current();
        let exit = self.eager_exit(node, DeoptReason::WrongShape);
        if let Some(byte_pc) = method {
            self.emit_array_method_guard(node, byte_pc, receiver, temp, exit)?;
        } else {
            self.emit_cell_guard(receiver, exit);
            dynasm!(self.ops ; .arch x64
                ; cmp BYTE [Rq(receiver)], storage.type_tag as i8 ; jne =>exit
                ; cmp DWORD [Rq(receiver) + storage.exotic_byte as i32], 0 ; jne =>exit);
        }
        let runtime = self.ops.new_dynamic_label();
        let done = self.ops.new_dynamic_label();
        if push {
            let value = Self::gp(assigned.inputs[1]);
            let input = self.graph.node(node).inputs[1];
            let immediate = crate::graph::write_barriers::is_immediate(self.graph, input);
            let exact_int32 = crate::graph::write_barriers::is_boxed_int32(self.graph, input);
            let grow = self.ops.new_dynamic_label();
            let appended = self.ops.new_dynamic_label();
            if !self.view.array_index_push_protected {
                dynasm!(self.ops ; .arch x64
                    ; mov r10, [r15 + crate::entry::THREAD_OFFSET as i32]
                    ; mov r10, [r10 + crate::entry::VM_THREAD_ARRAY_INDEX_PROTECTOR_CELL_OFFSET as i32]
                    ; cmp BYTE [r10], 0 ; jne =>exit);
            }
            let numeric = self.ops.new_dynamic_label();
            // Absent storage reads the empty kind, zero capacity and an empty
            // prefix, so its first append grows it.
            self.emit_whole_prefix(storage, receiver, length, true, numeric);
            dynasm!(self.ops ; .arch x64
                ; mov r11d, [Rq(receiver) + storage.capacity_byte as i32]
                ; cmp Rd(length), r11d ; jae =>grow);
            crate::x86_64::fields::emit_dense_data(&mut self.ops, receiver, base);
            dynasm!(self.ops ; .arch x64
                ; mov [Rq(base) + Rq(length) * 8], Rq(value));
            if !immediate {
                self.emit_element_write_barrier(
                    node,
                    base,
                    length,
                    value,
                    &[receiver, length, base],
                );
            }
            dynasm!(self.ops ; .arch x64
                ; lea r10d, [Rq(length) + 1]
                ; mov [Rq(receiver) + storage.length_byte as i32], r10d
                ; mov [Rq(base) + storage.slab_length_from_base], r10d
                ; mov [Rq(receiver) + storage.logical_length_byte as i32], r10d
                ; =>appended
                ; lea r10d, [Rq(length) + 1]);
            crate::x86_64::values::emit_box_int32(&mut self.ops, 10, destination, 11);
            let regs = LabRegisters {
                buffer: assigned.gp_temps[3],
                candidate: temp,
                end: assigned.gp_temps[4],
                scratch: assigned.gp_temps[5],
                size: base,
            };
            // Growing storage and the VM's push are the cold side of an
            // append.
            self.defer(move |codegen| {
                // Both packed numeric kinds publish the new element by extending
                // the prefix. Widening and growing go through the common leaf.
                dynasm!(codegen.ops ; .arch x64 ; =>numeric);
                codegen.emit_numeric_prefix(storage, receiver, length, temp, runtime);
                dynasm!(codegen.ops ; .arch x64
                    ; cmp BYTE [Rq(receiver) + storage.own_guard_byte as i32], 0 ; jne =>runtime
                    ; cmp Rd(length), DWORD [Rq(receiver) + storage.capacity_byte as i32]
                    ; jae =>runtime);
                crate::x86_64::fields::emit_dense_data(&mut codegen.ops, receiver, base);
                dynasm!(codegen.ops ; .arch x64
                    ; cmp Rd(temp), i32::from(storage.packed_int32_kind) ; je >integer);
                if exact_int32 {
                    dynasm!(codegen.ops ; .arch x64 ; cvtsi2sd xmm15, Rd(value));
                } else {
                    emit_tagged_number_to_float(&mut codegen.ops, value, 15, runtime);
                }
                dynasm!(codegen.ops ; .arch x64
                    ; movsd [Rq(base) + Rq(length) * 8], xmm15 ; jmp >publish
                    ; integer:);
                if !exact_int32 {
                    dynasm!(codegen.ops ; .arch x64
                        ; mov r11, Rq(value) ; sar r11, 49 ; cmp r11, -1 ; jne =>runtime);
                }
                dynasm!(codegen.ops ; .arch x64
                    ; mov r11d, Rd(value) ; mov [Rq(base) + Rq(length) * 8], r11
                    ; publish:
                    ; lea r10d, [Rq(length) + 1]
                    ; mov [Rq(receiver) + storage.length_byte as i32], r10d
                    ; mov [Rq(base) + storage.slab_length_from_base], r10d
                    ; mov [Rq(receiver) + storage.logical_length_byte as i32], r10d
                    ; jmp =>appended);
                dynasm!(codegen.ops ; .arch x64
                    ; =>grow
                    // The copied words would owe marking barriers.
                    ; mov r10, [r15 + crate::entry::THREAD_OFFSET as i32]
                    ; mov r10, [r10 + crate::entry::VM_THREAD_MARKING_FLAG_CELL_OFFSET as i32]
                    ; cmp BYTE [r10], 0 ; jne =>runtime
                    // Double the capacity, and at least four words.
                    ; lea Rd(base), [r11 + r11] ; mov r10d, 4 ; cmp Rd(base), r10d ; cmovb Rd(base), r10d
                    // Shared storage reports capacity zero but retains its prefix.
                    ; lea r10d, [Rq(length) + 1] ; cmp Rd(base), r10d ; cmovb Rd(base), r10d);
                emit_grow_tagged_slab(
                    &mut codegen.ops,
                    15,
                    storage,
                    [receiver, length],
                    regs,
                    runtime,
                );
                // The new storage is young and no marking runs, so its words
                // owe no barrier; the Array owes one for the slab it now holds.
                dynasm!(codegen.ops ; .arch x64
                    ; mov [Rq(base) + Rq(length) * 8], Rq(value)
                    ; lea r10d, [Rq(length) + 1]
                    ; mov [Rq(base) + storage.slab_length_from_base], r10d
                    ; mov [Rq(receiver) + storage.slab_byte as i32], Rd(temp)
                    ; mov r11d, [Rq(base) + storage.numeric.capacity_byte]
                    ; mov [Rq(receiver) + storage.capacity_byte as i32], r11d
                    ; mov BYTE [Rq(receiver) + storage.numeric.kind_byte as i32], storage.tagged_kind as i8
                    ; mov BYTE [Rq(receiver) + storage.own_guard_byte as i32], 0
                    ; mov [Rq(receiver) + storage.length_byte as i32], r10d
                    ; mov [Rq(receiver) + storage.logical_length_byte as i32], r10d);
                codegen.emit_cell_edge_barrier(node, receiver, temp, &[length]);
                dynasm!(codegen.ops ; .arch x64 ; jmp =>appended ; =>runtime);
                let grown = codegen.ops.new_dynamic_label();
                codegen.emit_array_push_grow(node, [receiver, value, value], exit, grown)?;
                dynasm!(codegen.ops ; .arch x64
                    ; =>grown
                    ; mov Rq(destination), r10
                    ; jmp =>done);
                Ok(())
            });
        } else {
            let empty = self.ops.new_dynamic_label();
            let numeric = self.ops.new_dynamic_label();
            self.emit_whole_prefix(storage, receiver, length, false, numeric);
            dynasm!(self.ops ; .arch x64
                ; cmp BYTE [Rq(receiver) + storage.own_guard_byte as i32], 0 ; jne =>runtime
                ; test Rd(length), Rd(length) ; jz =>empty
                ; sub Rd(length), 1);
            crate::x86_64::fields::emit_dense_data(&mut self.ops, receiver, base);
            dynasm!(self.ops ; .arch x64
                ; mov Rq(temp), [Rq(base) + Rq(length) * 8]);
            // A hole would read the index through the prototype chain.
            self.load_immediate(10, tag::VALUE_HOLE);
            dynasm!(self.ops ; .arch x64 ; cmp Rq(temp), r10 ; je =>runtime);
            self.load_immediate(10, tag::VALUE_UNDEFINED);
            dynasm!(self.ops ; .arch x64
                ; mov [Rq(base) + Rq(length) * 8], r10
                ; mov [Rq(receiver) + storage.length_byte as i32], Rd(length)
                ; mov [Rq(base) + storage.slab_length_from_base], Rd(length)
                ; mov [Rq(receiver) + storage.logical_length_byte as i32], Rd(length)
                ; mov Rq(destination), Rq(temp)
                ; jmp =>done
                ; =>empty);
            self.load_immediate(destination, tag::VALUE_UNDEFINED);
            dynasm!(self.ops ; .arch x64 ; jmp =>done ; =>numeric);
            // Packed numeric storage has no hole below its length, and its
            // truncated suffix keeps no state.
            self.emit_numeric_prefix(storage, receiver, length, temp, runtime);
            dynasm!(self.ops ; .arch x64
                ; cmp BYTE [Rq(receiver) + storage.own_guard_byte as i32], 0 ; jne =>runtime
                ; test Rd(length), Rd(length) ; jz =>empty
                ; sub Rd(length), 1);
            crate::x86_64::fields::emit_dense_data(&mut self.ops, receiver, base);
            dynasm!(self.ops ; .arch x64
                ; mov r10, [Rq(base) + Rq(length) * 8]
                ; mov [Rq(receiver) + storage.length_byte as i32], Rd(length)
                ; mov [Rq(base) + storage.slab_length_from_base], Rd(length)
                ; mov [Rq(receiver) + storage.logical_length_byte as i32], Rd(length));
            let integer = self.ops.new_dynamic_label();
            dynasm!(self.ops ; .arch x64
                ; cmp Rd(temp), i32::from(storage.packed_int32_kind) ; je =>integer
                ; movq xmm15, r10);
            crate::x86_64::values::emit_box_double(&mut self.ops, 15, destination, 11);
            dynasm!(self.ops ; .arch x64 ; jmp =>done ; =>integer);
            crate::x86_64::values::emit_box_int32(&mut self.ops, 10, destination, 11);
            dynasm!(self.ops ; .arch x64 ; jmp =>done ; =>runtime);
            self.emit_array_pop_leaf(node, receiver, exit);
            dynasm!(self.ops ; .arch x64 ; mov Rq(destination), r10);
        }
        dynasm!(self.ops ; .arch x64 ; =>done);
        Ok(true)
    }

    /// Remove the last element of the Array in `receiver` through the VM's
    /// pop leaf, which never allocates: its value is in `r10` after, or,
    /// when the leaf refused before any effect, control reaches `refused`
    /// with every register as it was.
    fn emit_array_pop_leaf(&mut self, node: NodeId, receiver: u8, refused: DynamicLabel) {
        let leaf = otter_vm::runtime_stubs::ARRAY_POP_LEAF;
        let live = self.allocation.live_registers(node);
        dynasm!(self.ops ; .arch x64 ; sub rsp, 16 ; mov [rsp], Rq(receiver));
        self.sp_delta += 16;
        let saved = self.emit_save_registers(live) as i32;
        dynasm!(self.ops ; .arch x64
            ; mov rsi, [rsp + saved]
            ; mov rdi, [r15 + crate::entry::THREAD_OFFSET as i32]
            ; mov rdi, [rdi + crate::entry::VM_THREAD_GC_HEAP_OFFSET as i32]
        );
        crate::x86_64::values::emit_load_runtime_stub(
            &mut self.ops,
            &mut self.relocations,
            leaf.entry_addr() as u64,
            leaf.descriptor,
        );
        crate::x86_64::call_abi::emit_runtime_call(&mut self.ops, leaf.descriptor);
        dynasm!(self.ops ; .arch x64 ; mov r10, rax ; mov r11, rdx);
        self.emit_restore_registers(live, saved as u32);
        dynasm!(self.ops ; .arch x64
            ; mov Rq(receiver), [rsp]
            ; add rsp, 16
            ; test r11, r11 ; jnz =>refused
        );
        self.sp_delta -= 16;
    }

    /// Prove `receiver` an Array that reads the builtin of the guarded
    /// method call `byte_pc` from its pinned prototype, else branch to
    /// `exit`. Clobbers `temp`, `r10` and `r11`.
    fn emit_array_method_guard(
        &mut self,
        node: NodeId,
        byte_pc: u32,
        receiver: u8,
        temp: u8,
        exit: DynamicLabel,
    ) -> Result<(), Unsupported> {
        let call = self
            .view_of(node)
            .guarded_method_calls
            .get(&byte_pc)
            .ok_or(Unsupported::OperandShape("x86 graph array method site"))?;
        let (JitGuardedReceiver::Exotic(target), JitMethodHolder::Shape(holder_shape)) =
            (call.receiver, call.holder)
        else {
            return Err(Unsupported::OperandShape("x86 graph array method proof"));
        };
        let method = IntrinsicMethod {
            receiver: target,
            holder: crate::graph::call::IntrinsicHolder::Shape(holder_shape),
            field: call.method_field,
            native_ref: call.builtin_native_ref,
        };
        // A subscribed chain proof is a dependency the generation tested
        // before this node; only the receiver remains to prove.
        if call.holder_validity.is_some() {
            self.emit_intrinsic_receiver(target, receiver, exit);
        } else {
            let site = (byte_pc, call.entry_stub_id);
            self.emit_intrinsic_method_identity(method, site, receiver, temp, exit);
        }
        Ok(())
    }

    /// Load the Array `receiver`'s dense length into `length` and branch to
    /// `other` unless its storage is packed numeric and that dense prefix is
    /// its whole `length`. Keep the exact numeric kind in `kind`.
    fn emit_numeric_prefix(
        &mut self,
        storage: JitArrayStorage,
        receiver: u8,
        length: u8,
        kind: u8,
        other: DynamicLabel,
    ) {
        let packed = self.ops.new_dynamic_label();
        dynasm!(self.ops ; .arch x64
            ; movzx Rd(kind), BYTE [Rq(receiver) + storage.numeric.kind_byte as i32]
            ; cmp Rd(kind), i32::from(storage.packed_int32_kind) ; je =>packed
            ; cmp Rd(kind), i32::from(storage.numeric.packed_kind) ; jne =>other
            ; =>packed
            ; mov Rd(length), [Rq(receiver) + storage.length_byte as i32]
            ; cmp [Rq(receiver) + storage.logical_length_byte as i32], Rd(length)
            ; jne =>other);
    }

    /// Load the Array `receiver`'s dense length into `length` and branch to
    /// `other` unless its storage is tagged, or absent when `absent` admits
    /// it, and that dense prefix is its whole `length`.
    fn emit_whole_prefix(
        &mut self,
        storage: JitArrayStorage,
        receiver: u8,
        length: u8,
        absent: bool,
        other: DynamicLabel,
    ) {
        let tagged = self.ops.new_dynamic_label();
        dynasm!(self.ops ; .arch x64
            ; movzx r10d, BYTE [Rq(receiver) + storage.numeric.kind_byte as i32]
            ; cmp r10d, i32::from(storage.tagged_kind));
        if absent {
            dynasm!(self.ops ; .arch x64 ; je =>tagged ; test r10d, r10d ; jnz =>other ; =>tagged);
        } else {
            dynasm!(self.ops ; .arch x64 ; jne =>other);
        }
        dynasm!(self.ops ; .arch x64
            ; mov Rd(length), [Rq(receiver) + storage.length_byte as i32]
            ; cmp [Rq(receiver) + storage.logical_length_byte as i32], Rd(length)
            ; jne =>other);
    }
}
