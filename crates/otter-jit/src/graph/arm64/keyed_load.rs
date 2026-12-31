//! Generic element loads for a site the optimizer does not specialize.
//!
//! # Contents
//! - [`Codegen::emit_load_keyed_cached`] reads dense arrays, fixed local byte
//!   views and Latin-1 string units inline. A named key probes the keyed
//!   table before entering the runtime.
//!
//! # Invariants
//! - A byte view must pass the same cached-base, detach and bounds guards as a store.
//! - Inline paths read only: an element present in dense storage is an own
//!   data property while the array's own-state guard byte reads zero.
//! - A hole or an index past the dense length reads `undefined` inline
//!   only while the realm's array-index protector holds and the array has
//!   no sidecar: no index key then exists on the default prototype chain.
//!   Unresolved loads complete in the runtime, which walks the prototype
//!   chain, runs accessors and records the site's feedback.
//! - Both operands stay intact until the result is written; the keyed table
//!   routine neither allocates nor collects.
//!
//! # See also
//! - [`super::keyed_store`] for the generic keyed store.
//! - `otter_vm::jit::JitArrayStorage` for the storage this reads.

use super::{
    Codegen, CommittedArgument, DynamicLabel, NodeId, Repr, THREAD_OFFSET, VALUE_HOLE,
    VALUE_UNDEFINED, abi,
};
use crate::Unsupported;
use crate::arm64::array::emit_dense_base;
use crate::entry::VM_THREAD_ARRAY_INDEX_PROTECTOR_CELL_OFFSET;
use dynasmrt::{DynasmApi, DynasmLabelApi, dynasm};
use otter_vm::binary::TypedArrayKind;
use otter_vm::jit::{JitArrayStorage, JitTypedArrayStorage};

/// Bytes the table path parks the two operands in.
const PARKED_BYTES: u32 = 16;

impl Codegen<'_> {
    /// Classify the stable array over the exact signed index range. The
    /// later load rereads the backing base and still checks each value.
    pub(super) fn emit_dense_int32_read_mode(&mut self, node: NodeId) {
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
        self.emit_cell_receiver(array, fallback);
        dynasm!(self.ops ; .arch aarch64
            ; ldrb w16, [X(array)] ; cmp w16, u32::from(storage.type_tag) ; b.ne =>fallback
            ; ldrb w16, [X(array), storage.own_guard_byte]
            ; tbnz w16, storage.own_exotic_bit, =>fallback
            ; tbnz W(first), #31, =>fallback);
        if word_count {
            dynasm!(self.ops ; .arch aarch64
                ; cmp XSP(trips), #0 ; b.le =>fallback
                ; add x17, XSP(trips), W(first), sxtw);
        } else {
            dynasm!(self.ops ; .arch aarch64
                ; cmp WSP(trips), #0 ; b.le =>fallback
                ; sxtw x17, W(trips) ; add x17, x17, W(first), sxtw);
        }
        dynasm!(self.ops ; .arch aarch64
            ; ldr w16, [X(array), storage.length_byte]
            ; cmp x17, x16 ; b.hi =>fallback
            ; ldrb w16, [X(array), storage.numeric.kind_byte]
            ; cmp w16, u32::from(storage.numeric.packed_kind) ; b.eq >direct
            ; cmp w16, u32::from(storage.packed_int32_kind) ; b.eq >direct
            ; cmp w16, u32::from(storage.tagged_kind) ; b.ne =>fallback
            ; direct: ; mov W(destination), w16 ; b =>done
            ; =>fallback ; mov W(destination), wzr ; =>done);
    }

    /// The guarded read returns an exact Int32 without materializing a
    /// tagged Number. Every miss still owns the original computed read.
    pub(super) fn emit_load_own_int32_element(&mut self, node: NodeId) {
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
        let exit = self.eager_exit(node, super::DeoptReason::WrongType);
        dynasm!(self.ops ; .arch aarch64
            ; cbz W(mode), =>fallback
        );
        emit_dense_base(&mut self.ops, array, 16);
        dynasm!(self.ops ; .arch aarch64
            ; cmp WSP(mode), u32::from(storage.numeric.packed_kind) ; b.ne >word
            ; ldr d31, [x16, W(index), uxtw #3]
            ; fjcvtzs w17, d31 ; b.ne =>exit
            ; mov W(destination), w17 ; b =>done
            ; word:
            ; ldr x17, [x16, W(index), uxtw #3]
            ; cmp WSP(mode), u32::from(storage.tagged_kind) ; b.ne >integer
            ; asr x16, x17, #49 ; cmn x16, #1 ; b.ne =>fallback
            ; integer: ; mov W(destination), w17 ; =>done);
        self.defer(move |codegen| {
            dynasm!(codegen.ops ; .arch aarch64 ; =>fallback);
            codegen.emit_general_int32_read(node);
            dynasm!(codegen.ops ; .arch aarch64 ; b =>done);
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
        let exit = self.eager_exit(node, super::DeoptReason::WrongType);
        self.emit_cell_receiver(array, exit);
        dynasm!(self.ops ; .arch aarch64
            ; ldrb w17, [X(array)] ; cmp w17, u32::from(storage.type_tag)
            ; b.ne =>typed
            ; ldrb w17, [X(array), storage.own_guard_byte]
            ; tbnz w17, storage.own_exotic_bit, =>exit
            ; ldr w16, [X(array), storage.length_byte]
            ; cmp w16, W(index) ; b.ls =>exit
        );
        emit_dense_base(&mut self.ops, array, base);
        dynasm!(self.ops ; .arch aarch64
            ; ldrb w17, [X(array), numeric.kind_byte]
            ; cmp w17, u32::from(storage.packed_int32_kind) ; b.eq =>packed_int
            ; cmp w17, u32::from(numeric.packed_kind) ; b.eq =>packed
            ; cmp w17, u32::from(storage.tagged_kind) ; b.eq =>tagged
            ; cmp w17, u32::from(storage.holey_int32_kind) ; b.eq =>holey_int
            ; cmp w17, u32::from(numeric.holey_kind) ; b.ne =>exit);
        self.emit_hole_bit(numeric, base, index);
        dynasm!(self.ops ; .arch aarch64
            ; b.ne =>exit
            ; =>packed
            ; ldr d31, [X(base), W(index), uxtw #3] ; b =>narrow
            ; =>tagged
            ; ldr X(word), [X(base), W(index), uxtw #3]
            ; asr x16, X(word), #49 ; cmn x16, #1 ; b.ne >boxed_double
            ; mov W(destination), W(word) ; b =>done
            ; boxed_double:);
        self.emit_tagged_to_float(word, 31, exit);
        dynasm!(self.ops ; .arch aarch64
            ; =>narrow
            // Z is set only for an exact signed conversion, excluding -0.
            ; fjcvtzs W(word), d31 ; b.ne =>exit
            ; mov W(destination), W(word) ; b =>done
            ; =>typed
            ; cmp w17, u32::from(JitTypedArrayStorage::current().type_tag) ; b.ne =>exit);
        self.emit_fixed_typed_base(array, [word, base, index], exit);
        dynasm!(self.ops ; .arch aarch64
            ; cmp WSP(word), TypedArrayKind::Uint8Clamped as u32 ; b.hi =>exit
            ; ldrb W(destination), [X(base), W(index), uxtw]
            ; cbnz W(word), =>done
            ; sxtb W(destination), W(destination)
            ; b =>done
            ; =>holey_int);
        self.emit_hole_bit(storage.int32_holes(), base, index);
        dynasm!(self.ops ; .arch aarch64
            ; b.ne =>exit
            ; =>packed_int
            ; ldr X(destination), [X(base), W(index), uxtw #3]
            ; =>done);
    }

    /// `X(destination)` = `X(receiver)[X(key)]`; `length` and `base` are
    /// temporaries, `double` a floating temporary.
    pub(super) fn emit_load_keyed_cached(
        &mut self,
        node: NodeId,
        [receiver, key]: [u8; 2],
        [length, base, index]: [u8; 3],
        double: u8,
        destination: u8,
    ) -> Result<(), Unsupported> {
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
        dynasm!(self.ops
            ; .arch aarch64
            ; tst X(receiver), #0xfffe_0000_0000_0007
            ; b.ne =>other
            ; ldrb w17, [X(receiver)]
            ; cmp w17, u32::from(storage.type_tag)
            ; b.ne =>not_array
        );
        // Reject non-indices before the dense guard. A negative integer
        // or a string may name an own slot in the array's property bag.
        self.emit_keyed_index(key, index, double, raw_index, other);
        dynasm!(self.ops ; .arch aarch64
            ; ldrb w17, [X(receiver), storage.own_guard_byte]
            ; tbnz w17, storage.own_exotic_bit, =>runtime
        );
        dynasm!(self.ops
            ; .arch aarch64
            ; ldr W(length), [X(receiver), storage.length_byte]
            ; cmp W(length), W(index)
            ; b.ls =>absent
        );
        emit_dense_base(&mut self.ops, receiver, base);
        dynasm!(self.ops ; .arch aarch64
            ; ldrb w17, [X(receiver), numeric.kind_byte]
            ; cmp w17, u32::from(storage.packed_int32_kind) ; b.eq =>packed_int
            ; cmp w17, u32::from(storage.tagged_kind)
            ; b.eq =>tagged
            ; cmp w17, u32::from(numeric.holey_kind)
            ; b.eq =>holey
            ; cmp w17, u32::from(storage.holey_int32_kind)
            ; b.eq =>holey_int
            ; cmp w17, u32::from(numeric.packed_kind)
            ; b.ne =>runtime
            // Packed numeric storage has no hole below its length.
            ; ldr D(double), [X(base), W(index), uxtw #3]
            ; b =>boxed
            ; =>holey
        );
        self.emit_hole_bit(numeric, base, index);
        dynasm!(self.ops
            ; .arch aarch64
            ; b.ne =>absent
            ; ldr D(double), [X(base), W(index), uxtw #3]
            ; =>boxed
        );
        self.emit_box_float64(double, destination);
        dynasm!(self.ops
            ; .arch aarch64
            ; b =>done
            ; =>holey_int);
        self.emit_hole_bit(storage.int32_holes(), base, index);
        dynasm!(self.ops ; .arch aarch64
            ; b.ne =>absent
            ; =>packed_int
            ; ldr X(destination), [X(base), W(index), uxtw #3]);
        crate::template::arm64::values::emit_box_int32(&mut self.ops, destination, 16);
        dynasm!(self.ops ; .arch aarch64
            ; b =>done
            ; =>tagged
            ; ldr x16, [X(base), W(index), uxtw #3]
        );
        self.load_immediate(17, VALUE_HOLE);
        dynasm!(self.ops
            ; .arch aarch64
            ; cmp x16, x17
            ; b.eq =>absent
            ; mov X(destination), x16
            ; b =>done
            // No own element at the index: with no index key anywhere on the
            // realm's default chain and no sidecar to replace the array's
            // prototype, the ordinary [[Get]] answers `undefined`.
            ; =>absent
            ; ldr x16, [x20, THREAD_OFFSET]
            ; ldr x16, [x16, VM_THREAD_ARRAY_INDEX_PROTECTOR_CELL_OFFSET]
            ; ldrb w16, [x16]
            ; cbnz w16, =>runtime
            ; ldr w16, [X(receiver), storage.exotic_byte]
            ; cbnz w16, =>runtime
        );
        self.load_immediate(destination, VALUE_UNDEFINED);
        dynasm!(self.ops
            ; .arch aarch64
            ; b =>done
            ; =>not_array
            ; cmp w17, u32::from(JitTypedArrayStorage::current().type_tag)
            ; b.ne =>other
        );
        self.emit_keyed_index(key, index, double, raw_index, other);
        self.emit_fixed_typed_base(receiver, [length, base, index], other);
        dynasm!(self.ops ; .arch aarch64
            ; cmp WSP(length), TypedArrayKind::Uint8Clamped as u32
            ; b.hi =>other
            ; ldrb W(destination), [X(base), W(index), uxtw]
            ; cbnz W(length), >boxed_byte
            ; sxtb W(destination), W(destination)
            ; boxed_byte:
        );
        crate::template::arm64::values::emit_box_int32(&mut self.ops, destination, 16);
        dynasm!(self.ops ; .arch aarch64 ; b =>done ; =>other);
        // A string's Latin-1 unit at an Int32 index is its shared one-unit
        // string.
        let not_string = self.ops.new_dynamic_label();
        crate::arm64::string_unit::emit_unit_string_load(
            &mut self.ops,
            &mut self.relocations,
            self.view,
            [receiver, key],
            [index, base],
            raw_index,
            destination,
            not_string,
        );
        dynasm!(self.ops ; .arch aarch64 ; b =>done ; =>not_string);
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
        dynasm!(self.ops ; .arch aarch64 ; =>runtime);
        if raw_index {
            self.box_keyed_int32(key, index);
            dynasm!(self.ops ; .arch aarch64 ; =>runtime_boxed);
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
        dynasm!(self.ops ; .arch aarch64 ; =>done);
        Ok(())
    }

    /// A name key's load through the code object's keyed table routine:
    /// the value in `X(destination)` and on to `loaded` on a hit, else to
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
        use crate::template::arm64::shared_property::{KEYED_LOAD_KEY, KEYED_LOAD_RECEIVER};
        let string_tag = self.view.string_layout.string_type_tag;
        let name = self.ops.new_dynamic_label();
        let cell = self.ops.new_dynamic_label();
        dynasm!(self.ops
            ; .arch aarch64
            ; tst X(key), #0xfffe_0000_0000_0007
            ; b.eq =>cell
            // A signed Int32 key names its decimal spelling's atom.
            ; asr x16, X(key), #49
            ; cmn x16, #1
            ; b.eq =>name
            ; b =>missed
            ; =>cell
            ; ldrb w16, [X(key)]
            ; cmp w16, u32::from(string_tag)
            ; b.eq =>name
            ; cmp w16, u32::from(otter_vm::symbol::SYMBOL_BODY_TYPE_TAG)
            ; b.ne =>missed
            ; =>name
        );
        if fixed_probe_inputs {
            let probe = super::super::registers::AARCH64.keyed_load_probe;
            use crate::template::arm64::shared_property::{
                PROBE_KEYED_LOAD_CLOBBERS, PROBE_KEYED_RESULT,
            };
            debug_assert_eq!((receiver, key), (probe.receiver, probe.key));
            debug_assert_eq!((receiver, key), (KEYED_LOAD_RECEIVER, KEYED_LOAD_KEY));
            debug_assert_eq!(probe.clobbers, PROBE_KEYED_LOAD_CLOBBERS);
            use crate::template::arm64::shared_property::PROBE_KEYED_SITE;
            let declined = self.ops.new_dynamic_label();
            let shared = self.ops.new_dynamic_label();
            // The site's slot address rides in the probe's result word: its
            // own cache first, which the shared table's hits fill.
            match self.element_site_slot(node) {
                Some((slot, target)) => crate::template::arm64::values::emit_load_symbol_u64(
                    &mut self.ops,
                    &mut self.relocations,
                    PROBE_KEYED_SITE,
                    slot,
                    target,
                ),
                None => dynasm!(self.ops ; .arch aarch64 ; mov X(PROBE_KEYED_SITE), xzr),
            }
            crate::arm64::property_actions::emit_keyed_site_cache_load(
                &mut self.ops,
                self.view,
                [receiver, key],
                PROBE_KEYED_SITE,
                [11, 13, 14, 15],
                PROBE_KEYED_RESULT,
                shared,
            );
            dynasm!(self.ops
                ; .arch aarch64
                ; mov X(destination), X(PROBE_KEYED_RESULT)
                ; b =>loaded
                ; =>shared
            );
            crate::template::arm64::shared_property::emit_call(
                &mut self.ops,
                &mut self.relocations,
                self.routines,
                crate::routines::Routine::ProbeKeyedLoad,
            );
            dynasm!(self.ops
                ; .arch aarch64
                ; cbnz x17, =>declined
                ; mov X(destination), X(PROBE_KEYED_RESULT)
                ; b =>loaded
                ; =>declined
            );
        }
        let live = self.allocation.live_registers(node);
        // The operands may sit in registers the routine's inputs name: park
        // them below the saved registers and load the inputs from there.
        dynasm!(self.ops
            ; .arch aarch64
            ; sub sp, sp, PARKED_BYTES
            ; stp X(receiver), X(key), [sp]
        );
        let saved = self.emit_save_registers(live);
        dynasm!(self.ops
            ; .arch aarch64
            ; ldr X(KEYED_LOAD_RECEIVER), [sp, saved]
            ; ldr X(KEYED_LOAD_KEY), [sp, saved + 8]
        );
        crate::template::arm64::shared_property::emit_call(
            &mut self.ops,
            &mut self.relocations,
            self.routines,
            crate::routines::Routine::KeyedLoad,
        );
        dynasm!(self.ops
            ; .arch aarch64
            ; mov x16, x0
            ; mov x17, x1
        );
        self.emit_restore_registers(live, saved);
        dynasm!(self.ops
            ; .arch aarch64
            ; ldp X(receiver), X(key), [sp]
            ; add sp, sp, PARKED_BYTES
            ; cbnz x17, =>missed
            ; mov X(destination), x16
            ; b =>loaded
        );
    }
}
