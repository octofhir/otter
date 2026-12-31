//! x86-64 generic element stores for a site the optimizer does not
//! specialize.
//!
//! # Contents
//! - [`Codegen::emit_keyed_store`] stores into an Array's dense storage of
//!   any kind inline, appends at its length inline into tagged or packed
//!   numeric storage with room and through the VM's push leaf otherwise, stores a Number into a
//!   typed view of any non-BigInt kind inline, a name key through the code
//!   object's keyed table routine, and every other store in the runtime.
//!
//! # Invariants
//! - Ordinary object allocation nodes omit Array and typed-view machine code.
//! - Every guard precedes the one store; a failed guard has written nothing
//!   and takes the next path, never a deopt.
//! - A hole is written only while the realm's array-index accessor protector
//!   holds and the array has no exotic sidecar.
//! - A store into numeric storage fills its hole as the VM does: the bit is
//!   cleared and counted, and the last one makes the storage packed. A
//!   tagged cell value takes the element write barrier.
//! - A store at the end of the dense prefix is an ordinary own addition.
//!   With spare tagged or packed numeric storage it extends the prefix,
//!   preserving any longer logical length. A true append can fall back to
//!   the VM's push entries; a write into an implicit hole falls back to the
//!   original indexed store.
//! - A typed view is stored into inline only through its cached element
//!   base while the detach protector holds, at an int32 index below its
//!   length, and with a value that is already a Number: the conversion to
//!   the element runs no user code, and the store is the whole effect.
//! - The keyed table routine neither allocates nor collects; the runtime
//!   operation grows storage and records the site's feedback.
//!
//! # See also
//! - `crate::graph::arm64::keyed_store` for the same operation on AArch64.
//! - `otter_vm::jit::JitArrayStorage` for the storage this reads.

use dynasmrt::{DynamicLabel, DynasmApi, DynasmLabelApi, dynasm};
use otter_vm::binary::TypedArrayKind;
use otter_vm::jit::{JitArrayStorage, JitHoleBitmap, JitTypedArrayStorage};
use otter_vm::value::tag;

use super::scalar::conversions::emit_tagged_number_to_float;
use super::{Codegen, CommittedArgument, abi};
use crate::{
    Unsupported,
    graph::ir::{Kind, NodeId},
};

/// Bytes the slow path parks the three operands in.
const PARKED_BYTES: u32 = 32;

impl Codegen<'_> {
    pub(super) fn emit_keyed_store(&mut self, node: NodeId) -> Result<bool, Unsupported> {
        if self.graph.node(node).kind == Kind::CheckPackedAppendEntry {
            let inputs = &self.allocation.node(node).inputs;
            self.emit_check_packed_append_entry(node, Self::gp(inputs[0]), Self::gp(inputs[1]));
            return Ok(true);
        }
        if self.graph.node(node).kind == Kind::StorePackedAppend {
            self.emit_store_packed_append(node)?;
            return Ok(true);
        }
        if !matches!(self.graph.node(node).kind, Kind::StoreKeyedCached { .. }) {
            return Ok(false);
        }
        let assigned = self.allocation.node(node);
        let input = |i| Self::gp(assigned.inputs[i]);
        let (receiver, key, value) = (input(0), input(1), input(2));
        let (length, base, index) = (
            assigned.gp_temps[0],
            assigned.gp_temps[1],
            assigned.gp_temps[2],
        );
        let raw_index = self.keyed_int32_index(node);
        let raw_value =
            self.graph.node(self.graph.node(node).inputs[2]).repr == crate::graph::ir::Repr::Int32;
        let runtime = self.ops.new_dynamic_label();
        let runtime_boxed = if raw_index || raw_value {
            self.ops.new_dynamic_label()
        } else {
            runtime
        };
        let done = self.ops.new_dynamic_label();
        if !self.graph.keyed_store_has_ordinary_receiver(node) {
            self.emit_indexed_store_paths(
                node,
                [receiver, key, value],
                [length, base, index],
                runtime,
                done,
            )?;
        }
        let boxed_key = if raw_index {
            self.box_keyed_int32(key, index);
            index
        } else {
            key
        };
        let boxed_value = if raw_value {
            self.box_keyed_int32(value, length);
            length
        } else {
            value
        };
        self.emit_keyed_table_store(
            node,
            [receiver, boxed_key, boxed_value],
            runtime_boxed,
            done,
        );
        dynasm!(self.ops ; .arch x64 ; =>runtime);
        if raw_index {
            self.box_keyed_int32(key, index);
        }
        if raw_value {
            self.box_keyed_int32(value, length);
        }
        if raw_index || raw_value {
            dynasm!(self.ops ; .arch x64 ; =>runtime_boxed);
        }
        self.emit_committed_call(
            node,
            abi::STUB_JIT_STORE_ELEMENT,
            &[
                CommittedArgument::Value(receiver),
                CommittedArgument::Value(boxed_key),
                CommittedArgument::Value(boxed_value),
            ],
            None,
        )?;
        dynasm!(self.ops ; .arch x64 ; =>done);
        Ok(true)
    }

    /// Emit the Array and typed-view cases. A receiver of any other kind
    /// falls through into the shared named-key probe.
    fn emit_indexed_store_paths(
        &mut self,
        node: NodeId,
        [receiver, key, value]: [u8; 3],
        [length, base, index]: [u8; 3],
        runtime: DynamicLabel,
        done: DynamicLabel,
    ) -> Result<(), Unsupported> {
        let raw_index = self.keyed_int32_index(node);
        let raw_value =
            self.graph.node(self.graph.node(node).inputs[2]).repr == crate::graph::ir::Repr::Int32;
        let storage = JitArrayStorage::current();
        let numeric = storage.numeric;
        let other = self.ops.new_dynamic_label();
        let tagged = self.ops.new_dynamic_label();
        let holey = self.ops.new_dynamic_label();
        let store_int32 = self.ops.new_dynamic_label();
        let store_int32_proved = self.ops.new_dynamic_label();
        let holey_int32 = self.ops.new_dynamic_label();
        let store_double = self.ops.new_dynamic_label();
        let store_tagged = self.ops.new_dynamic_label();
        let in_bounds = self.ops.new_dynamic_label();
        let not_array = self.ops.new_dynamic_label();
        self.load_immediate(10, tag::NOT_CELL_MASK);
        dynasm!(self.ops ; .arch x64
            ; test Rq(receiver), r10 ; jnz =>other
            ; cmp BYTE [Rq(receiver)], storage.type_tag as i8 ; jne =>not_array
        );
        // Reject non-indices before the dense guard. A negative integer
        // or a string may name an own slot in the array's property bag.
        self.emit_keyed_index(key, index, 15, raw_index, other);
        dynasm!(self.ops ; .arch x64
            ; cmp BYTE [Rq(receiver) + storage.own_guard_byte as i32], 0 ; jne =>runtime
        );
        dynasm!(self.ops ; .arch x64
            ; mov Rd(length), [Rq(receiver) + storage.length_byte as i32]
            ; cmp Rd(length), Rd(index) ; ja =>in_bounds ; jne =>runtime
        );
        // A key at the end of the dense prefix can publish one more slot.
        self.emit_hole_store_permit(storage, receiver, runtime);
        let leaf = self.ops.new_dynamic_label();
        let append_tagged = self.ops.new_dynamic_label();
        let append_int32 = self.ops.new_dynamic_label();
        let appended = self.ops.new_dynamic_label();
        dynasm!(self.ops ; .arch x64
            ; cmp Rd(length), DWORD [Rq(receiver) + storage.capacity_byte as i32]
            ; jae =>leaf);
        crate::x86_64::fields::emit_dense_data(&mut self.ops, receiver, base);
        dynasm!(self.ops ; .arch x64
            ; cmp BYTE [Rq(receiver) + numeric.kind_byte as i32], storage.tagged_kind as i8
            ; je =>append_tagged
            ; cmp BYTE [Rq(receiver) + numeric.kind_byte as i32], storage.packed_int32_kind as i8 ; je =>append_int32
            ; cmp BYTE [Rq(receiver) + numeric.kind_byte as i32], numeric.packed_kind as i8
            ; jne =>leaf
        );
        // Packed storage has no set hole bits. The new slot becomes present
        // when the packed prefix is published.
        self.emit_store_numeric_value(value, raw_value, leaf);
        dynasm!(self.ops ; .arch x64
            ; mov r10d, Rd(index) ; movsd [Rq(base) + r10 * 8], xmm15
            ; jmp =>appended
            ; =>append_int32
        );
        self.emit_store_int32_value([base, index, value], raw_value, leaf);
        dynasm!(self.ops ; .arch x64 ; jmp =>appended ; =>append_tagged
        );
        let stored = if raw_value {
            self.box_keyed_int32(value, 11);
            11
        } else {
            value
        };
        dynasm!(self.ops ; .arch x64
            ; mov r10d, Rd(index) ; mov [Rq(base) + r10 * 8], Rq(stored));
        if !raw_value {
            self.emit_element_write_barrier(node, base, index, value, &[receiver, length, base]);
        }
        dynasm!(self.ops ; .arch x64
            ; =>appended
            ; lea r10d, [Rq(length) + 1]
            ; mov DWORD [Rq(receiver) + storage.length_byte as i32], r10d
            ; mov DWORD [Rq(base) + storage.slab_length_from_base], r10d
            ; cmp r10d, DWORD [Rq(receiver) + storage.logical_length_byte as i32]
            ; jbe =>done
            ; mov DWORD [Rq(receiver) + storage.logical_length_byte as i32], r10d
            ; jmp =>done
            ; =>leaf
            ; cmp Rd(length), DWORD [Rq(receiver) + storage.logical_length_byte as i32]
            ; jne =>runtime
        );
        let append_value = if raw_value {
            self.box_keyed_int32(value, length);
            length
        } else {
            value
        };
        let grow = self.ops.new_dynamic_label();
        self.emit_array_push_leaf(node, [receiver, key, append_value], grow, done);
        dynasm!(self.ops ; .arch x64 ; =>grow);
        self.emit_array_push_grow(node, [receiver, key, append_value], runtime, done)?;
        dynasm!(self.ops ; .arch x64
            ; =>in_bounds);
        crate::x86_64::fields::emit_dense_data(&mut self.ops, receiver, base);
        dynasm!(self.ops ; .arch x64
            ; movzx r10d, BYTE [Rq(receiver) + numeric.kind_byte as i32]
            ; cmp r10d, i32::from(storage.packed_int32_kind) ; je =>store_int32
            ; cmp r10d, i32::from(storage.tagged_kind) ; je =>tagged
            ; cmp r10d, i32::from(numeric.holey_kind) ; je =>holey
            ; cmp r10d, i32::from(storage.holey_int32_kind) ; je =>holey_int32
            ; cmp r10d, i32::from(numeric.packed_kind) ; jne =>runtime
        );
        // Packed numeric storage has no hole below its length.
        self.emit_store_numeric_value(value, raw_value, runtime);
        dynasm!(self.ops ; .arch x64 ; jmp =>store_double ; =>holey);
        self.emit_store_numeric_value(value, raw_value, runtime);
        self.emit_hole_bit(numeric, base, index);
        dynasm!(self.ops ; .arch x64 ; jnc =>store_double);
        self.emit_hole_store_permit(storage, receiver, runtime);
        // The length is dead past the bounds check.
        self.emit_fill_hole(numeric, receiver, base, index, length);
        dynasm!(self.ops ; .arch x64
            ; =>store_double
            ; mov r10d, Rd(index) ; movsd [Rq(base) + r10 * 8], xmm15
            ; jmp =>done
            ; =>store_int32
        );
        self.emit_int32_store_guard(value, raw_value, runtime);
        dynasm!(self.ops ; .arch x64 ; =>store_int32_proved);
        self.emit_int32_store_word([base, index, value]);
        dynasm!(self.ops ; .arch x64 ; jmp =>done ; =>holey_int32);
        self.emit_int32_store_guard(value, raw_value, runtime);
        let int32_holes = storage.int32_holes();
        self.emit_hole_bit(int32_holes, base, index);
        dynasm!(self.ops ; .arch x64 ; jnc =>store_int32_proved);
        self.emit_hole_store_permit(storage, receiver, runtime);
        self.emit_fill_hole(int32_holes, receiver, base, index, length);
        dynasm!(self.ops ; .arch x64 ; jmp =>store_int32_proved ; =>tagged);
        self.load_immediate(11, tag::VALUE_HOLE);
        dynasm!(self.ops ; .arch x64
            ; mov r10d, Rd(index) ; cmp [Rq(base) + r10 * 8], r11 ; jne =>store_tagged
        );
        self.emit_hole_store_permit(storage, receiver, runtime);
        dynasm!(self.ops ; .arch x64
            ; =>store_tagged
        );
        let stored = if raw_value {
            self.box_keyed_int32(value, 11);
            11
        } else {
            value
        };
        dynasm!(self.ops ; .arch x64
            ; mov r10d, Rd(index) ; mov [Rq(base) + r10 * 8], Rq(stored));
        if !raw_value {
            self.emit_element_write_barrier(node, base, index, value, &[]);
        }
        let typed_tag = JitTypedArrayStorage::current().type_tag;
        dynasm!(self.ops ; .arch x64
            ; jmp =>done
            ; =>not_array
            ; cmp BYTE [Rq(receiver)], typed_tag as i8 ; jne =>other
        );
        self.emit_keyed_index(key, index, 15, raw_index, runtime);
        self.emit_typed_view_store(
            [receiver, value],
            [length, base, index],
            raw_value,
            runtime,
            done,
        );
        dynasm!(self.ops ; .arch x64 ; =>other);
        Ok(())
    }

    fn emit_check_packed_append_entry(&mut self, node: NodeId, array: u8, index: u8) {
        let storage = JitArrayStorage::current();
        let exit = self.eager_exit(node, crate::graph::ir::DeoptReason::WrongShape);
        self.emit_cell_guard(array, exit);
        dynasm!(self.ops ; .arch x64
            ; cmp BYTE [Rq(array)], storage.type_tag as i8 ; jne =>exit
            ; cmp BYTE [Rq(array) + storage.own_guard_byte as i32], 0 ; jne =>exit);
        self.emit_hole_store_permit(storage, array, exit);
        dynasm!(self.ops ; .arch x64
            ; cmp DWORD [Rq(array) + storage.length_byte as i32], Rd(index) ; jne =>exit
            ; cmp DWORD [Rq(array) + storage.logical_length_byte as i32], Rd(index) ; jne =>exit
            ; movzx r10d, BYTE [Rq(array) + storage.numeric.kind_byte as i32]
            ; test r10d, r10d ; jz >kind
            ; cmp r10d, i32::from(storage.packed_int32_kind) ; jne =>exit
            ; kind:);
    }

    /// The sequential SSA proof supplies the current dense length as the
    /// unboxed index. The collecting path grows that same packed array.
    pub(super) fn emit_store_packed_append(&mut self, node: NodeId) -> Result<(), Unsupported> {
        let assigned = self.allocation.node(node);
        let array = Self::gp(assigned.inputs[0]);
        let index = Self::gp(assigned.inputs[1]);
        let value = Self::gp(assigned.inputs[2]);
        let hint = Self::gp(assigned.inputs[3]);
        let [base, buffer, end, scratch] = assigned.gp_temps[..4].try_into().expect("slab seed");
        let inputs = &self.graph.node(node).inputs;
        let (receiver, stored, bound) = (inputs[0], inputs[2], inputs[3]);
        let args = crate::graph::frame::probe_operands(
            self.graph,
            self.allocation,
            self.slots,
            [receiver, stored, bound],
            self.sp_delta,
        );
        let storage = JitArrayStorage::current();
        let slow = self.ops.new_dynamic_label();
        let done = self.ops.new_dynamic_label();
        dynasm!(self.ops
            ; .arch x64
            ; cmp Rd(index), DWORD [Rq(array) + storage.capacity_byte as i32] ; jae =>slow);
        crate::x86_64::fields::emit_dense_data(&mut self.ops, array, base);
        dynasm!(self.ops ; .arch x64
            ; mov r11d, Rd(value) ; mov r10d, Rd(index) ; mov [Rq(base) + r10 * 8], r11
            ; add r10d, 1
            ; mov DWORD [Rq(base) + storage.slab_length_from_base], r10d
            ; mov DWORD [Rq(array) + storage.length_byte as i32], r10d
            ; mov DWORD [Rq(array) + storage.logical_length_byte as i32], r10d
        );
        dynasm!(self.ops ; .arch x64 ; =>done);
        self.defer(move |codegen| {
            use crate::allocation::LabRegisters;

            let runtime = codegen.ops.new_dynamic_label();
            let barrier = otter_vm::jit::JitGcBarrierLayout::current();
            let max_seed = crate::graph::packed_append::MAX_PACKED_APPEND_SEED as i32;
            dynasm!(codegen.ops ; .arch x64
                ; =>slow
                ; test Rd(index), Rd(index) ; jnz =>runtime
                ; test Rd(hint), Rd(hint) ; jz =>runtime
                ; cmp Rd(hint), max_seed ; ja =>runtime
                ; cmp DWORD [Rq(array) + storage.slab_byte as i32], 0 ; jne =>runtime
                ; test BYTE [Rq(array) + barrier.header_flags_byte as i32], barrier.young_flag as i8
                ; jz =>runtime
                ; mov r10, [r15 + crate::entry::THREAD_OFFSET as i32]
                ; mov r10, [r10 + crate::entry::VM_THREAD_MARKING_FLAG_CELL_OFFSET as i32]
                ; cmp BYTE [r10], 0 ; jne =>runtime);
            crate::x86_64::allocation::emit_seed_packed_slab(
                &mut codegen.ops,
                15,
                [array, hint, value],
                LabRegisters {
                    buffer,
                    candidate: base,
                    end,
                    scratch,
                    size: 11,
                },
                runtime,
            );
            dynasm!(codegen.ops ; .arch x64 ; jmp =>done ; =>runtime);
            codegen.emit_probe_allocation(node, abi::STUB_ARRAY_PUSH_ALLOC, args, None)?;
            dynasm!(codegen.ops ; .arch x64 ; jmp =>done);
            Ok(())
        });
        Ok(())
    }

    fn emit_store_int32_value(
        &mut self,
        [base, index, value]: [u8; 3],
        raw: bool,
        refused: DynamicLabel,
    ) {
        self.emit_int32_store_guard(value, raw, refused);
        self.emit_int32_store_word([base, index, value]);
    }

    fn emit_int32_store_guard(&mut self, value: u8, raw: bool, refused: DynamicLabel) {
        if !raw {
            dynasm!(self.ops ; .arch x64 ; mov r11, Rq(value) ; sar r11, 49 ; cmp r11, -1 ; jne =>refused);
        }
    }

    fn emit_int32_store_word(&mut self, [base, index, value]: [u8; 3]) {
        dynasm!(self.ops ; .arch x64 ; mov r11d, Rd(value) ; mov r10d, Rd(index) ; mov [Rq(base) + r10 * 8], r11);
    }

    fn emit_store_numeric_value(&mut self, value: u8, raw: bool, refused: DynamicLabel) {
        if raw {
            dynasm!(self.ops ; .arch x64 ; cvtsi2sd xmm15, Rd(value));
        } else {
            emit_tagged_number_to_float(&mut self.ops, value, 15, refused);
        }
    }

    pub(super) fn keyed_int32_index(&self, node: NodeId) -> bool {
        let key = self.graph.node(node).inputs[1];
        self.graph.node(key).repr == crate::graph::ir::Repr::Int32
    }

    pub(super) fn emit_keyed_index(
        &mut self,
        key: u8,
        index: u8,
        fp: u8,
        raw_index: bool,
        miss: DynamicLabel,
    ) {
        if raw_index {
            dynasm!(self.ops ; .arch x64 ; mov Rd(index), Rd(key) ; test Rd(index), Rd(index) ; js =>miss);
        } else {
            crate::x86_64::index::emit_number_index(&mut self.ops, key, index, fp, miss);
        }
    }

    pub(super) fn box_keyed_int32(&mut self, key: u8, index: u8) {
        crate::x86_64::values::emit_box_int32(&mut self.ops, key, index, 10);
    }

    /// Prove an in-bounds access at the projected index under the detach
    /// protector. Leave the cached fixed-location base and view kind.
    pub(super) fn emit_fixed_typed_base(
        &mut self,
        receiver: u8,
        [kind, base, index]: [u8; 3],
        refused: DynamicLabel,
    ) {
        let view = JitTypedArrayStorage::current();
        dynasm!(self.ops ; .arch x64
            // The cached base stands for the buffer's liveness and extent
            // only while no buffer was ever detached.
            ; mov Rq(base), [Rq(receiver) + view.data_byte as i32]
            ; test Rq(base), Rq(base) ; jz =>refused
            ; mov r10, [r15 + crate::entry::THREAD_OFFSET as i32]
            ; mov r10, [r10 + crate::entry::VM_THREAD_ARRAY_BUFFER_DETACH_PROTECTOR_CELL_OFFSET as i32]
            ; test r10, r10 ; jz =>refused
            ; cmp BYTE [r10], 0 ; jne =>refused
            ; mov r10d, Rd(index)
            ; cmp QWORD [Rq(receiver) + view.length_byte as i32], r10 ; jbe =>refused
            ; mov Rd(kind), [Rq(receiver) + otter_vm::jit::JIT_MAP_WORD_BYTE as i32]
            ; shr Rd(kind), JitTypedArrayStorage::KIND_SHIFT as i8
        );
    }

    /// Store the Number in `Rq(value)` at `Rd(index)` of the typed view
    /// in `Rq(receiver)`, converted to its element kind: to `stored` when it
    /// stored, else to `refused` with nothing written. `kind` and `base` are
    /// temporaries; r10, r11 and xmm15 are clobbered.
    fn emit_typed_view_store(
        &mut self,
        [receiver, value]: [u8; 2],
        [kind, base, index]: [u8; 3],
        raw_value: bool,
        refused: DynamicLabel,
        stored: DynamicLabel,
    ) {
        let code = |kind: TypedArrayKind| kind as i32;
        let double = self.ops.new_dynamic_label();
        let widen = self.ops.new_dynamic_label();
        let clamped = self.ops.new_dynamic_label();
        let integer = self.ops.new_dynamic_label();
        let float = self.ops.new_dynamic_label();
        self.emit_fixed_typed_base(receiver, [kind, base, index], refused);
        if !raw_value {
            dynasm!(self.ops ; .arch x64
                ; mov r11, Rq(value) ; sar r11, 49 ; cmp r11, -1 ; jne =>double);
        }
        dynasm!(self.ops ; .arch x64
            // An int32: an integer element keeps its low bits.
            ; mov r11d, Rd(value)
            ; cmp Rd(kind), code(TypedArrayKind::Uint32) ; ja =>widen
            ; cmp Rd(kind), code(TypedArrayKind::Uint8Clamped) ; jne =>integer
            ; test r11d, r11d ; js >negative
            ; cmp r11d, 255 ; jle =>clamped
            ; mov r11d, 255 ; jmp =>clamped
            ; negative: ; xor r11d, r11d ; jmp =>clamped
            ; =>widen ; cvtsi2sd xmm15, Rd(value) ; jmp =>float
        );
        if !raw_value {
            dynasm!(self.ops ; .arch x64 ; =>double);
            self.load_immediate(11, tag::NUMBER_TAG);
            dynasm!(self.ops ; .arch x64 ; test Rq(value), r11 ; jz =>refused);
            self.load_immediate(11, tag::DOUBLE_ENCODE_OFFSET);
            dynasm!(self.ops ; .arch x64
            ; neg r11 ; add r11, Rq(value) ; movq xmm15, r11
            ; cmp Rd(kind), code(TypedArrayKind::Uint32) ; ja =>float
            ; cmp Rd(kind), code(TypedArrayKind::Uint8Clamped) ; je =>refused
            // ToInt32 keeps the low bits of the truncated value; NaN, the
            // infinities and magnitudes past 2^63 read the one sentinel.
            ; cvttsd2si r11, xmm15 ; cmp r11, 1 ; jo =>refused
            );
        }
        dynasm!(self.ops ; .arch x64
            // r11d holds the int32 whose low bits the element keeps.
            ; =>integer
            ; cmp Rd(kind), code(TypedArrayKind::Uint8) ; ja >half
            ; =>clamped
            ; mov BYTE [Rq(base) + r10], r11b ; jmp =>stored
            ; half:
            ; cmp Rd(kind), code(TypedArrayKind::Uint16) ; ja >word
            ; mov WORD [Rq(base) + r10 * 2], r11w ; jmp =>stored
            ; word:
            ; mov [Rq(base) + r10 * 4], r11d ; jmp =>stored
            // xmm15 holds the Number; BigInt and half-precision views refuse.
            ; =>float
            ; cmp Rd(kind), code(TypedArrayKind::Float32) ; jne >float64
            ; cvtsd2ss xmm15, xmm15 ; movss [Rq(base) + r10 * 4], xmm15 ; jmp =>stored
            ; float64:
            ; cmp Rd(kind), code(TypedArrayKind::Float64) ; jne =>refused
            ; movsd [Rq(base) + r10 * 8], xmm15 ; jmp =>stored
        );
    }

    /// A name key's store through the code object's keyed table routine:
    /// to `stored` when it stored, else to `missed` with every register as
    /// it was. Only a string, symbol or signed Int32 key is offered.
    fn emit_keyed_table_store(
        &mut self,
        node: NodeId,
        [receiver, key, value]: [u8; 3],
        missed: DynamicLabel,
        stored: DynamicLabel,
    ) {
        use crate::template::x86_64::shared_property::{
            KEYED_STORE_KEY, KEYED_STORE_RECEIVER, KEYED_STORE_VALUE,
        };
        let string_tag = self.view.string_layout.string_type_tag;
        let name = self.ops.new_dynamic_label();
        let cell = self.ops.new_dynamic_label();
        self.load_immediate(10, tag::NOT_CELL_MASK);
        dynasm!(self.ops ; .arch x64
            ; test Rq(key), r10 ; jz =>cell
            // A signed Int32 key names its decimal spelling's atom.
            ; mov r10, Rq(key) ; sar r10, 49 ; cmp r10, -1 ; je =>name ; jmp =>missed
            ; =>cell
            ; cmp BYTE [Rq(key)], string_tag as i8 ; je =>name
            ; cmp BYTE [Rq(key)], otter_vm::symbol::SYMBOL_BODY_TYPE_TAG as i8 ; jne =>missed
            ; =>name
        );
        let live = self.allocation.live_registers(node);
        // The operands may sit in registers the routine's inputs name: park
        // them below the saved registers and load the inputs from there.
        dynasm!(self.ops ; .arch x64
            ; sub rsp, PARKED_BYTES as i32
            ; mov [rsp], Rq(receiver) ; mov [rsp + 8], Rq(key) ; mov [rsp + 16], Rq(value)
        );
        self.sp_delta += PARKED_BYTES;
        let saved = self.emit_save_registers(live) as i32;
        dynasm!(self.ops ; .arch x64
            ; mov Rq(KEYED_STORE_RECEIVER), [rsp + saved]
            ; mov Rq(KEYED_STORE_KEY), [rsp + saved + 8]
            ; mov Rq(KEYED_STORE_VALUE), [rsp + saved + 16]
        );
        crate::template::x86_64::shared_property::emit_call(
            &mut self.ops,
            &mut self.relocations,
            self.routines,
            crate::routines::Routine::KeyedStore,
        );
        dynasm!(self.ops ; .arch x64 ; mov r11, rdx);
        self.emit_restore_registers(live, saved as u32);
        dynasm!(self.ops ; .arch x64
            ; mov Rq(receiver), [rsp] ; mov Rq(key), [rsp + 8] ; mov Rq(value), [rsp + 16]
            ; add rsp, PARKED_BYTES as i32
            ; test r11, r11 ; jz =>stored ; jmp =>missed
        );
        self.sp_delta -= PARKED_BYTES;
    }

    /// Append `Rq(value)` to the Array in `Rq(receiver)` through the VM's
    /// push leaf: to `stored` when it appended, else to `missed` with every
    /// register as it was. The leaf refuses a full storage or a range its
    /// own guards do not admit, and never allocates.
    fn emit_array_push_leaf(
        &mut self,
        node: NodeId,
        [receiver, key, value]: [u8; 3],
        missed: DynamicLabel,
        stored: DynamicLabel,
    ) {
        let leaf = otter_vm::runtime_stubs::ARRAY_PUSH_LEAF;
        let live = self.allocation.live_registers(node);
        dynasm!(self.ops ; .arch x64
            ; sub rsp, PARKED_BYTES as i32
            ; mov [rsp], Rq(receiver) ; mov [rsp + 8], Rq(key) ; mov [rsp + 16], Rq(value)
        );
        self.sp_delta += PARKED_BYTES;
        let saved = self.emit_save_registers(live) as i32;
        dynasm!(self.ops ; .arch x64
            ; mov rsi, [rsp + saved]
            ; mov rdx, [rsp + saved + 16]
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
        dynasm!(self.ops ; .arch x64 ; mov r11, rdx);
        self.emit_restore_registers(live, saved as u32);
        dynasm!(self.ops ; .arch x64
            ; mov Rq(receiver), [rsp] ; mov Rq(key), [rsp + 8] ; mov Rq(value), [rsp + 16]
            ; add rsp, PARKED_BYTES as i32
            ; test r11, r11 ; jz =>stored ; jmp =>missed
        );
        self.sp_delta -= PARKED_BYTES;
    }

    /// The append the inline paths or the push leaf refused: the allocating
    /// push grows the dense storage and appends `Rq(value)` to the Array in
    /// `Rq(receiver)`, leaving the tagged new length in `r10` at `stored`. A
    /// refusal precedes every effect and reaches `missed` with all three
    /// operands as they were; running out of memory may follow a collection,
    /// so it resumes the operation in the lower tier, which reads its
    /// operands from the frame.
    pub(super) fn emit_array_push_grow(
        &mut self,
        node: NodeId,
        [receiver, key, value]: [u8; 3],
        missed: DynamicLabel,
        stored: DynamicLabel,
    ) -> Result<(), Unsupported> {
        use crate::entry::{
            ALLOC_CTX_SAFEPOINT_ID_OFFSET, ALLOC_CTX_SPILL_SLOT_COUNT_OFFSET,
            ALLOC_CTX_SPILL_SLOTS_OFFSET, ALLOC_CTX_STACK_SIZE, ALLOC_CTX_THREAD_OFFSET,
            THREAD_OFFSET,
        };
        let stub = otter_vm::runtime_stubs::ARRAY_PUSH_ALLOC;
        let entry = stub
            .entry_addr()
            .ok_or(Unsupported::OperandShape("keyed append growth entry"))?;
        let oom = self.typed_exit(
            node,
            abi::ExitReason::AllocationMiss,
            abi::ExitAction::Resume,
        );
        self.save_live_homes(node);
        let safepoint = self.stamp_node_safepoint(node)?;
        self.stamp_pc(node);
        dynasm!(self.ops ; .arch x64
            ; sub rsp, PARKED_BYTES as i32
            ; mov [rsp], Rq(receiver) ; mov [rsp + 8], Rq(key) ; mov [rsp + 16], Rq(value)
        );
        self.sp_delta += PARKED_BYTES;
        let bytes = ALLOC_CTX_STACK_SIZE + 16;
        dynasm!(self.ops ; .arch x64 ; sub rsp, bytes as i32);
        self.sp_delta += bytes;
        dynasm!(self.ops ; .arch x64
            ; mov r10, [r15 + THREAD_OFFSET as i32] ; mov [rsp + ALLOC_CTX_THREAD_OFFSET as i32], r10
            ; mov r10, [r14 + abi::NATIVE_FRAME_MACHINE_ROOTS_OFFSET as i32] ; mov [rsp + ALLOC_CTX_SPILL_SLOTS_OFFSET as i32], r10
            ; mov DWORD [rsp + ALLOC_CTX_SAFEPOINT_ID_OFFSET as i32], safepoint as i32
            ; mov WORD [rsp + ALLOC_CTX_SPILL_SLOT_COUNT_OFFSET as i32], self.slots.tagged as i16
            ; mov rdx, [rsp + bytes as i32]
            ; mov rcx, [rsp + bytes as i32 + 16]
            ; mov rdi, rsp ; mov esi, safepoint as i32);
        self.load_immediate(8, tag::VALUE_UNDEFINED);
        crate::x86_64::values::emit_load_runtime_stub(
            &mut self.ops,
            &mut self.relocations,
            entry as u64,
            stub.descriptor,
        );
        crate::x86_64::call_abi::emit_runtime_call(&mut self.ops, stub.descriptor);
        dynasm!(self.ops ; .arch x64
            ; mov [rsp + ALLOC_CTX_STACK_SIZE as i32], rax
            ; mov [rsp + ALLOC_CTX_STACK_SIZE as i32 + 8], rdx);
        self.restore_live_homes(node);
        let not_refused = self.ops.new_dynamic_label();
        let success = self.ops.new_dynamic_label();
        let fatal = self.fatal;
        dynasm!(self.ops ; .arch x64
            ; mov r10, [rsp + ALLOC_CTX_STACK_SIZE as i32]
            ; mov r11, [rsp + ALLOC_CTX_STACK_SIZE as i32 + 8]
            ; add rsp, bytes as i32
            ; test r11, r11 ; jz =>success
            ; cmp r11, abi::NativeResultStatus::SideExit as i32 ; jne =>not_refused
            // Refused before any effect: the parked operands are current.
            ; mov Rq(receiver), [rsp] ; mov Rq(key), [rsp + 8] ; mov Rq(value), [rsp + 16]
            ; add rsp, PARKED_BYTES as i32
            ; jmp =>missed
            ; =>not_refused
            ; add rsp, PARKED_BYTES as i32
            ; cmp r11, abi::NativeResultStatus::OutOfMemory as i32 ; je =>oom
            ; jmp =>fatal
            ; =>success
            ; add rsp, PARKED_BYTES as i32
            ; jmp =>stored
        );
        self.sp_delta -= bytes + PARKED_BYTES;
        Ok(())
    }

    /// Branch to `refused` unless a store into a hole of the Array in
    /// `Rq(receiver)` is an ordinary own addition: no indexed accessor exists
    /// on the realm's element prototypes and the array has no exotic sidecar.
    fn emit_hole_store_permit(
        &mut self,
        storage: JitArrayStorage,
        receiver: u8,
        refused: DynamicLabel,
    ) {
        dynasm!(self.ops ; .arch x64
            ; mov r10, [r15 + crate::entry::THREAD_OFFSET as i32]
            ; mov r10, [r10 + crate::entry::VM_THREAD_ARRAY_INDEX_PROTECTOR_CELL_OFFSET as i32]
            ; cmp BYTE [r10], 0 ; jne =>refused
            ; cmp DWORD [Rq(receiver) + storage.exotic_byte as i32], 0 ; jne =>refused
        );
    }

    /// Clear the set hole bit of `Rd(index)` in the numeric storage at
    /// `Rq(base)` and count the hole filled; the last one makes the storage,
    /// and the cached kind of the Array in `Rq(receiver)`, packed, as the
    /// VM's own store does. Clobbers r10, r11 and `Rq(scratch)`.
    fn emit_fill_hole(
        &mut self,
        holes: JitHoleBitmap,
        receiver: u8,
        base: u8,
        index: u8,
        scratch: u8,
    ) {
        let still_holey = self.ops.new_dynamic_label();
        dynasm!(self.ops ; .arch x64
            ; mov r11d, [Rq(base) + holes.capacity_byte]
            ; lea r11, [Rq(base) + r11 * 8]
            ; mov Rd(scratch), Rd(index)
            ; btr QWORD [r11], Rq(scratch)
            ; sub DWORD [Rq(base) + holes.hole_count_byte], 1
            ; jnz =>still_holey
            ; mov BYTE [Rq(base) + holes.storage_kind_byte], holes.packed_kind as i8
            ; mov BYTE [Rq(receiver) + holes.kind_byte as i32], holes.packed_kind as i8
            ; =>still_holey
        );
    }
}
