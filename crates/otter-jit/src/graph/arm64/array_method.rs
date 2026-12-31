//! Inline `Array.prototype.push` and `pop` with a proved builtin identity.
//!
//! # Contents
//! - `Codegen::emit_array_push_many` publishes a complete tagged argument span.
//! - `Codegen::emit_array_append_code_units` appends Latin-1 or UTF-16 spans.
//! - [`Codegen::emit_array_push`] appends to tagged storage, growing it when
//!   full, or a Number to packed numeric storage with spare capacity, or to
//!   any other dense storage through the VM's allocating push.
//! - [`Codegen::emit_array_pop`] removes a present tagged or packed numeric
//!   last element, or any other dense last element through the VM's pop leaf.
//!
//! # Invariants
//! - A method call proves an Array reads the site's builtin from its
//!   pinned `%Array.prototype%` before any effect: by the prototype's layout
//!   and slot, or, when the site carries that prototype's chain proof, by the
//!   generation's subscription to it, tested before the node. A loaded push
//!   callable was checked earlier, so its append proves the receiver and
//!   its ordinary indexed state here. A failed proof,
//!   or for an append an indexed accessor anywhere in the realm, leaves
//!   through the eager deopt.
//! - Growing storage and the VM's push are deferred code: the body holds
//!   only the append into spare capacity.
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
//! - `otter_vm::jit::JitArrayStorage` for the words read and written.
//! - [`super::Codegen::emit_store_keyed_cached`] for the generic element store.

use super::{
    ARRAY_INDEX_PROTECTOR, Codegen, DeoptReason, DynamicLabel, IntrinsicMethod, NUMBER_TAG, NodeId,
    RelocationTarget, THREAD_OFFSET, VALUE_HOLE, VALUE_UNDEFINED, VM_THREAD_GC_HEAP_OFFSET,
    emit_load_symbol_u64,
};
use crate::Unsupported;
use crate::allocation::LabRegisters;
use crate::arm64::allocation::emit_grow_tagged_slab;
use crate::arm64::array::emit_dense_base;
use crate::entry::VM_THREAD_MARKING_FLAG_CELL_OFFSET;
use crate::graph::regalloc::Location;
use dynasmrt::{DynasmApi, DynasmLabelApi, dynasm};
use otter_vm::jit::{JitArrayStorage, JitGuardedReceiver, JitMethodHolder};

impl Codegen<'_> {
    /// One lowering for a private indexed writer and a guarded push loop.
    pub(super) fn emit_array_append_code_units(
        &mut self,
        node: NodeId,
        indexed: bool,
    ) -> Result<(), Unsupported> {
        use otter_vm::jit::{
            STRING_CHAR_SPAN_MAX, STRING_CHAR_SPAN_MAX_INDEX, STRING_CHAR_SPAN_SHIFT,
        };
        use otter_vm::native_abi::STUB_ARRAY_APPEND_CODE_UNITS;

        let assigned = self.allocation.node(node);
        let [array, first, index, bound, source] =
            std::array::from_fn(|i| Self::gp(assigned.inputs[i]));
        let [length, base, count] = assigned.gp_temps[..3].try_into().expect("span temporaries");
        let [pair, mask] = assigned.fp_temps[..2].try_into().expect("span vectors");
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
            dynasm!(self.ops ; .arch aarch64 ; mov W(length), W(index));
        } else {
            self.emit_cell_receiver(array, exit);
            dynasm!(self.ops ; .arch aarch64
                ; ldrb w16, [X(array)] ; cmp w16, u32::from(storage.type_tag) ; b.ne =>exit
                ; ldr w16, [X(array), storage.exotic_byte] ; cbnz w16, =>exit
                ; ldr W(length), [X(array), storage.length_byte]
                ; ldr w16, [X(array), storage.logical_length_byte] ; cmp w16, W(length) ; b.ne =>exit);
            if !self.view.array_index_push_protected {
                dynasm!(self.ops ; .arch aarch64
                    ; ldr x16, [x20, THREAD_OFFSET] ; ldr x16, [x16, ARRAY_INDEX_PROTECTOR]
                    ; ldrb w16, [x16] ; cbnz w16, =>exit);
            }
        }
        dynasm!(self.ops ; .arch aarch64
            ; ldr W(count), [X(source), string.string_len_byte]
            ; cmp W(count), W(bound) ; csel W(count), W(count), W(bound), ls
            ; subs W(count), W(count), W(index) ; b.ls =>exit
            ; mov w16, STRING_CHAR_SPAN_MAX ; cmp W(count), w16
            ; csel W(count), W(count), w16, ls
            ; ldr w16, [X(array), storage.capacity_byte]
            ; add w17, W(length), W(count) ; cmp w17, w16 ; b.hi =>slow);
        if indexed {
            dynasm!(self.ops ; .arch aarch64 ; mov x17, xzr);
        } else {
            dynasm!(self.ops ; .arch aarch64
                ; ldrb w16, [X(array), storage.numeric.kind_byte]
                ; cmp w16, u32::from(storage.packed_int32_kind) ; b.eq >packed
                ; cmp w16, u32::from(storage.tagged_kind) ; b.ne =>slow
                ; mov x17, NUMBER_TAG ; b >kind_ready
                ; packed: ; mov x17, xzr
                ; kind_ready:);
        }
        dynasm!(self.ops ; .arch aarch64
            ; dup V(mask).d2, x17
            ; cmp WSP(count), #1 ; b.eq =>single
            ; ldrb W(base), [X(source), string.string_repr_byte]
            ; cmp WSP(base), u32::from(string.seq_latin1_tag) ; b.eq >flat
            ; cmp WSP(base), u32::from(string.seq_flat_tag) ; b.ne =>slow
            ; flat:);
        crate::arm64::emit_load_backedge_fuel_cell(
            &mut self.ops,
            &mut self.relocations,
            16,
            self.view.backedge_fuel_cell,
        );
        dynasm!(self.ops ; .arch aarch64
            ; ldr x17, [x16] ; subs x17, x17, W(count), uxtw ; b.lt =>single
            ; add x17, x17, #1 ; str x17, [x16]
            ; cmp WSP(base), u32::from(string.seq_flat_tag)
            ; add x16, XSP(source), string.tail_byte
        );
        emit_dense_base(&mut self.ops, array, base);
        dynasm!(self.ops ; .arch aarch64
            ; add XSP(base), XSP(base), W(length), uxtw #3
            ; mov W(length), W(count)
            ; b.eq =>wide
            ; add x16, x16, W(index), uxtw);
        self.emit_store_code_unit_span(base, length, pair, mask, indexed, false);
        dynasm!(self.ops ; .arch aarch64
            ; b >copied
            ; =>wide
            ; add x16, x16, W(index), uxtw #1);
        self.emit_store_code_unit_span(base, length, pair, mask, indexed, true);
        dynasm!(self.ops ; .arch aarch64
            ; copied:
            // Both copy loops post-increment the destination to the new end.
            // Recover the slab data address without reloading the handle.
            ; ldr W(length), [X(array), storage.length_byte]
            ; sub X(base), X(base), X(length), lsl #3
            ; sub X(base), X(base), X(count), lsl #3
            ; b =>publish
            ; =>single
            ; mov W(count), #1
        );
        emit_dense_base(&mut self.ops, array, base);
        dynasm!(self.ops ; .arch aarch64
            ; mov w17, W(first));
        if !indexed {
            dynasm!(self.ops ; .arch aarch64 ; fmov x16, D(mask) ; orr x17, x17, x16);
        }
        dynasm!(self.ops ; .arch aarch64
            ; str x17, [X(base), W(length), uxtw #3]
            ; =>publish
            ; add W(length), W(length), W(count)
            ; stur W(length), [X(base), storage.slab_length_from_base]
            ; str W(length), [X(array), storage.length_byte]
            ; str W(length), [X(array), storage.logical_length_byte]
            ; mov W(result), W(count)
            ; =>done);
        self.defer(move |codegen| {
            use crate::allocation::AllocationValue::Register;

            dynasm!(codegen.ops ; .arch aarch64
                ; =>slow
                ; lsr w16, W(index), STRING_CHAR_SPAN_MAX_INDEX.trailing_zeros()
                ; cbnz w16, =>exit);
            crate::arm64::emit_load_backedge_fuel_cell(
                &mut codegen.ops,
                &mut codegen.relocations,
                16,
                codegen.view.backedge_fuel_cell,
            );
            // No fuel is committed until the rooted probe succeeds.
            dynasm!(codegen.ops ; .arch aarch64
                ; ldr x17, [x16] ; cmp x17, W(count), uxtw
                ; mov w16, #1 ; csel W(count), W(count), w16, ge
                ; orr W(count), W(count), W(index), lsl STRING_CHAR_SPAN_SHIFT
                ; orr XSP(count), X(count), NUMBER_TAG);
            codegen.emit_probe_allocation(
                node,
                STUB_ARRAY_APPEND_CODE_UNITS,
                [Register(array), Register(source), Register(count)],
                Some(result),
            )?;
            crate::arm64::emit_load_backedge_fuel_cell(
                &mut codegen.ops,
                &mut codegen.relocations,
                16,
                codegen.view.backedge_fuel_cell,
            );
            dynasm!(codegen.ops ; .arch aarch64
                ; mov W(result), W(result)
                ; ldr x17, [x16] ; sub x17, x17, W(result), uxtw
                ; add x17, x17, #1 ; str x17, [x16]
                ; b =>done);
            Ok(())
        });
        Ok(())
    }

    /// Widen four bounded source units into the slab's eight-byte words.
    /// The source pointer uses x16, and remaining counts initialized units.
    fn emit_store_code_unit_span(
        &mut self,
        destination: u8,
        remaining: u8,
        pair: u8,
        mask: u8,
        raw: bool,
        wide: bool,
    ) {
        dynasm!(self.ops ; .arch aarch64 ; cmp WSP(remaining), #4 ; b.lo >tail ; vector:);
        if wide {
            dynasm!(self.ops ; .arch aarch64 ; ldr d31, [x16], #8);
        } else {
            dynasm!(self.ops ; .arch aarch64 ; ldr s31, [x16], #4 ; ushll v31.h8, v31.b8, #0);
        }
        dynasm!(self.ops ; .arch aarch64
            ; ushll v31.s4, v31.h4, #0
            ; ushll V(pair).d2, v31.s2, #0
            ; ushll2 v31.d2, v31.s4, #0);
        if !raw {
            dynasm!(self.ops ; .arch aarch64
                ; orr V(pair).b16, V(pair).b16, V(mask).b16
                ; orr v31.b16, v31.b16, V(mask).b16);
        }
        dynasm!(self.ops ; .arch aarch64
            ; stp Q(pair), q31, [X(destination)], #32
            ; sub WSP(remaining), WSP(remaining), #4
            ; cmp WSP(remaining), #4 ; b.hs <vector
            ; tail:
            ; cbz W(remaining), >finish
            ; scalar:);
        if wide {
            dynasm!(self.ops ; .arch aarch64 ; ldrh w17, [x16], #2);
        } else {
            dynasm!(self.ops ; .arch aarch64 ; ldrb w17, [x16], #1);
        }
        if raw {
            dynasm!(self.ops ; .arch aarch64 ; str x17, [X(destination)], #8);
        } else {
            dynasm!(self.ops ; .arch aarch64
                ; fmov d31, x17 ; orr v31.b16, v31.b16, V(mask).b16
                ; str d31, [X(destination)], #8);
        }
        dynasm!(self.ops ; .arch aarch64
            ; subs W(remaining), WSP(remaining), #1 ; b.ne <scalar
            ; finish:);
    }

    pub(super) fn emit_array_push_many(
        &mut self,
        node: NodeId,
        byte_pc: u32,
    ) -> Result<(), Unsupported> {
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
        self.load_word32(16, storage.max_dense_len - count);
        dynasm!(self.ops ; .arch aarch64
            ; ldr W(length), [X(receiver), storage.logical_length_byte]
            ; cmp W(length), w16 ; b.hi =>exit
            ; ldr w16, [X(receiver), storage.length_byte]
            ; cmp W(length), w16 ; b.ne =>exit
            ; ldr x16, [x20, THREAD_OFFSET]
            ; ldr x16, [x16, ARRAY_INDEX_PROTECTOR] ; ldrb w16, [x16] ; cbnz w16, =>exit
            ; ldrb w16, [X(receiver), storage.numeric.kind_byte]
            ; cmp w16, u32::from(storage.tagged_kind) ; b.ne =>slow
            ; add WSP(new_len), WSP(length), count
            ; ldr w16, [X(receiver), storage.capacity_byte]
            ; cmp W(new_len), w16 ; b.hi =>slow
        );
        emit_dense_base(&mut self.ops, receiver, base);
        dynasm!(self.ops ; .arch aarch64
            ; ldr x16, [x20, THREAD_OFFSET]
            ; ldr x16, [x16, VM_THREAD_MARKING_FLAG_CELL_OFFSET]
            ; ldrb w16, [x16] ; cbnz w16, =>slow
        );
        let flags = storage.slab_header_from_base + barrier.header_flags_byte as i32;
        dynasm!(self.ops ; .arch aarch64 ; ldurb w16, [X(base), flags]);
        // A fitting young or remembered slab needs no insertion callback.
        // Otherwise every incoming cell must already be old.
        for flag in [barrier.young_flag, barrier.remembered_flag] {
            dynasm!(self.ops ; .arch aarch64 ; tbnz w16, flag.trailing_zeros(), =>fit);
        }
        for &value in &assigned.inputs[1..] {
            let next = self.ops.new_dynamic_label();
            self.emit_move(value, Location::Gp(16));
            dynasm!(self.ops ; .arch aarch64
                ; tst x16, #0xfffe_0000_0000_0007 ; b.ne =>next
                ; cbz x16, =>next
                ; ldrb w16, [x16, barrier.header_flags_byte]
                ; tst w16, barrier.young_flag ; b.ne =>slow
                ; =>next);
        }
        dynasm!(self.ops ; .arch aarch64 ; =>fit
            ; ldur w16, [X(base), storage.slab_dirty_start_from_base]
            ; cmp W(length), w16 ; csel w16, W(length), w16, lo
            ; stur w16, [X(base), storage.slab_dirty_start_from_base]
            ; ldur w16, [X(base), storage.slab_dirty_end_from_base]
            ; cmp W(new_len), w16 ; csel w16, W(new_len), w16, hi
            ; stur w16, [X(base), storage.slab_dirty_end_from_base]
            ; add X(length), X(base), X(length), lsl #3);
        for (index, &value) in assigned.inputs[1..].iter().enumerate() {
            self.emit_move(value, Location::Gp(16));
            dynasm!(self.ops ; .arch aarch64 ; str x16, [X(length), index as u32 * 8]);
        }
        dynasm!(self.ops ; .arch aarch64
            ; stur W(new_len), [X(base), storage.slab_length_from_base]
            ; str W(new_len), [X(receiver), storage.length_byte]
            ; str W(new_len), [X(receiver), storage.logical_length_byte]
            ; orr XSP(destination), X(new_len), NUMBER_TAG
            ; =>done);
        self.defer(move |codegen| {
            dynasm!(codegen.ops ; .arch aarch64 ; =>slow);
            codegen.emit_committed_span_call(
                node,
                super::abi::STUB_JIT_ARRAY_PUSH_MANY,
                &assigned.inputs,
                destination,
            )?;
            dynasm!(codegen.ops ; .arch aarch64 ; b =>done);
            Ok(())
        });
        Ok(())
    }

    /// Append `X(value)` to `X(receiver)` with the proved builtin.
    /// `length`, `base` and `temp` are temporaries, and the
    /// last three carve grown storage with them.
    pub(super) fn emit_array_push(
        &mut self,
        node: NodeId,
        method: Option<u32>,
        [receiver, value]: [u8; 2],
        [length, base, temp, buffer, end, scratch]: [u8; 6],
        destination: u8,
    ) -> Result<(), Unsupported> {
        let storage = JitArrayStorage::current();
        let exit = self.eager_exit(node, DeoptReason::WrongShape);
        let input = self.graph.node(node).inputs[1];
        let immediate = crate::graph::write_barriers::is_immediate(self.graph, input);
        let exact_int32 = crate::graph::write_barriers::is_boxed_int32(self.graph, input);
        if let Some(byte_pc) = method {
            self.emit_array_method_guard(node, byte_pc, receiver, temp, exit)?;
        } else {
            self.emit_cell_receiver(receiver, exit);
            dynasm!(self.ops ; .arch aarch64
                ; ldrb w16, [X(receiver)]
                ; cmp w16, u32::from(storage.type_tag) ; b.ne =>exit
                ; ldr w16, [X(receiver), storage.exotic_byte] ; cbnz w16, =>exit);
        }
        if !self.view.array_index_push_protected {
            dynasm!(self.ops
                ; .arch aarch64
                ; ldr x16, [x20, THREAD_OFFSET]
                ; ldr x16, [x16, ARRAY_INDEX_PROTECTOR]
                ; ldrb w16, [x16]
                ; cbnz w16, =>exit
            );
        }
        let runtime = self.ops.new_dynamic_label();
        let grow = self.ops.new_dynamic_label();
        let done = self.ops.new_dynamic_label();
        let finished = self.ops.new_dynamic_label();
        let numeric = self.ops.new_dynamic_label();
        // Absent storage reads the empty kind, zero capacity and an empty
        // prefix, so its first append grows it.
        self.emit_whole_prefix(storage, receiver, length, true, numeric);
        dynasm!(self.ops
            ; .arch aarch64
            ; ldr w16, [X(receiver), storage.capacity_byte]
            ; cmp W(length), w16
            ; b.hs =>grow
        );
        emit_dense_base(&mut self.ops, receiver, base);
        dynasm!(self.ops ; .arch aarch64
            ; str X(value), [X(base), X(length), lsl #3]
        );
        if !immediate {
            self.emit_element_write_barrier(node, base, length, value, &[receiver, length, base]);
        }
        dynasm!(self.ops
            ; .arch aarch64
            ; add w16, WSP(length), #1
            ; str w16, [X(receiver), storage.length_byte]
            ; stur w16, [X(base), storage.slab_length_from_base]
            ; str w16, [X(receiver), storage.logical_length_byte]
            ; =>done
            ; mov W(destination), w16
            ; orr XSP(destination), X(destination), NUMBER_TAG
            ; =>finished
        );
        // Growing storage and the VM's push are the cold side of an append.
        self.defer(move |codegen| {
            // Both packed numeric kinds publish the new element by extending
            // the prefix. Widening and growing go through the common leaf.
            dynasm!(codegen.ops ; .arch aarch64 ; =>numeric);
            codegen.emit_numeric_prefix(storage, receiver, length, temp, runtime);
            dynasm!(codegen.ops
                ; .arch aarch64
                ; ldrb w16, [X(receiver), storage.own_guard_byte]
                ; cbnz w16, =>runtime
                ; ldr w16, [X(receiver), storage.capacity_byte]
                ; cmp W(length), w16
                ; b.hs =>runtime
            );
            emit_dense_base(&mut codegen.ops, receiver, base);
            dynasm!(codegen.ops ; .arch aarch64
                ; cmp WSP(temp), u32::from(storage.packed_int32_kind) ; b.eq >integer);
            if exact_int32 {
                dynasm!(codegen.ops ; .arch aarch64 ; scvtf d31, W(value));
            } else {
                codegen.emit_tagged_to_float(value, 31, runtime);
            }
            dynasm!(codegen.ops ; .arch aarch64
                ; str d31, [X(base), X(length), lsl #3] ; b >publish
                ; integer:);
            if !exact_int32 {
                dynasm!(codegen.ops ; .arch aarch64
                    ; asr x16, X(value), #49 ; cmn x16, #1 ; b.ne =>runtime);
            }
            dynasm!(codegen.ops ; .arch aarch64
                ; mov w16, W(value) ; str x16, [X(base), X(length), lsl #3]
                ; publish:
                ; add w16, WSP(length), #1
                ; str w16, [X(receiver), storage.length_byte]
                ; stur w16, [X(base), storage.slab_length_from_base]
                ; str w16, [X(receiver), storage.logical_length_byte]
                ; b =>done
                ; =>grow
                // The copied words would owe marking barriers.
                ; ldr x17, [x20, THREAD_OFFSET]
                ; ldr x17, [x17, VM_THREAD_MARKING_FLAG_CELL_OFFSET]
                ; ldrb w17, [x17]
                ; cbnz w17, =>runtime
                // Double the capacity, and at least four words.
                ; lsl W(base), w16, #1
                ; mov w17, #4
                ; cmp W(base), w17
                ; csel W(base), W(base), w17, hs
                // Shared storage reports capacity zero but retains its prefix.
                ; add w17, WSP(length), #1
                ; cmp W(base), w17
                ; csel W(base), W(base), w17, hs
            );
            let regs = LabRegisters {
                buffer,
                candidate: temp,
                end,
                scratch,
                size: base,
            };
            emit_grow_tagged_slab(
                &mut codegen.ops,
                20,
                storage,
                [receiver, length],
                regs,
                runtime,
            );
            // The new storage is young and no marking runs, so its words owe
            // no barrier; the Array owes one for the slab it now holds.
            dynasm!(codegen.ops
                ; .arch aarch64
                ; str X(value), [X(base), X(length), lsl #3]
                ; add w16, WSP(length), #1
                ; stur w16, [X(base), storage.slab_length_from_base]
                ; str W(temp), [X(receiver), storage.slab_byte]
                ; ldur w17, [X(base), storage.numeric.capacity_byte]
                ; str w17, [X(receiver), storage.capacity_byte]
                ; mov w17, u32::from(storage.tagged_kind)
                ; strb w17, [X(receiver), storage.numeric.kind_byte]
                ; strb wzr, [X(receiver), storage.own_guard_byte]
                ; str w16, [X(receiver), storage.length_byte]
                ; str w16, [X(receiver), storage.logical_length_byte]
            );
            codegen.emit_write_barrier_keeping(node, receiver, temp, &[length]);
            dynasm!(codegen.ops
                ; .arch aarch64
                ; add w16, WSP(length), #1
                ; b =>done
                ; =>runtime
            );
            let grown = codegen.ops.new_dynamic_label();
            codegen.emit_array_push_grow(node, [receiver, value, value], exit, grown)?;
            dynasm!(codegen.ops
                ; .arch aarch64
                ; =>grown
                ; mov X(destination), x16
                ; b =>finished
            );
            Ok(())
        });
        Ok(())
    }

    /// `X(destination) = X(receiver).pop()` at the guarded method call
    /// `byte_pc`; `length`, `base` and `temp` are temporaries.
    pub(super) fn emit_array_pop(
        &mut self,
        node: NodeId,
        byte_pc: u32,
        receiver: u8,
        [length, base, temp]: [u8; 3],
        destination: u8,
    ) -> Result<(), Unsupported> {
        let storage = JitArrayStorage::current();
        let exit = self.eager_exit(node, DeoptReason::WrongShape);
        self.emit_array_method_guard(node, byte_pc, receiver, temp, exit)?;
        let runtime = self.ops.new_dynamic_label();
        let empty = self.ops.new_dynamic_label();
        let done = self.ops.new_dynamic_label();
        let numeric = self.ops.new_dynamic_label();
        self.emit_whole_prefix(storage, receiver, length, false, numeric);
        dynasm!(self.ops
            ; .arch aarch64
            ; ldrb w16, [X(receiver), storage.own_guard_byte]
            ; cbnz w16, =>runtime
            ; cbz W(length), =>empty
            ; sub WSP(length), WSP(length), #1
        );
        emit_dense_base(&mut self.ops, receiver, base);
        dynasm!(self.ops ; .arch aarch64
            ; ldr X(temp), [X(base), X(length), lsl #3]
        );
        // A hole would read the index through the prototype chain.
        self.load_immediate(16, VALUE_HOLE);
        dynasm!(self.ops ; .arch aarch64 ; cmp X(temp), x16 ; b.eq =>runtime);
        self.load_immediate(16, VALUE_UNDEFINED);
        dynasm!(self.ops
            ; .arch aarch64
            ; str x16, [X(base), X(length), lsl #3]
            ; str W(length), [X(receiver), storage.length_byte]
            ; stur W(length), [X(base), storage.slab_length_from_base]
            ; str W(length), [X(receiver), storage.logical_length_byte]
            ; mov X(destination), X(temp)
            ; b =>done
            ; =>empty
        );
        self.load_immediate(destination, VALUE_UNDEFINED);
        dynasm!(self.ops ; .arch aarch64 ; b =>done ; =>numeric);
        // Packed numeric storage has no hole below its length, and its
        // truncated suffix keeps no state.
        self.emit_numeric_prefix(storage, receiver, length, temp, runtime);
        let scratch = if destination == 16 { 17 } else { 16 };
        dynasm!(self.ops
            ; .arch aarch64
            ; ldrb w16, [X(receiver), storage.own_guard_byte]
            ; cbnz w16, =>runtime
            ; cbz W(length), =>empty
            ; sub WSP(length), WSP(length), #1
        );
        emit_dense_base(&mut self.ops, receiver, base);
        dynasm!(self.ops ; .arch aarch64
            ; ldr x17, [X(base), X(length), lsl #3]
            ; str W(length), [X(receiver), storage.length_byte]
            ; stur W(length), [X(base), storage.slab_length_from_base]
            ; str W(length), [X(receiver), storage.logical_length_byte]
        );
        let integer = self.ops.new_dynamic_label();
        dynasm!(self.ops ; .arch aarch64
            ; cmp WSP(temp), u32::from(storage.packed_int32_kind) ; b.eq =>integer
            ; fmov d31, x17);
        crate::arm64::field_word::emit_encode_double(&mut self.ops, 31, destination, scratch);
        dynasm!(self.ops ; .arch aarch64
            ; b =>done
            ; =>integer ; orr XSP(destination), x17, NUMBER_TAG ; b =>done
            ; =>runtime);
        self.emit_array_pop_leaf(node, receiver, exit);
        dynasm!(self.ops ; .arch aarch64 ; mov X(destination), x16 ; =>done);
        Ok(())
    }

    /// Remove the last element of the Array in `X(receiver)` through the
    /// VM's pop leaf, which never allocates: its value is in `x16` after,
    /// or, when the leaf refused before any effect, control reaches
    /// `refused` with every register as it was.
    fn emit_array_pop_leaf(&mut self, node: NodeId, receiver: u8, refused: DynamicLabel) {
        let leaf = otter_vm::runtime_stubs::ARRAY_POP_LEAF;
        let live = self.allocation.live_registers(node);
        dynasm!(self.ops
            ; .arch aarch64
            ; sub sp, sp, #16
            ; str X(receiver), [sp]
        );
        let saved = self.emit_save_registers(live);
        dynasm!(self.ops
            ; .arch aarch64
            ; ldr x1, [sp, saved]
            ; ldr x0, [x20, THREAD_OFFSET]
            ; ldr x0, [x0, VM_THREAD_GC_HEAP_OFFSET]
        );
        emit_load_symbol_u64(
            &mut self.ops,
            &mut self.relocations,
            16,
            leaf.entry_addr() as u64,
            RelocationTarget::runtime_stub(leaf.descriptor),
        );
        dynasm!(self.ops ; .arch aarch64 ; blr x16 ; mov x16, x0 ; mov x17, x1);
        self.emit_restore_registers(live, saved);
        dynasm!(self.ops
            ; .arch aarch64
            ; ldr X(receiver), [sp]
            ; add sp, sp, #16
            ; cbnz x17, =>refused
        );
    }

    /// Prove `X(receiver)` an Array that reads the builtin of the guarded
    /// method call `byte_pc` from its pinned prototype, else branch to
    /// `exit`. Clobbers `X(temp)`, `x16` and `x17`.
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
            .ok_or(Unsupported::OperandShape("graph array method site"))?;
        let (JitGuardedReceiver::Exotic(target), JitMethodHolder::Shape(holder_shape)) =
            (call.receiver, call.holder)
        else {
            return Err(Unsupported::OperandShape("graph array method proof"));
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

    /// Load the Array `X(receiver)`'s dense length into `W(length)` and
    /// branch to `other` unless its storage is packed numeric and that dense
    /// prefix is its whole `length`. Keep the exact numeric kind in `kind`.
    fn emit_numeric_prefix(
        &mut self,
        storage: JitArrayStorage,
        receiver: u8,
        length: u8,
        kind: u8,
        other: DynamicLabel,
    ) {
        let packed = self.ops.new_dynamic_label();
        dynasm!(self.ops
            ; .arch aarch64
            ; ldrb W(kind), [X(receiver), storage.numeric.kind_byte]
            ; cmp WSP(kind), u32::from(storage.packed_int32_kind) ; b.eq =>packed
            ; cmp WSP(kind), u32::from(storage.numeric.packed_kind) ; b.ne =>other
            ; =>packed
            ; ldr W(length), [X(receiver), storage.length_byte]
            ; ldr w16, [X(receiver), storage.logical_length_byte]
            ; cmp w16, W(length)
            ; b.ne =>other
        );
    }

    /// Load the Array `X(receiver)`'s dense length into `W(length)` and
    /// branch to `other` unless its storage is tagged, or absent when
    /// `absent` admits it, and that dense prefix is its whole `length`.
    fn emit_whole_prefix(
        &mut self,
        storage: JitArrayStorage,
        receiver: u8,
        length: u8,
        absent: bool,
        other: DynamicLabel,
    ) {
        let tagged = self.ops.new_dynamic_label();
        dynasm!(self.ops
            ; .arch aarch64
            ; ldrb w16, [X(receiver), storage.numeric.kind_byte]
            ; cmp w16, u32::from(storage.tagged_kind)
        );
        if absent {
            dynasm!(self.ops ; .arch aarch64 ; b.eq =>tagged ; cbnz w16, =>other ; =>tagged);
        } else {
            dynasm!(self.ops ; .arch aarch64 ; b.ne =>other);
        }
        dynasm!(self.ops
            ; .arch aarch64
            ; ldr W(length), [X(receiver), storage.length_byte]
            ; ldr w16, [X(receiver), storage.logical_length_byte]
            ; cmp w16, W(length)
            ; b.ne =>other
        );
    }
}
