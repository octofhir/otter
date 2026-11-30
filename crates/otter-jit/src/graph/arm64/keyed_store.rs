//! Generic element stores for a site the optimizer does not specialize.
//!
//! # Contents
//! - [`Codegen::emit_store_keyed_cached`] stores into an Array's dense
//!   storage of any kind inline, appends at its length inline into tagged
//!   or packed numeric storage with room and through the VM's push leaf
//!   otherwise, stores a
//!   Number into a typed view of any non-BigInt kind inline, a name key
//!   through the code object's keyed table routine, and every other store in
//!   the runtime.
//!
//! # Invariants
//! - Every guard precedes the one store; a failed guard has written nothing
//!   and takes the next path, never a deopt.
//! - A hole is written only while the realm's array-index accessor protector
//!   holds and the array has no exotic sidecar: no setter, proxy or exotic
//!   own state can then observe the addition.
//! - A store into numeric storage fills its hole as the VM does: the bit is
//!   cleared and counted, and the last one makes the storage packed. A
//!   tagged cell value takes the element write barrier.
//! - An append is an ordinary own addition under the same permit as a
//!   hole store. It completes without allocating inline only into tagged or packed
//!   numeric storage whose dense prefix is the whole length and below its
//!   capacity, a tagged value taking the element write barrier and a numeric
//!   one stored as its double over a clear hole bit, before the Array's dense
//!   length, its slab's length and its `length` move together; the push leaf completes
//!   any other append within the storage's capacity and its own dense-range
//!   guards, and the allocating push grows a full storage at a safepoint.
//! - A typed view is stored into inline only through its cached element
//!   base while the detach protector holds, at an int32 index below its
//!   length, and with a value that is already a Number: the conversion to
//!   the element runs no user code, and the store is the whole effect.
//! - The keyed table routine neither allocates nor collects; the runtime
//!   operation grows storage and records the site's feedback.
//!
//! # See also
//! - [`super::Codegen::emit_store_element`] for the speculative store.
//! - `otter_vm::jit::JitArrayStorage` for the storage this reads.

use super::{
    Codegen, CommittedArgument, DETACH_PROTECTOR, DOUBLE_OFFSET, DynamicLabel, INT32_TAG_SHIFT,
    NUMBER_TAG, NodeId, RelocationTarget, THREAD_OFFSET, VALUE_HOLE, VM_THREAD_GC_HEAP_OFFSET, abi,
    emit_load_symbol_u64,
};
use crate::Unsupported;
use crate::entry::{
    ALLOC_CTX_SAFEPOINT_ID_OFFSET, ALLOC_CTX_SPILL_SLOT_COUNT_OFFSET, ALLOC_CTX_SPILL_SLOTS_OFFSET,
    ALLOC_CTX_STACK_SIZE, ALLOC_CTX_THREAD_OFFSET, VM_THREAD_ARRAY_INDEX_PROTECTOR_CELL_OFFSET,
};
use crate::graph::regalloc::Location;
use dynasmrt::{DynasmApi, DynasmLabelApi, dynasm};
use otter_vm::binary::TypedArrayKind;
use otter_vm::jit::{JitArrayStorage, JitHoleBitmap, JitTypedArrayStorage};
use otter_vm::native_abi::{ExitAction, ExitReason};

/// Bytes the slow path parks the three operands in.
const PARKED_BYTES: u32 = 32;

impl Codegen<'_> {
    /// `X(receiver)[X(key)] = X(value)`; `length` and `base` are temporaries.
    pub(super) fn emit_store_keyed_cached(
        &mut self,
        node: NodeId,
        [receiver, key, value]: [u8; 3],
        [length, base, index]: [u8; 3],
    ) -> Result<(), Unsupported> {
        let raw_index = self.keyed_int32_index(node);
        let raw_value =
            self.graph.node(self.graph.node(node).inputs[2]).repr == crate::graph::ir::Repr::Int32;
        let storage = JitArrayStorage::current();
        let numeric = storage.numeric;
        let other = self.ops.new_dynamic_label();
        let runtime = self.ops.new_dynamic_label();
        let runtime_boxed = if raw_index || raw_value {
            self.ops.new_dynamic_label()
        } else {
            runtime
        };
        let done = self.ops.new_dynamic_label();
        let tagged = self.ops.new_dynamic_label();
        let holey = self.ops.new_dynamic_label();
        let store_int32 = self.ops.new_dynamic_label();
        let store_int32_proved = self.ops.new_dynamic_label();
        let holey_int32 = self.ops.new_dynamic_label();
        let store_double = self.ops.new_dynamic_label();
        let store_tagged = self.ops.new_dynamic_label();
        let in_bounds = self.ops.new_dynamic_label();
        let not_array = self.ops.new_dynamic_label();
        dynasm!(self.ops
            ; .arch aarch64
            ; tst X(receiver), #0xfffe_0000_0000_0007
            ; b.ne =>other
            ; ldrb w17, [X(receiver)]
            ; cmp w17, u32::from(storage.type_tag)
            ; b.ne =>not_array
        );
        if !raw_index {
            dynasm!(self.ops ; .arch aarch64
                ; tst X(key), #0xfffe_0000_0000_0007 ; b.eq =>other);
        }
        dynasm!(self.ops ; .arch aarch64
            ; ldrb w17, [X(receiver), storage.own_guard_byte]
            ; cbnz w17, =>runtime
        );
        self.emit_keyed_index(key, index, 31, raw_index, runtime);
        dynasm!(self.ops
            ; .arch aarch64
            ; ldr W(length), [X(receiver), storage.length_byte]
            ; cmp W(length), W(index)
            ; b.hi =>in_bounds
            ; b.ne =>runtime
        );
        // A key at the length appends: inline into tagged storage whose
        // dense prefix is its whole length while it has room, else through
        // the push leaf.
        self.emit_hole_store_permit(storage, receiver, runtime);
        let leaf = self.ops.new_dynamic_label();
        let append_tagged = self.ops.new_dynamic_label();
        let append_int32 = self.ops.new_dynamic_label();
        let appended = self.ops.new_dynamic_label();
        dynasm!(self.ops
            ; .arch aarch64
            ; ldr w17, [X(receiver), storage.logical_length_byte]
            ; cmp w17, W(length)
            ; b.ne =>leaf
            ; ldr w17, [X(receiver), storage.capacity_byte]
            ; cmp W(length), w17
            ; b.hs =>leaf
            ; ldr X(base), [X(receiver), storage.base_byte]
            ; ldrb w17, [X(receiver), numeric.kind_byte]
            ; cmp w17, u32::from(storage.tagged_kind)
            ; b.eq =>append_tagged
            ; cmp w17, u32::from(storage.packed_int32_kind) ; b.eq =>append_int32
            ; cmp w17, u32::from(numeric.packed_kind)
            ; b.ne =>leaf
        );
        // Packed storage has no set hole bits. The new slot becomes present
        // when the packed prefix is published.
        self.emit_store_numeric_value(value, raw_value, leaf);
        dynasm!(self.ops
            ; .arch aarch64
            ; str d31, [X(base), W(index), uxtw #3]
            ; b =>appended
            ; =>append_int32
        );
        self.emit_store_int32_value([base, index, value], raw_value, leaf);
        dynasm!(self.ops ; .arch aarch64 ; b =>appended ; =>append_tagged
        );
        let stored = if raw_value {
            self.box_keyed_int32(value, 17);
            17
        } else {
            value
        };
        dynasm!(self.ops ; .arch aarch64 ; str X(stored), [X(base), W(index), uxtw #3]);
        if !raw_value {
            self.emit_element_write_barrier(node, base, index, value, &[receiver, length, base]);
        }
        dynasm!(self.ops
            ; .arch aarch64
            ; =>appended
            ; add w16, WSP(length), #1
            ; str w16, [X(receiver), storage.length_byte]
            ; stur w16, [X(base), storage.slab_length_from_base]
            ; str w16, [X(receiver), storage.logical_length_byte]
            ; b =>done
            ; =>leaf
        );
        let append_value = if raw_value {
            self.box_keyed_int32(value, length);
            length
        } else {
            value
        };
        let grow = self.ops.new_dynamic_label();
        self.emit_array_push_leaf(node, [receiver, key, append_value], grow, done);
        dynasm!(self.ops ; .arch aarch64 ; =>grow);
        self.emit_array_push_grow(node, [receiver, key, append_value], runtime, done)?;
        dynasm!(self.ops
            ; .arch aarch64
            ; =>in_bounds
            ; ldr X(base), [X(receiver), storage.base_byte]
            ; ldrb w17, [X(receiver), numeric.kind_byte]
            ; cmp w17, u32::from(storage.packed_int32_kind) ; b.eq =>store_int32
            ; cmp w17, u32::from(storage.tagged_kind)
            ; b.eq =>tagged
            ; cmp w17, u32::from(numeric.holey_kind)
            ; b.eq =>holey
            ; cmp w17, u32::from(storage.holey_int32_kind)
            ; b.eq =>holey_int32
            ; cmp w17, u32::from(numeric.packed_kind)
            ; b.ne =>runtime
        );
        // Packed numeric storage has no hole below its length.
        self.emit_store_numeric_value(value, raw_value, runtime);
        dynasm!(self.ops ; .arch aarch64 ; b =>store_double ; =>holey);
        self.emit_store_numeric_value(value, raw_value, runtime);
        self.emit_hole_bit(numeric, base, index);
        dynasm!(self.ops ; .arch aarch64 ; b.eq =>store_double);
        self.emit_hole_store_permit(storage, receiver, runtime);
        // The length is dead past the bounds check.
        self.emit_fill_hole(numeric, receiver, base, index, length);
        dynasm!(self.ops
            ; .arch aarch64
            ; =>store_double
            ; str d31, [X(base), W(index), uxtw #3]
            ; b =>done
            ; =>store_int32
        );
        self.emit_int32_store_guard(value, raw_value, runtime);
        dynasm!(self.ops ; .arch aarch64 ; =>store_int32_proved);
        self.emit_int32_store_word([base, index, value]);
        dynasm!(self.ops ; .arch aarch64 ; b =>done ; =>holey_int32);
        self.emit_int32_store_guard(value, raw_value, runtime);
        let int32_holes = storage.int32_holes();
        self.emit_hole_bit(int32_holes, base, index);
        dynasm!(self.ops ; .arch aarch64 ; b.eq =>store_int32_proved);
        self.emit_hole_store_permit(storage, receiver, runtime);
        self.emit_fill_hole(int32_holes, receiver, base, index, length);
        dynasm!(self.ops ; .arch aarch64 ; b =>store_int32_proved ; =>tagged);
        self.load_immediate(17, VALUE_HOLE);
        dynasm!(self.ops
            ; .arch aarch64
            ; ldr x16, [X(base), W(index), uxtw #3]
            ; cmp x16, x17
            ; b.ne =>store_tagged
        );
        self.emit_hole_store_permit(storage, receiver, runtime);
        dynasm!(self.ops
            ; .arch aarch64
            ; =>store_tagged
        );
        let stored = if raw_value {
            self.box_keyed_int32(value, 17);
            17
        } else {
            value
        };
        dynasm!(self.ops ; .arch aarch64 ; str X(stored), [X(base), W(index), uxtw #3]);
        if !raw_value {
            self.emit_element_write_barrier(node, base, index, value, &[]);
        }
        dynasm!(self.ops
            ; .arch aarch64
            ; b =>done
            ; =>not_array
            ; cmp w17, u32::from(JitTypedArrayStorage::current().type_tag)
            ; b.ne =>other
        );
        self.emit_keyed_index(key, index, 31, raw_index, runtime);
        self.emit_typed_view_store(
            [receiver, value],
            [length, base, index],
            raw_value,
            runtime,
            done,
        );
        dynasm!(self.ops ; .arch aarch64 ; =>other);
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
        dynasm!(self.ops ; .arch aarch64 ; =>runtime);
        if raw_index {
            self.box_keyed_int32(key, index);
        }
        if raw_value {
            self.box_keyed_int32(value, length);
        }
        if raw_index || raw_value {
            dynasm!(self.ops ; .arch aarch64 ; =>runtime_boxed);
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
        dynasm!(self.ops ; .arch aarch64 ; =>done);
        Ok(())
    }

    pub(super) fn emit_check_packed_append_entry(&mut self, node: NodeId, array: u8, index: u8) {
        let storage = JitArrayStorage::current();
        let exit = self.eager_exit(node, super::DeoptReason::WrongShape);
        self.emit_cell_receiver(array, exit);
        dynasm!(self.ops ; .arch aarch64
            ; ldrb w16, [X(array)] ; cmp w16, u32::from(storage.type_tag) ; b.ne =>exit
            ; ldrb w16, [X(array), storage.own_guard_byte] ; cbnz w16, =>exit);
        self.emit_hole_store_permit(storage, array, exit);
        dynasm!(self.ops ; .arch aarch64
            ; ldr w16, [X(array), storage.length_byte] ; cmp w16, W(index) ; b.ne =>exit
            ; ldr w16, [X(array), storage.logical_length_byte] ; cmp w16, W(index) ; b.ne =>exit
            ; ldrb w16, [X(array), storage.numeric.kind_byte] ; cbz w16, >kind
            ; cmp w16, u32::from(storage.packed_int32_kind) ; b.ne =>exit
            ; kind:);
    }

    /// The sequential SSA proof supplies the current dense length as the
    /// unboxed index. The collecting path grows that same packed array.
    pub(super) fn emit_store_packed_append(
        &mut self,
        node: NodeId,
        string_copy: bool,
    ) -> Result<(), Unsupported> {
        let assigned = self.allocation.node(node);
        let array = Self::gp(assigned.inputs[0]);
        let index = Self::gp(assigned.inputs[1]);
        let value = Self::gp(assigned.inputs[2]);
        let base = assigned.gp_temps[0];
        let bounded_copy = string_copy.then(|| {
            (
                Self::gp(assigned.inputs[3]),
                Self::gp(assigned.inputs[4]),
                [base, assigned.gp_temps[1], assigned.gp_temps[2]],
                Self::gp(assigned.result.expect("string append step")),
            )
        });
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
        if let Some((bound, source, temps, step)) = bounded_copy {
            let scalar = self.ops.new_dynamic_label();
            self.emit_string_append_batch([array, index, bound, source], temps, step, scalar, done);
            dynasm!(self.ops ; .arch aarch64 ; =>scalar);
        }
        dynasm!(self.ops
            ; .arch aarch64
            ; ldr w16, [X(array), storage.capacity_byte]
            ; cmp W(index), w16 ; b.hs =>slow
            ; ldr X(base), [X(array), storage.base_byte]
            ; mov w16, W(value) ; str x16, [X(base), W(index), uxtw #3]
            ; add w16, WSP(index), #1
            ; stur w16, [X(base), storage.slab_length_from_base]
            ; str w16, [X(array), storage.length_byte]
            ; str w16, [X(array), storage.logical_length_byte]
        );
        if let Some((_, _, _, step)) = bounded_copy {
            dynasm!(self.ops ; .arch aarch64 ; mov W(step), 1);
        }
        dynasm!(self.ops ; .arch aarch64 ; =>done);
        self.defer(move |codegen| {
            dynasm!(codegen.ops ; .arch aarch64 ; =>slow);
            codegen.emit_probe_allocation(node, abi::STUB_ARRAY_PUSH_ALLOC, args, None)?;
            if let Some((_, _, _, step)) = bounded_copy {
                dynasm!(codegen.ops ; .arch aarch64 ; mov W(step), 1);
            }
            dynasm!(codegen.ops ; .arch aarch64 ; b =>done);
            Ok(())
        });
        Ok(())
    }

    /// Copy a bounded immutable source span before publishing its packed slots.
    /// Every refusal precedes the budget debit and both destination writes.
    fn emit_string_append_batch(
        &mut self,
        [array, index, bound, source]: [u8; 4],
        [base, end, bytes]: [u8; 3],
        step: u8,
        scalar: DynamicLabel,
        done: DynamicLabel,
    ) {
        let storage = JitArrayStorage::current();
        let string = self.view.string_layout;
        let maximum = u32::from(crate::graph::packed_append::MAX_STRING_COPY_STEP);
        let ready = self.ops.new_dynamic_label();
        let wide = self.ops.new_dynamic_label();
        let publish = self.ops.new_dynamic_label();

        dynasm!(self.ops ; .arch aarch64
            ; sub W(end), W(bound), W(index)
            ; mov w16, maximum ; cmp W(end), w16 ; csel W(end), W(end), w16, ls
            ; cmp WSP(end), #1 ; b.ls =>scalar
            ; add W(end), W(end), W(index)
            ; ldr w16, [X(array), storage.capacity_byte]
            ; cmp W(end), w16 ; b.hi =>scalar
            ; ldrb W(bytes), [X(source), string.string_repr_byte]
            ; cmp WSP(bytes), u32::from(string.seq_latin1_tag) ; b.eq =>ready
            ; cmp WSP(bytes), u32::from(string.seq_flat_tag) ; b.ne =>scalar
            ; =>ready);

        crate::arm64::emit_load_backedge_fuel_cell(
            &mut self.ops,
            &mut self.relocations,
            16,
            self.view.backedge_fuel_cell,
        );
        dynasm!(self.ops ; .arch aarch64
            ; ldr x17, [x16]
            ; sub x17, x17, W(end), uxtw
            ; adds x17, x17, W(index), uxtw ; b.lt =>scalar
            // The original back edge still charges the final step.
            ; add x17, x17, #1 ; str x17, [x16]
            ; cmp WSP(bytes), u32::from(string.seq_flat_tag)
            ; add XSP(bytes), XSP(source), string.string_body_size
            ; ldr X(base), [X(array), storage.base_byte]
            ; mov w16, W(index)
            ; b.eq =>wide
            ; byte_copy:
            ; ldrb w17, [X(bytes), W(16), uxtw]
            ; str x17, [X(base), W(16), uxtw #3]
            ; add w16, w16, #1 ; cmp w16, W(end) ; b.lo <byte_copy
            ; b =>publish
            ; =>wide
            ; wide_copy:
            ; ldrh w17, [X(bytes), W(16), uxtw #1]
            ; str x17, [X(base), W(16), uxtw #3]
            ; add w16, w16, #1 ; cmp w16, W(end) ; b.lo <wide_copy
            ; =>publish
            ; stur W(end), [X(base), storage.slab_length_from_base]
            ; str W(end), [X(array), storage.length_byte]
            ; str W(end), [X(array), storage.logical_length_byte]
            ; sub W(step), W(end), W(index) ; b =>done);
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
            dynasm!(self.ops ; .arch aarch64 ; asr x16, X(value), #49 ; cmn x16, #1 ; b.ne =>refused);
        }
    }

    fn emit_int32_store_word(&mut self, [base, index, value]: [u8; 3]) {
        dynasm!(self.ops ; .arch aarch64 ; mov w16, W(value) ; str x16, [X(base), W(index), uxtw #3]);
    }

    fn emit_store_numeric_value(&mut self, value: u8, raw: bool, refused: DynamicLabel) {
        if raw {
            dynasm!(self.ops ; .arch aarch64 ; scvtf d31, W(value));
        } else {
            self.emit_tagged_to_float(value, 31, refused);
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
            dynasm!(self.ops ; .arch aarch64 ; mov W(index), W(key) ; tbnz W(index), #31, =>miss);
        } else {
            crate::arm64::index::emit_number_index(&mut self.ops, key, index, fp, miss);
        }
    }

    pub(super) fn box_keyed_int32(&mut self, key: u8, index: u8) {
        dynasm!(self.ops ; .arch aarch64 ; mov W(index), W(key));
        crate::template::arm64::values::emit_box_int32(&mut self.ops, index, 16);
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
        dynasm!(self.ops
            ; .arch aarch64
            // The cached base stands for the buffer's liveness and extent
            // only while no buffer was ever detached.
            ; ldr X(base), [X(receiver), view.data_byte]
            ; cbz X(base), =>refused
            ; ldr x16, [x20, THREAD_OFFSET]
            ; ldr x16, [x16, DETACH_PROTECTOR]
            ; cbz x16, =>refused
            ; ldrb w16, [x16]
            ; cbnz w16, =>refused
            ; ldr X(kind), [X(receiver), view.length_byte]
            ; cmp XSP(kind), W(index), uxtw
            ; b.ls =>refused
            ; ldr W(kind), [X(receiver), otter_vm::jit::JIT_MAP_WORD_BYTE]
            ; lsr W(kind), W(kind), JitTypedArrayStorage::KIND_SHIFT
        );
    }

    /// Store the Number in `X(value)` at `W(index)` of the typed view in
    /// `X(receiver)`, converted to its element kind: to `stored` when it
    /// stored, else to `refused` with nothing written. `kind` and `base` are
    /// temporaries; `x16`, `x17` and `d31` are clobbered.
    fn emit_typed_view_store(
        &mut self,
        [receiver, value]: [u8; 2],
        [kind, base, index]: [u8; 3],
        raw_value: bool,
        refused: DynamicLabel,
        stored: DynamicLabel,
    ) {
        let code = |kind: TypedArrayKind| kind as u32;
        let double = self.ops.new_dynamic_label();
        let widen = self.ops.new_dynamic_label();
        let clamped = self.ops.new_dynamic_label();
        let integer = self.ops.new_dynamic_label();
        let half = self.ops.new_dynamic_label();
        let word = self.ops.new_dynamic_label();
        let float = self.ops.new_dynamic_label();
        let float64 = self.ops.new_dynamic_label();
        self.emit_fixed_typed_base(receiver, [kind, base, index], refused);
        if !raw_value {
            dynasm!(self.ops ; .arch aarch64
                ; asr x16, X(value), INT32_TAG_SHIFT ; cmn x16, 1 ; b.ne =>double);
        }
        dynasm!(self.ops ; .arch aarch64
            // An int32: an integer element keeps its low bits.
            ; mov w16, W(value)
            ; cmp WSP(kind), code(TypedArrayKind::Uint32)
            ; b.hi =>widen
            ; cmp WSP(kind), code(TypedArrayKind::Uint8Clamped)
            ; b.ne =>integer
            ; cmp w16, #0
            ; csel w16, wzr, w16, lt
            ; mov w17, #255
            ; cmp w16, w17
            ; csel w16, w17, w16, gt
            ; b =>clamped
            ; =>widen
            ; scvtf d31, W(value)
            ; b =>float
        );
        if !raw_value {
            dynasm!(self.ops ; .arch aarch64
                    ; =>double
                ; tst X(value), NUMBER_TAG
                ; b.eq =>refused
            );
            self.load_immediate(17, DOUBLE_OFFSET);
            dynasm!(self.ops
                ; .arch aarch64
                ; sub x16, X(value), x17
                ; fmov d31, x16
                ; cmp WSP(kind), code(TypedArrayKind::Uint32)
                ; b.hi =>float
                ; cmp WSP(kind), code(TypedArrayKind::Uint8Clamped)
                ; b.ne >modular
                // §7.1.12 ToUint8Clamp of a double: round half to even, NaN and
                // negatives to 0, saturated to 255.
                ; fcvtnu w16, d31
                ; mov w17, #255
                ; cmp w16, w17
                ; csel w16, w17, w16, hi
                ; b =>clamped
                ; modular:
            );
            if crate::arm64::has_javascript_conversion() {
                crate::arm64::emit_fjcvtzs(&mut self.ops, 31, 16);
                dynasm!(self.ops ; .arch aarch64 ; b =>integer);
            } else {
                dynasm!(self.ops ; .arch aarch64 ; b =>refused);
            }
        }
        dynasm!(self.ops
            ; .arch aarch64
            ; =>clamped
            ; strb w16, [X(base), W(index), uxtw]
            ; b =>stored
            // `w16` holds the int32 whose low bits the element keeps.
            ; =>integer
            ; cmp WSP(kind), code(TypedArrayKind::Uint8)
            ; b.hi =>half
            ; strb w16, [X(base), W(index), uxtw]
            ; b =>stored
            ; =>half
            ; cmp WSP(kind), code(TypedArrayKind::Uint16)
            ; b.hi =>word
            ; strh w16, [X(base), W(index), uxtw #1]
            ; b =>stored
            ; =>word
            ; str w16, [X(base), W(index), uxtw #2]
            ; b =>stored
            // `d31` holds the Number; BigInt and half-precision views refuse.
            ; =>float
            ; cmp WSP(kind), code(TypedArrayKind::Float32)
            ; b.ne =>float64
            ; fcvt s31, d31
            ; str s31, [X(base), W(index), uxtw #2]
            ; b =>stored
            ; =>float64
            ; cmp WSP(kind), code(TypedArrayKind::Float64)
            ; b.ne =>refused
            ; str d31, [X(base), W(index), uxtw #3]
            ; b =>stored
        );
    }

    /// A name key's store through the code object's keyed table routine:
    /// to `stored` when it stored, else to `missed` with every register as
    /// it was. Only a string, symbol or nonnegative Int32 key is offered.
    fn emit_keyed_table_store(
        &mut self,
        node: NodeId,
        [receiver, key, value]: [u8; 3],
        missed: DynamicLabel,
        stored: DynamicLabel,
    ) {
        use crate::template::arm64::shared_property::{
            KEYED_STORE_KEY, KEYED_STORE_RECEIVER, KEYED_STORE_VALUE,
        };
        let string_tag = self.view.string_layout.string_type_tag;
        let name = self.ops.new_dynamic_label();
        let cell = self.ops.new_dynamic_label();
        dynasm!(self.ops
            ; .arch aarch64
            ; tst X(key), #0xfffe_0000_0000_0007
            ; b.eq =>cell
            // A nonnegative Int32 key names its decimal spelling's atom.
            ; asr x16, X(key), #49
            ; cmn x16, #1
            ; b.ne =>missed
            ; tbz W(key), #31, =>name
            ; b =>missed
            ; =>cell
            ; ldrb w16, [X(key)]
            ; cmp w16, u32::from(string_tag)
            ; b.eq =>name
            ; cmp w16, u32::from(otter_vm::symbol::SYMBOL_BODY_TYPE_TAG)
            ; b.ne =>missed
            ; =>name
        );
        let live = self.allocation.node(node).live_registers.clone();
        // The operands may sit in registers the routine's inputs name: park
        // them below the saved registers and load the inputs from there.
        dynasm!(self.ops
            ; .arch aarch64
            ; sub sp, sp, PARKED_BYTES
            ; str X(receiver), [sp]
            ; str X(key), [sp, #8]
            ; str X(value), [sp, #16]
        );
        let saved = self.emit_save_registers(&live);
        dynasm!(self.ops
            ; .arch aarch64
            ; ldr X(KEYED_STORE_RECEIVER), [sp, saved]
            ; ldr X(KEYED_STORE_KEY), [sp, saved + 8]
            ; ldr X(KEYED_STORE_VALUE), [sp, saved + 16]
        );
        crate::template::arm64::shared_property::emit_call(
            &mut self.ops,
            &mut self.relocations,
            self.routines,
            crate::routines::Routine::KeyedStore,
        );
        dynasm!(self.ops ; .arch aarch64 ; mov x17, x1);
        self.emit_restore_registers(&live, saved);
        dynasm!(self.ops
            ; .arch aarch64
            ; ldr X(receiver), [sp]
            ; ldr X(key), [sp, #8]
            ; ldr X(value), [sp, #16]
            ; add sp, sp, PARKED_BYTES
            ; cbz x17, =>stored
            ; b =>missed
        );
    }

    /// Append `X(value)` to the Array in `X(receiver)` through the VM's push
    /// leaf: to `stored` when it appended, else to `missed` with every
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
        let live = self.allocation.node(node).live_registers.clone();
        dynasm!(self.ops
            ; .arch aarch64
            ; sub sp, sp, PARKED_BYTES
            ; str X(receiver), [sp]
            ; str X(key), [sp, #8]
            ; str X(value), [sp, #16]
        );
        let saved = self.emit_save_registers(&live);
        dynasm!(self.ops
            ; .arch aarch64
            ; ldr x1, [sp, saved]
            ; ldr x2, [sp, saved + 16]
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
        dynasm!(self.ops ; .arch aarch64 ; blr x16 ; mov x17, x1);
        self.emit_restore_registers(&live, saved);
        dynasm!(self.ops
            ; .arch aarch64
            ; ldr X(receiver), [sp]
            ; ldr X(key), [sp, #8]
            ; ldr X(value), [sp, #16]
            ; add sp, sp, PARKED_BYTES
            ; cbz x17, =>stored
            ; b =>missed
        );
    }

    /// The append the inline paths or the push leaf refused: the allocating
    /// push grows the dense storage and appends `X(value)` to the Array in
    /// `X(receiver)`, leaving the tagged new length in `x16` at `stored`. A
    /// refusal (a sidecar, a non-dense tail, the protector) precedes every
    /// effect and reaches `missed` with all three operands as they were.
    /// Running out of memory may follow a collection, so it resumes the
    /// operation in the lower tier, which reads its operands from the frame.
    pub(super) fn emit_array_push_grow(
        &mut self,
        node: NodeId,
        [receiver, key, value]: [u8; 3],
        missed: DynamicLabel,
        stored: DynamicLabel,
    ) -> Result<(), Unsupported> {
        let stub = otter_vm::runtime_stubs::ARRAY_PUSH_ALLOC;
        let entry = stub
            .entry_addr()
            .ok_or(Unsupported::OperandShape("keyed append growth entry"))?;
        let oom = self.typed_exit(node, ExitReason::AllocationMiss, ExitAction::Resume);
        let live = self.allocation.node(node).live_homes.clone();
        for &(location, home) in &live {
            if !matches!(home, Location::Constant(_)) {
                self.emit_move(location, home);
            }
        }
        let safepoint = self.stamp_node_safepoint(node)?;
        self.load_word32(16, self.graph.outer_pc(node));
        dynasm!(self.ops
            ; .arch aarch64
            ; str w16, [x21, crate::entry::NATIVE_FRAME_PC_OFFSET]
            ; sub sp, sp, PARKED_BYTES
            ; str X(receiver), [sp]
            ; str X(key), [sp, #8]
            ; str X(value), [sp, #16]
        );
        self.sp_delta += PARKED_BYTES;
        let bytes = ALLOC_CTX_STACK_SIZE + 16;
        dynasm!(self.ops ; .arch aarch64 ; sub sp, sp, bytes);
        self.sp_delta += bytes;
        self.load_word32(1, safepoint);
        self.load_word32(9, self.slots.tagged);
        self.load_immediate(4, otter_vm::value::tag::VALUE_UNDEFINED);
        dynasm!(self.ops
            ; .arch aarch64
            ; ldr x10, [x20, THREAD_OFFSET] ; str x10, [sp, ALLOC_CTX_THREAD_OFFSET]
            ; ldr x10, [x21, abi::NATIVE_FRAME_MACHINE_ROOTS_OFFSET]
            ; str x10, [sp, ALLOC_CTX_SPILL_SLOTS_OFFSET]
            ; str w1, [sp, ALLOC_CTX_SAFEPOINT_ID_OFFSET]
            ; strh w9, [sp, ALLOC_CTX_SPILL_SLOT_COUNT_OFFSET]
            ; ldr x2, [sp, bytes]
            ; ldr x3, [sp, bytes + 16]
            ; mov x0, sp
        );
        crate::template::arm64::values::emit_load_runtime_stub(
            &mut self.ops,
            &mut self.relocations,
            16,
            entry as u64,
            stub.descriptor,
        );
        dynasm!(self.ops ; .arch aarch64 ; blr x16 ; stp x0, x1, [sp, ALLOC_CTX_STACK_SIZE as i32]);
        for &(location, home) in &live {
            self.emit_move(home, location);
        }
        let refused = self.ops.new_dynamic_label();
        let not_refused = self.ops.new_dynamic_label();
        let success = self.ops.new_dynamic_label();
        let oom = self.cond_target(oom);
        let fatal = self.cond_target(self.fatal);
        dynasm!(self.ops
            ; .arch aarch64
            ; ldp x16, x17, [sp, ALLOC_CTX_STACK_SIZE as i32]
            ; add sp, sp, bytes
            ; cbz x17, =>success
            ; cmp x17, abi::NativeResultStatus::SideExit as u32
            ; b.ne =>not_refused
            ; =>refused
            // Refused before any effect: the parked operands are current.
            ; ldr X(receiver), [sp]
            ; ldr X(key), [sp, #8]
            ; ldr X(value), [sp, #16]
            ; add sp, sp, PARKED_BYTES
            ; b =>missed
            ; =>not_refused
            ; add sp, sp, PARKED_BYTES
            ; cmp x17, abi::NativeResultStatus::OutOfMemory as u32
            ; b.eq =>oom
            ; b =>fatal
            ; =>success
            ; add sp, sp, PARKED_BYTES
            ; b =>stored
        );
        self.sp_delta -= bytes + PARKED_BYTES;
        Ok(())
    }

    /// Branch to `refused` unless a store into a hole of the Array in
    /// `X(receiver)` is an ordinary own addition: no indexed accessor exists
    /// on the realm's element prototypes and the array has no exotic sidecar.
    fn emit_hole_store_permit(
        &mut self,
        storage: JitArrayStorage,
        receiver: u8,
        refused: DynamicLabel,
    ) {
        dynasm!(self.ops
            ; .arch aarch64
            ; ldr x16, [x20, THREAD_OFFSET]
            ; ldr x16, [x16, VM_THREAD_ARRAY_INDEX_PROTECTOR_CELL_OFFSET]
            ; ldrb w16, [x16]
            ; cbnz w16, =>refused
            ; ldr w16, [X(receiver), storage.exotic_byte]
            ; cbnz w16, =>refused
        );
    }

    /// Clear the set hole bit of `W(index)` in the numeric storage at
    /// `X(base)` and count the hole filled; the last one makes the storage,
    /// and the cached kind of the Array in `X(receiver)`, packed, as the
    /// VM's own store does. Clobbers `x16`, `x17` and `X(scratch)`.
    fn emit_fill_hole(
        &mut self,
        holes: JitHoleBitmap,
        receiver: u8,
        base: u8,
        index: u8,
        scratch: u8,
    ) {
        let still_holey = self.ops.new_dynamic_label();
        let (capacity, count, storage_kind) = (
            holes.capacity_byte,
            holes.hole_count_byte,
            holes.storage_kind_byte,
        );
        dynasm!(self.ops
            ; .arch aarch64
            ; ldur w16, [X(base), capacity]
            ; add x16, X(base), x16, lsl #3
            ; lsr w17, W(index), #6
            ; add x16, x16, x17, lsl #3
            ; ldr x17, [x16]
            // The shift reads the index's low six bits: its bit in the word.
            ; mov X(scratch), #1
            ; lsl X(scratch), X(scratch), X(index)
            ; bic x17, x17, X(scratch)
            ; str x17, [x16]
            ; ldur w16, [X(base), count]
            ; subs w16, w16, #1
            ; stur w16, [X(base), count]
            ; b.ne =>still_holey
            ; mov w16, u32::from(holes.packed_kind)
            ; sturb w16, [X(base), storage_kind]
            ; strb w16, [X(receiver), holes.kind_byte]
            ; =>still_holey
        );
    }
}
