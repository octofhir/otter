//! x86-64 generic element loads for a site the optimizer does not
//! specialize.
//!
//! # Contents
//! - [`Codegen::emit_keyed_load`] reads dense arrays, fixed local byte views
//!   and Latin-1 string units inline. A named key probes the keyed table
//!   before entering the runtime.
//!
//! # Invariants
//! - A byte view must pass the same cached-base, detach and bounds guards as a store.
//! - Inline paths read only: an element present in dense storage is an own
//!   data property while the array's own-state guard byte reads zero.
//! - A hole or an index past the dense length reads `undefined` inline
//!   only while the realm's array-index protector holds and the array has
//!   no sidecar. Unresolved loads complete in the runtime.
//! - Both operands stay intact until the result is written; the keyed table
//!   routine neither allocates nor collects.
//!
//! # See also
//! - `crate::graph::arm64::keyed_load` for the same operation on AArch64.
//! - `otter_vm::jit::JitArrayStorage` for the storage this reads.

use dynasmrt::{DynamicLabel, DynasmApi, DynasmLabelApi, dynasm};
use otter_vm::binary::TypedArrayKind;
use otter_vm::jit::{JitArrayStorage, JitTypedArrayStorage};
use otter_vm::value::tag;

use super::{Codegen, CommittedArgument, abi};
use crate::{
    Unsupported,
    graph::ir::{Kind, NodeId, Repr},
};

/// Bytes the table path parks the two operands in.
const PARKED_BYTES: u32 = 16;

impl Codegen<'_> {
    /// Classify the stable array over the exact signed index range. The
    /// later load rereads the backing base and still checks each value.
    fn emit_dense_int32_read_mode(&mut self, node: NodeId) {
        let assigned = self.allocation.node(node);
        let (array, first, trips) = (
            Self::gp(assigned.inputs[0]),
            Self::gp(assigned.inputs[1]),
            Self::gp(assigned.inputs[2]),
        );
        let word_count = self.graph.node(self.graph.node(node).inputs[2]).repr == Repr::Word;
        let destination = Self::gp(assigned.result.expect("dense read mode"));
        let storage = JitArrayStorage::current();
        let fallback = self.ops.new_dynamic_label();
        let done = self.ops.new_dynamic_label();
        self.emit_cell_guard(array, fallback);
        dynasm!(self.ops ; .arch x64
            ; cmp BYTE [Rq(array)], storage.type_tag as i8 ; jne =>fallback
            ; test BYTE [Rq(array) + storage.own_guard_byte as i32], (1 << storage.own_exotic_bit) as i8
            ; jnz =>fallback
            ; test Rd(first), Rd(first) ; js =>fallback
            ; movsxd r10, Rd(first));
        if word_count {
            dynasm!(self.ops ; .arch x64
                ; test Rq(trips), Rq(trips) ; jle =>fallback ; add r10, Rq(trips));
        } else {
            dynasm!(self.ops ; .arch x64
                ; test Rd(trips), Rd(trips) ; jle =>fallback ; movsxd r11, Rd(trips) ; add r10, r11);
        }
        dynasm!(self.ops ; .arch x64
            ; mov r11d, [Rq(array) + storage.length_byte as i32]
            ; cmp r10, r11 ; ja =>fallback
            ; movzx r10d, BYTE [Rq(array) + storage.numeric.kind_byte as i32]
            ; cmp r10d, i32::from(storage.numeric.packed_kind) ; je >direct
            ; cmp r10d, i32::from(storage.packed_int32_kind) ; je >direct
            ; cmp r10d, i32::from(storage.tagged_kind) ; jne =>fallback
            ; direct: ; mov Rd(destination), r10d ; jmp =>done
            ; =>fallback ; xor Rd(destination), Rd(destination) ; =>done);
    }

    /// The guarded read returns an exact Int32 without materializing a
    /// tagged Number. Every miss still owns the original computed read.
    fn emit_load_own_int32_element(&mut self, node: NodeId) {
        let assigned = self.allocation.node(node);
        let Some(&mode) = assigned.inputs.get(2) else {
            return self.emit_general_int32_read(node);
        };
        let (array, index) = (Self::gp(assigned.inputs[0]), Self::gp(assigned.inputs[1]));
        let destination = Self::gp(assigned.result.expect("int32 element"));
        let mode = Self::gp(mode);
        let storage = JitArrayStorage::current();
        let fallback = self.ops.new_dynamic_label();
        let done = self.ops.new_dynamic_label();
        let exit = self.eager_exit(node, crate::graph::ir::DeoptReason::WrongType);
        let word = assigned.gp_temps[1];
        dynasm!(self.ops ; .arch x64
            ; test Rd(mode), Rd(mode) ; jz =>fallback);
        crate::x86_64::fields::emit_dense_data(&mut self.ops, array, 10);
        dynasm!(self.ops ; .arch x64
            ; mov r11d, Rd(index)
            ; cmp Rd(mode), i32::from(storage.numeric.packed_kind) ; jne >word
            ; movsd xmm15, [r10 + r11 * 8]);
        self.emit_exact_element_int32(word, exit);
        dynasm!(self.ops ; .arch x64
            ; mov Rd(destination), Rd(word) ; jmp =>done
            ; word: ; mov r11, [r10 + r11 * 8]
            ; cmp Rd(mode), i32::from(storage.tagged_kind) ; jne >integer
            ; mov r10, r11 ; sar r10, 49 ; cmp r10, -1 ; jne =>fallback
            ; integer: ; mov Rd(destination), r11d ; =>done);
        self.defer(move |codegen| {
            dynasm!(codegen.ops ; .arch x64 ; =>fallback);
            codegen.emit_general_int32_read(node);
            dynasm!(codegen.ops ; .arch x64 ; jmp =>done);
            Ok(())
        });
    }

    fn emit_general_int32_read(&mut self, node: NodeId) {
        let assigned = self.allocation.node(node);
        let (array, index) = (Self::gp(assigned.inputs[0]), Self::gp(assigned.inputs[1]));
        let (base, word) = (assigned.gp_temps[0], assigned.gp_temps[1]);
        let destination = Self::gp(assigned.result.expect("int32 element"));
        let storage = JitArrayStorage::current();
        let numeric = storage.numeric;
        let typed = self.ops.new_dynamic_label();
        let tagged = self.ops.new_dynamic_label();
        let packed = self.ops.new_dynamic_label();
        let packed_int = self.ops.new_dynamic_label();
        let holey_int = self.ops.new_dynamic_label();
        let narrow = self.ops.new_dynamic_label();
        let done = self.ops.new_dynamic_label();
        let exit = self.eager_exit(node, crate::graph::ir::DeoptReason::WrongType);
        self.emit_cell_guard(array, exit);
        dynasm!(self.ops ; .arch x64
            ; cmp BYTE [Rq(array)], storage.type_tag as i8 ; jne =>typed
            ; test BYTE [Rq(array) + storage.own_guard_byte as i32], (1 << storage.own_exotic_bit) as i8 ; jnz =>exit
            ; cmp Rd(index), DWORD [Rq(array) + storage.length_byte as i32] ; jae =>exit);
        crate::x86_64::fields::emit_dense_data(&mut self.ops, array, base);
        dynasm!(self.ops ; .arch x64
            ; movzx r10d, BYTE [Rq(array) + numeric.kind_byte as i32]
            ; cmp r10d, i32::from(storage.packed_int32_kind) ; je =>packed_int
            ; cmp r10d, i32::from(numeric.packed_kind) ; je =>packed
            ; cmp r10d, i32::from(storage.tagged_kind) ; je =>tagged
            ; cmp r10d, i32::from(storage.holey_int32_kind) ; je =>holey_int
            ; cmp r10d, i32::from(numeric.holey_kind) ; jne =>exit);
        self.emit_hole_bit(numeric, base, index);
        dynasm!(self.ops ; .arch x64
            ; jc =>exit
            ; =>packed
            ; mov r10d, Rd(index) ; movsd xmm15, [Rq(base) + r10 * 8] ; jmp =>narrow
            ; =>tagged
            ; mov r10d, Rd(index) ; mov Rq(word), [Rq(base) + r10 * 8]
            ; mov r10, Rq(word) ; sar r10, 49 ; cmp r10, -1 ; jne >boxed_double
            ; mov Rd(destination), Rd(word) ; jmp =>done
            ; boxed_double:);
        super::scalar::conversions::emit_tagged_number_to_float(&mut self.ops, word, 15, exit);
        dynasm!(self.ops ; .arch x64 ; =>narrow);
        self.emit_exact_element_int32(word, exit);
        dynasm!(self.ops ; .arch x64
            ; mov Rd(destination), Rd(word) ; jmp =>done
            ; =>typed
            ; cmp BYTE [Rq(array)], JitTypedArrayStorage::current().type_tag as i8 ; jne =>exit);
        self.emit_fixed_typed_base(array, [word, base, index], exit);
        dynasm!(self.ops ; .arch x64
            ; cmp Rd(word), TypedArrayKind::Uint8Clamped as i32 ; ja =>exit
            ; movzx r11d, BYTE [Rq(base) + r10]
            ; test Rd(word), Rd(word) ; jnz >store
            ; movsx r11d, r11b
            ; store: ; mov Rd(destination), r11d
            ; jmp =>done
            ; =>holey_int);
        self.emit_hole_bit(storage.int32_holes(), base, index);
        dynasm!(self.ops ; .arch x64
            ; jc =>exit
            ; =>packed_int
            ; mov r10d, Rd(index) ; mov Rd(destination), [Rq(base) + r10 * 8]
            ; =>done);
    }

    fn emit_exact_element_int32(&mut self, word: u8, exit: DynamicLabel) {
        dynasm!(self.ops ; .arch x64
            ; cvttsd2si Rd(word), xmm15 ; movq r10, xmm15
            ; cvtsi2sd xmm15, Rd(word) ; movq r11, xmm15
            ; cmp r10, r11 ; jne =>exit);
    }

    pub(super) fn emit_keyed_load(&mut self, node: NodeId) -> Result<bool, Unsupported> {
        if self.graph.node(node).kind == Kind::DenseInt32ReadMode {
            self.emit_dense_int32_read_mode(node);
            return Ok(true);
        }
        if self.graph.node(node).kind == Kind::LoadOwnInt32Element {
            self.emit_load_own_int32_element(node);
            return Ok(true);
        }
        if !matches!(self.graph.node(node).kind, Kind::LoadKeyedCached { .. }) {
            return Ok(false);
        }
        let assigned = self.allocation.node(node);
        let (receiver, key) = (Self::gp(assigned.inputs[0]), Self::gp(assigned.inputs[1]));
        let destination = Self::gp(assigned.result.expect("a keyed load result"));
        let (length, base, index) = (
            assigned.gp_temps[0],
            assigned.gp_temps[1],
            assigned.gp_temps[2],
        );
        let double = assigned.fp_temps[0];
        let raw_index = self.keyed_int32_index(node);
        let storage = JitArrayStorage::current();
        let numeric = storage.numeric;
        let not_array = self.ops.new_dynamic_label();
        let other = self.ops.new_dynamic_label();
        let runtime = self.ops.new_dynamic_label();
        let runtime_boxed = if raw_index {
            self.ops.new_dynamic_label()
        } else {
            runtime
        };
        let done = self.ops.new_dynamic_label();
        let tagged = self.ops.new_dynamic_label();
        let holey = self.ops.new_dynamic_label();
        let packed_int = self.ops.new_dynamic_label();
        let holey_int = self.ops.new_dynamic_label();
        let boxed = self.ops.new_dynamic_label();
        let absent = self.ops.new_dynamic_label();
        self.load_immediate(10, tag::NOT_CELL_MASK);
        dynasm!(self.ops ; .arch x64
            ; test Rq(receiver), r10 ; jnz =>other
            ; cmp BYTE [Rq(receiver)], storage.type_tag as i8 ; jne =>not_array
        );
        // Reject non-indices before the dense guard. A negative integer
        // or a string may name an own slot in the array's property bag.
        self.emit_keyed_index(key, index, double, raw_index, other);
        dynasm!(self.ops ; .arch x64
            ; test BYTE [Rq(receiver) + storage.own_guard_byte as i32], (1 << storage.own_exotic_bit) as i8 ; jne =>runtime
        );
        dynasm!(self.ops ; .arch x64
            ; mov Rd(length), [Rq(receiver) + storage.length_byte as i32]
            ; cmp Rd(length), Rd(index) ; jbe =>absent);
        crate::x86_64::fields::emit_dense_data(&mut self.ops, receiver, base);
        dynasm!(self.ops ; .arch x64
            ; movzx r10d, BYTE [Rq(receiver) + numeric.kind_byte as i32]
            ; cmp r10d, i32::from(storage.packed_int32_kind) ; je =>packed_int
            ; cmp r10d, i32::from(storage.tagged_kind) ; je =>tagged
            ; cmp r10d, i32::from(numeric.holey_kind) ; je =>holey
            ; cmp r10d, i32::from(storage.holey_int32_kind) ; je =>holey_int
            ; cmp r10d, i32::from(numeric.packed_kind) ; jne =>runtime
            // Packed numeric storage has no hole below its length.
            ; mov r10d, Rd(index) ; movsd Rx(double), [Rq(base) + r10 * 8]
            ; jmp =>boxed
            ; =>holey
        );
        self.emit_hole_bit(numeric, base, index);
        dynasm!(self.ops ; .arch x64
            ; jc =>absent
            ; mov r10d, Rd(index) ; movsd Rx(double), [Rq(base) + r10 * 8]
            ; =>boxed
        );
        self.emit_box_float64(node, destination, double);
        dynasm!(self.ops ; .arch x64
            ; jmp =>done
            ; =>holey_int);
        self.emit_hole_bit(storage.int32_holes(), base, index);
        dynasm!(self.ops ; .arch x64
            ; jc =>absent
            ; =>packed_int
            ; mov r10d, Rd(index) ; mov r11d, [Rq(base) + r10 * 8]);
        crate::x86_64::values::emit_box_int32(&mut self.ops, 11, destination, 10);
        dynasm!(self.ops ; .arch x64
            ; jmp =>done
            ; =>tagged
            ; mov r10d, Rd(index) ; mov r10, [Rq(base) + r10 * 8]
        );
        self.load_immediate(11, tag::VALUE_HOLE);
        dynasm!(self.ops ; .arch x64
            ; cmp r10, r11 ; je =>absent
            ; mov Rq(destination), r10 ; jmp =>done
            // No own element at the index: with no index key anywhere on the
            // realm's default chain and no sidecar to replace the array's
            // prototype, the ordinary [[Get]] answers `undefined`.
            ; =>absent
            ; mov r10, [r15 + crate::entry::THREAD_OFFSET as i32]
            ; mov r10, [r10 + crate::entry::VM_THREAD_ARRAY_INDEX_PROTECTOR_CELL_OFFSET as i32]
            ; cmp BYTE [r10], 0 ; jne =>runtime
            ; cmp DWORD [Rq(receiver) + storage.exotic_byte as i32], 0 ; jne =>runtime
        );
        self.load_immediate(destination, tag::VALUE_UNDEFINED);
        dynasm!(self.ops ; .arch x64
            ; jmp =>done
            ; =>not_array
            ; cmp BYTE [Rq(receiver)], JitTypedArrayStorage::current().type_tag as i8
            ; jne =>other
        );
        self.emit_keyed_index(key, index, double, raw_index, other);
        self.emit_fixed_typed_base(receiver, [length, base, index], other);
        dynasm!(self.ops ; .arch x64
            ; cmp Rd(length), TypedArrayKind::Uint8Clamped as i32 ; ja =>other
            ; movzx r11d, BYTE [Rq(base) + r10]
            ; test Rd(length), Rd(length) ; jnz >boxed_byte
            ; movsx r11d, r11b
            ; boxed_byte:
        );
        crate::x86_64::values::emit_box_int32(&mut self.ops, 11, destination, 10);
        dynasm!(self.ops ; .arch x64 ; jmp =>done ; =>other);
        // A string's Latin-1 unit at an Int32 index is its shared one-unit
        // string.
        let not_string = self.ops.new_dynamic_label();
        crate::x86_64::string_unit::emit_unit_string_load(
            &mut self.ops,
            &mut self.relocations,
            self.view,
            [receiver, key],
            [index, base],
            raw_index,
            destination,
            not_string,
        );
        dynasm!(self.ops ; .arch x64 ; jmp =>done ; =>not_string);
        let boxed_key = if raw_index {
            self.box_keyed_int32(key, index);
            index
        } else {
            key
        };
        self.emit_keyed_table_load(
            node,
            [receiver, boxed_key],
            destination,
            runtime_boxed,
            done,
            !raw_index,
        );
        dynasm!(self.ops ; .arch x64 ; =>runtime);
        if raw_index {
            self.box_keyed_int32(key, index);
            dynasm!(self.ops ; .arch x64 ; =>runtime_boxed);
        }
        self.emit_committed_call(
            node,
            abi::STUB_JIT_LOAD_ELEMENT,
            &[
                CommittedArgument::Value(receiver),
                CommittedArgument::Value(boxed_key),
            ],
            Some(destination),
        )?;
        dynasm!(self.ops ; .arch x64 ; =>done);
        Ok(true)
    }

    /// A name key's load through the code object's keyed table routine: the
    /// value in `Rq(destination)` and on to `loaded` on a hit, else to
    /// `missed` with every register as it was. Only a string, symbol or
    /// signed Int32 key is offered.
    fn emit_keyed_table_load(
        &mut self,
        node: NodeId,
        [receiver, key]: [u8; 2],
        destination: u8,
        missed: DynamicLabel,
        loaded: DynamicLabel,
        fixed_probe_inputs: bool,
    ) {
        use crate::template::x86_64::shared_property::{KEYED_LOAD_KEY, KEYED_LOAD_RECEIVER};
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
        if fixed_probe_inputs {
            let probe = super::super::registers::X86_64.keyed_load_probe;
            use crate::template::x86_64::shared_property::{PROBE_KEYED_RESULT, PROBE_STATUS};
            debug_assert_eq!((receiver, key), (probe.receiver, probe.key));
            debug_assert_eq!((receiver, key), (KEYED_LOAD_RECEIVER, KEYED_LOAD_KEY));
            debug_assert_eq!(probe.clobbers, [PROBE_KEYED_RESULT]);
            let declined = self.ops.new_dynamic_label();
            crate::template::x86_64::shared_property::emit_call(
                &mut self.ops,
                &mut self.relocations,
                self.routines,
                crate::routines::Routine::ProbeKeyedLoad,
            );
            dynasm!(self.ops ; .arch x64
                ; test Rq(PROBE_STATUS), Rq(PROBE_STATUS) ; jnz =>declined
                ; mov Rq(destination), Rq(PROBE_KEYED_RESULT)
                ; jmp =>loaded
                ; =>declined
            );
        }
        let live = self.allocation.live_registers(node);
        // The operands may sit in registers the routine's inputs name: park
        // them below the saved registers and load the inputs from there.
        dynasm!(self.ops ; .arch x64
            ; sub rsp, PARKED_BYTES as i32
            ; mov [rsp], Rq(receiver) ; mov [rsp + 8], Rq(key)
        );
        self.sp_delta += PARKED_BYTES;
        let saved = self.emit_save_registers(live) as i32;
        dynasm!(self.ops ; .arch x64
            ; mov Rq(KEYED_LOAD_RECEIVER), [rsp + saved]
            ; mov Rq(KEYED_LOAD_KEY), [rsp + saved + 8]
        );
        crate::template::x86_64::shared_property::emit_call(
            &mut self.ops,
            &mut self.relocations,
            self.routines,
            crate::routines::Routine::KeyedLoad,
        );
        dynasm!(self.ops ; .arch x64 ; mov r10, rax ; mov r11, rdx);
        self.emit_restore_registers(live, saved as u32);
        dynasm!(self.ops ; .arch x64
            ; mov Rq(receiver), [rsp] ; mov Rq(key), [rsp + 8]
            ; add rsp, PARKED_BYTES as i32
        );
        self.sp_delta -= PARKED_BYTES;
        dynasm!(self.ops ; .arch x64
            ; test r11, r11 ; jnz =>missed
            ; mov Rq(destination), r10 ; jmp =>loaded
        );
    }
}
