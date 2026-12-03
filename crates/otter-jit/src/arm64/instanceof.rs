//! `OrdinaryHasInstance` (§7.3.22) in AArch64 generated code, shared by the
//! baseline and optimizing tiers.
//!
//! # Contents
//! - [`emit_routine`] — the shared bounded `OrdinaryHasInstance` walk.
//! - [`emit_cached_receiver`] — the inline proof for one direct receiver shape.
//!
//! - A native target's permanent data prototype feeds the same receiver walk.
//!   Its live callable flags must still permit the ordinary handler.
//!
//! # Invariants
//! - A site's weak cell pairs a default ordinary target with its prototype
//!   and, after a successful first link, an immutable ordinary receiver
//!   shape. The VM clears the pair before mutation of the closure and
//!   relocates or clears its weak references during collection.
//! - The receiver's map word identifies the ordinary shape without a second
//!   type test. Opaque links and nonordinary targets use the committed path.
//!
//! # See also
//! - `otter_vm::closure` owns the closure layout and named-lookup byte.
//! - `crate::graph` and `crate::template` consume the same native routine.

use dynasmrt::{DynamicLabel, DynasmApi, DynasmLabelApi, aarch64::Assembler, dynasm};
use otter_vm::JitCompileSnapshot;
use otter_vm::jit::{
    JIT_INSTANCEOF_CELL_PROTOTYPE_OFFSET, JIT_INSTANCEOF_CELL_RECEIVER_SHAPE_OFFSET,
    JIT_INSTANCEOF_CELL_TARGET_OFFSET, JIT_MAP_WORD_BYTE,
};
use otter_vm::object::ShapeState;

use crate::artifact::relocation::RelocationCapture;
use crate::graph::INSTANCEOF_CHAIN_BOUND;
use crate::template::arm64::values::{CellTest, emit_cell_test};

/// Routine input: the value `instanceof` tests.
pub(crate) const ROUTINE_VALUE: u8 = 9;
/// Routine input: the target.
pub(crate) const ROUTINE_TARGET: u8 = 10;

/// Routine input: the weak site cell address, or zero.
pub(crate) const ROUTINE_CACHE: u8 = 8;

/// A hit jumps to the corresponding boolean outcome. Uses only x16/x17.
/// The caller proves that `cache` is an address-stable site cell.
pub(crate) fn emit_cached_receiver(
    ops: &mut Assembler,
    cache: u8,
    string_map: u32,
    [value, target]: [u8; 2],
    [yes, no, miss]: [DynamicLabel; 3],
) {
    dynasm!(ops ; .arch aarch64
        ; ldr x17, [X(cache), JIT_INSTANCEOF_CELL_TARGET_OFFSET]
        ; cmp X(target), x17 ; b.ne =>miss);
    emit_cell_test(ops, value, CellTest::IsNotCell, no);
    dynasm!(ops ; .arch aarch64
        ; cbz X(value), =>miss
        ; ldr w17, [X(cache), JIT_INSTANCEOF_CELL_RECEIVER_SHAPE_OFFSET]
        ; ldr w16, [X(value), JIT_MAP_WORD_BYTE]
        ; cmp w16, w17 ; b.eq =>yes
        ; cmp w16, string_map ; b.eq =>no
        ; b =>miss);
}

/// Returns `x17 == 0` with the boolean in `x16`, or `x17 != 0` for
/// a case the caller completes in the runtime. Writes `x11`–`x17`.
pub(crate) fn emit_routine(
    ops: &mut Assembler,
    _relocations: &mut RelocationCapture,
    view: &JitCompileSnapshot,
) -> crate::routines::RoutineOffsets {
    let entry = ops.offset().0;
    let [yes, no, miss] = [
        ops.new_dynamic_label(),
        ops.new_dynamic_label(),
        ops.new_dynamic_label(),
    ];
    let validate = ops.new_dynamic_label();
    dynasm!(ops ; .arch aarch64 ; cbz X(ROUTINE_CACHE), =>validate);
    emit_cached_receiver(
        ops,
        ROUTINE_CACHE,
        view.string_layout.map_atom_word as u32,
        [ROUTINE_VALUE, ROUTINE_TARGET],
        [yes, no, validate],
    );
    dynasm!(ops ; .arch aarch64 ; =>validate);
    emit_ordinary_has_instance(ops, view, [yes, no, miss]);
    dynasm!(ops ; .arch aarch64 ; =>yes);
    crate::template::arm64::values::emit_load_u64(ops, 16, crate::entry::VALUE_TRUE);
    dynasm!(ops ; .arch aarch64 ; mov x17, xzr ; ret ; =>no);
    crate::template::arm64::values::emit_load_u64(ops, 16, crate::entry::VALUE_FALSE);
    dynasm!(ops ; .arch aarch64 ; mov x17, xzr ; ret ; =>miss ; movz x17, 1 ; ret);
    crate::routines::RoutineOffsets {
        entry,
        second: entry,
    }
}

fn emit_ordinary_has_instance(
    ops: &mut Assembler,
    view: &JitCompileSnapshot,
    [yes, no, miss]: [DynamicLabel; 3],
) {
    let [cache, value, target] = [ROUTINE_CACHE, ROUTINE_VALUE, ROUTINE_TARGET];
    let [cage, rare, prototype, cursor, budget] = [11, 12, 13, 14, 15];
    let layout = view.closure_call_layout;
    let step = ops.new_dynamic_label();
    let not_object = ops.new_dynamic_label();
    let proved = ops.new_dynamic_label();
    let validate = ops.new_dynamic_label();
    let closure_target = ops.new_dynamic_label();
    let native = view.native_call_layout;
    let symbols_absent = ops.new_dynamic_label();
    let matched = ops.new_dynamic_label();
    if view.cage_base == 0 || layout.prototype_byte == 0 {
        dynasm!(ops ; .arch aarch64 ; b =>miss);
    } else {
        dynasm!(ops ; .arch aarch64
            ; cbz X(cache), =>validate
            ; ldr x17, [X(cache), JIT_INSTANCEOF_CELL_TARGET_OFFSET]
            ; cmp X(target), x17 ; b.ne =>validate
            ; ldr X(prototype), [X(cache), JIT_INSTANCEOF_CELL_PROTOTYPE_OFFSET]
            ; and XSP(cage), X(target), #0xffff_ffff_0000_0000
            ; b =>proved
            ; =>validate);
        let named_lookup = otter_vm::closure::CLOSURE_NAMED_LOOKUP_BYTE;
        // Target: an ordinary closure whose own properties hold no
        // `@@hasInstance` override. A cell value is its header's full
        // address, and its cage is the address's high half.
        emit_cell_test(ops, target, CellTest::IsNotCell, miss);
        dynasm!(ops
            ; .arch aarch64
            ; cbz X(target), =>miss
            ; and XSP(cage), X(target), #0xffff_ffff_0000_0000
            ; ldrb w16, [X(target)]
            ; cmp w16, u32::from(otter_vm::native_function::NATIVE_FUNCTION_BODY_TYPE_TAG)
            ; b.ne =>closure_target
            ; ldrb w16, [X(target), native.flags_byte]
            ; mov w17, u32::from(native.nondefault_instanceof_flags)
            ; tst w16, w17 ; b.ne =>miss
            ; ldr W(prototype), [X(target), native.fixed_instance_prototype_byte]
            ; cbz W(prototype), =>miss
            ; add X(prototype), X(cage), X(prototype) ; b =>proved
            ; =>closure_target
            ; cmp w16, u32::from(otter_vm::closure::JS_CLOSURE_BODY_TYPE_TAG)
            ; b.ne =>miss
            ; ldrb w16, [X(target), named_lookup]
            ; and w16, w16, !u32::from(otter_vm::closure::CLOSURE_LOOKUP_OWN_PROPS)
            ; cmp w16, u32::from(otter_vm::closure::CLOSURE_LOOKUP_ORDINARY)
            ; b.ne =>miss
            // `prototype` lives in the rare record; without one, or
            // while it holds the hole, the runtime allocates it. Any
            // value but an ordinary object completes in the runtime.
            ; ldr W(rare), [X(target), layout.rare_byte]
            ; cbz W(rare), =>miss
            ; add X(rare), X(cage), X(rare)
            ; ldrb w16, [X(rare), layout.prototype_ordinary_byte]
            ; cbz w16, =>miss
            ; ldr X(prototype), [X(rare), layout.prototype_byte]
            ; ldr w16, [X(rare), layout.own_props_byte]
            ; cbz w16, =>symbols_absent
            ; add x16, X(cage), x16
            // A symbol key in the bag's hidden class or side table may
            // be `@@hasInstance`.
            ; ldr w17, [x16, view.object_shape_byte]
            ; add x17, X(cage), x17
            ; ldrb w17, [x17, otter_vm::object::SHAPE_SYMBOL_KEYS_BYTE]
            ; cbnz w17, =>miss
            ; ldr w16, [x16, view.object_exotic_handle_byte]
            ; cbz w16, =>proved
            ; add x16, X(cage), x16
            ; ldr w16, [x16, otter_vm::object::EXOTIC_SLOTS_SYMBOL_PROPS_BYTE]
            ; cbnz w16, =>miss
            ; b =>proved
            ; =>symbols_absent
        );
        // Publish a new proof only for a target without own properties.
        dynasm!(ops ; .arch aarch64
            ; cbz X(cache), =>proved
            ; str wzr, [X(cache), JIT_INSTANCEOF_CELL_RECEIVER_SHAPE_OFFSET]
            ; str X(prototype), [X(cache), JIT_INSTANCEOF_CELL_PROTOTYPE_OFFSET]
            ; str X(target), [X(cache), JIT_INSTANCEOF_CELL_TARGET_OFFSET]
            ; mov w16, #1
            ; strb w16, [X(rare), layout.instanceof_cached_byte]);
        dynasm!(ops ; .arch aarch64 ; =>proved);
        // Value: a non-cell answers false, a primitive cell answers
        // false, an ordinary object is walked, any other cell misses.
        emit_cell_test(ops, value, CellTest::IsNotCell, no);
        dynasm!(ops
            ; .arch aarch64
            ; cbz X(value), =>miss
            ; ldrb w16, [X(value)]
            ; cmp w16, crate::entry::OBJECT_BODY_TYPE_TAG
            ; b.ne =>not_object
            ; mov X(cursor), X(value)
            ; movz W(budget), INSTANCEOF_CHAIN_BOUND
            // One link: the cursor's shape fixes its prototype unless
            // its lookup is opaque.
            ; =>step
            ; ldr w16, [X(cursor), view.object_shape_byte]
            ; add x16, X(cage), x16
            ; ldrb w17, [x16, view.shape_state_byte]
            ; tst w17, u32::from(ShapeState::OPAQUE_LOOKUP_MASK)
            ; b.ne =>miss
            ; ldr w16, [x16, view.shape_prototype_byte]
            ; cbz w16, =>no
            ; add X(cursor), X(cage), x16
            ; cmp X(cursor), X(prototype)
            ; b.eq =>matched
            ; ldrb w16, [X(cursor)]
            ; cmp w16, crate::entry::OBJECT_BODY_TYPE_TAG
            ; b.ne =>miss
            ; subs W(budget), WSP(budget), #1
            ; b.ne =>step
            ; b =>miss
            ; =>not_object
        );
        for primitive_tag in view.primitive_cell_type_tags {
            dynasm!(ops ; .arch aarch64 ; cmp w16, u32::from(primitive_tag) ; b.eq =>no);
        }
        dynasm!(ops ; .arch aarch64
            ; b =>miss
            ; =>matched
            ; cbz X(cache), =>yes
            ; cmp WSP(budget), INSTANCEOF_CHAIN_BOUND ; b.ne =>yes
            ; ldr x17, [X(cache), JIT_INSTANCEOF_CELL_TARGET_OFFSET]
            ; cmp X(target), x17 ; b.ne =>yes
            ; ldr w16, [X(value), JIT_MAP_WORD_BYTE]
            ; str w16, [X(cache), JIT_INSTANCEOF_CELL_RECEIVER_SHAPE_OFFSET]
            ; b =>yes);
    }
}
