//! `OrdinaryHasInstance` (§7.3.22) in x86-64 generated code, shared by the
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

use dynasmrt::{DynamicLabel, DynasmApi, DynasmLabelApi, dynasm, x64::Assembler};
use otter_vm::JitCompileSnapshot;
use otter_vm::jit::{
    JIT_INSTANCEOF_CELL_PROTOTYPE_OFFSET, JIT_INSTANCEOF_CELL_RECEIVER_SHAPE_OFFSET,
    JIT_INSTANCEOF_CELL_TARGET_OFFSET, JIT_MAP_WORD_BYTE,
};
use otter_vm::object::ShapeState;

use crate::artifact::relocation::{RelocationCapture, RelocationTarget};
use crate::x86_64::values::{emit_load_symbol_u64, emit_load_u64};

/// Jump to `miss` unless `value` is a cell.
fn emit_cell_guard(ops: &mut Assembler, value: u8, miss: DynamicLabel) {
    emit_load_u64(ops, 10, otter_vm::value::tag::NOT_CELL_MASK);
    dynasm!(ops ; .arch x64 ; test Rq(value), r10 ; jnz =>miss ; test Rq(value), Rq(value) ; jz =>miss);
}

/// Routine input: the value `instanceof` tests.
pub(crate) const ROUTINE_VALUE: u8 = 6;
/// Routine input: the target.
pub(crate) const ROUTINE_TARGET: u8 = 2;

/// Routine input: the weak site cell address, or zero.
pub(crate) const ROUTINE_CACHE: u8 = 1;

/// A hit jumps to the corresponding boolean outcome. Uses only r10/r11.
/// The caller proves that `cache` is an address-stable site cell.
pub(crate) fn emit_cached_receiver(
    ops: &mut Assembler,
    cache: u8,
    string_map: u32,
    [value, target]: [u8; 2],
    [yes, no, miss]: [DynamicLabel; 3],
) {
    dynasm!(ops ; .arch x64
        ; cmp Rq(target), [Rq(cache) + JIT_INSTANCEOF_CELL_TARGET_OFFSET as i32]
        ; jne =>miss);
    emit_load_u64(ops, 11, otter_vm::value::tag::NOT_CELL_MASK);
    dynasm!(ops ; .arch x64
        ; test Rq(value), r11 ; jnz =>no
        ; test Rq(value), Rq(value) ; jz =>miss
        ; mov r11d, [Rq(value) + JIT_MAP_WORD_BYTE as i32]
        ; cmp r11d, [Rq(cache) + JIT_INSTANCEOF_CELL_RECEIVER_SHAPE_OFFSET as i32]
        ; je =>yes ; cmp r11d, string_map as i32 ; je =>no ; jmp =>miss);
}

/// Returns `r11 == 0` with the boolean in `rax`, or `r11 != 0` for a
/// case the caller completes in the runtime. Writes `rax`, `rdi`, `r8`–`r11`.
pub(crate) fn emit_routine(
    ops: &mut Assembler,
    relocations: &mut RelocationCapture,
    view: &JitCompileSnapshot,
) -> crate::routines::RoutineOffsets {
    let entry = ops.offset().0;
    let [yes, no, miss] = [
        ops.new_dynamic_label(),
        ops.new_dynamic_label(),
        ops.new_dynamic_label(),
    ];
    let validate = ops.new_dynamic_label();
    dynasm!(ops ; .arch x64 ; test rcx, rcx ; jz =>validate);
    emit_cached_receiver(
        ops,
        ROUTINE_CACHE,
        view.string_layout.map_atom_word as u32,
        [ROUTINE_VALUE, ROUTINE_TARGET],
        [yes, no, validate],
    );
    dynasm!(ops ; .arch x64 ; =>validate);
    emit_ordinary_has_instance(ops, relocations, view, [yes, no, miss]);
    dynasm!(ops ; .arch x64 ; =>yes);
    emit_load_u64(ops, 0, crate::entry::VALUE_TRUE);
    dynasm!(ops ; .arch x64 ; xor r11d, r11d ; ret ; =>no);
    emit_load_u64(ops, 0, crate::entry::VALUE_FALSE);
    dynasm!(ops ; .arch x64 ; xor r11d, r11d ; ret ; =>miss ; mov r11d, 1 ; ret);
    crate::routines::RoutineOffsets {
        entry,
        second: entry,
    }
}

fn emit_ordinary_has_instance(
    ops: &mut Assembler,
    relocations: &mut RelocationCapture,
    view: &JitCompileSnapshot,
    [yes, no, miss]: [DynamicLabel; 3],
) {
    let [cache, value, target] = [ROUTINE_CACHE, ROUTINE_VALUE, ROUTINE_TARGET];
    let [cage, prototype, cursor, budget] = [0, 7, 8, 9];
    let rare = cursor;
    let layout = view.closure_call_layout;
    let closure_target = ops.new_dynamic_label();
    let native = view.native_call_layout;
    let symbols_absent = ops.new_dynamic_label();
    let proved = ops.new_dynamic_label();
    let validate = ops.new_dynamic_label();
    let walk = ops.new_dynamic_label();
    let step = ops.new_dynamic_label();
    let matched = ops.new_dynamic_label();
    let target_byte = JIT_INSTANCEOF_CELL_TARGET_OFFSET as i32;
    let prototype_byte = JIT_INSTANCEOF_CELL_PROTOTYPE_OFFSET as i32;
    let shape_byte = JIT_INSTANCEOF_CELL_RECEIVER_SHAPE_OFFSET as i32;
    if view.cage_base == 0 || layout.prototype_byte == 0 {
        dynasm!(ops ; .arch x64 ; jmp =>miss);
    } else {
        emit_load_symbol_u64(
            ops,
            relocations,
            cage,
            view.cage_base as u64,
            RelocationTarget::GcCageBase,
        );
        dynasm!(ops ; .arch x64
            ; test Rq(cache), Rq(cache) ; jz =>validate
            ; cmp Rq(target), [Rq(cache) + target_byte] ; jne =>validate
            ; mov Rq(prototype), [Rq(cache) + prototype_byte] ; jmp =>proved
            ; =>validate);
        emit_cell_guard(ops, target, miss);
        dynasm!(ops ; .arch x64
            ; mov Rd(rare), Rd(target) ; add Rq(rare), Rq(cage)
            ; cmp BYTE [Rq(rare)], otter_vm::native_function::NATIVE_FUNCTION_BODY_TYPE_TAG as i8
            ; jne =>closure_target
            ; test BYTE [Rq(rare) + native.flags_byte as i32], native.nondefault_instanceof_flags as i8
            ; jnz =>miss
            ; mov Rd(prototype), [Rq(rare) + native.fixed_instance_prototype_byte as i32]
            ; test Rd(prototype), Rd(prototype) ; jz =>miss
            ; add Rq(prototype), Rq(cage) ; jmp =>proved
            ; =>closure_target
            ; cmp BYTE [Rq(rare)], otter_vm::closure::JS_CLOSURE_BODY_TYPE_TAG as i8 ; jne =>miss
            ; movzx r10d, BYTE [Rq(rare) + otter_vm::closure::CLOSURE_NAMED_LOOKUP_BYTE as i32]
            ; and r10d, !u32::from(otter_vm::closure::CLOSURE_LOOKUP_OWN_PROPS) as i32
            ; cmp r10d, otter_vm::closure::CLOSURE_LOOKUP_ORDINARY as i32 ; jne =>miss
            ; mov Rd(rare), [Rq(rare) + layout.rare_byte as i32] ; test Rd(rare), Rd(rare) ; jz =>miss
            ; add Rq(rare), Rq(cage)
            // Any `prototype` but an ordinary object completes in the runtime.
            ; cmp BYTE [Rq(rare) + layout.prototype_ordinary_byte as i32], 0 ; je =>miss
            ; mov Rq(prototype), [Rq(rare) + layout.prototype_byte as i32]
            ; mov r10d, [Rq(rare) + layout.own_props_byte as i32] ; test r10d, r10d ; jz =>symbols_absent
            ; add r10, Rq(cage)
            // A symbol key in the bag's hidden class or side table may
            // be `@@hasInstance`.
            ; mov r11d, [r10 + view.object_shape_byte as i32] ; add r11, Rq(cage)
            ; cmp BYTE [r11 + otter_vm::object::SHAPE_SYMBOL_KEYS_BYTE as i32], 0 ; jne =>miss
            ; mov r10d, [r10 + view.object_exotic_handle_byte as i32]
            ; test r10d, r10d ; jz =>proved ; add r10, Rq(cage)
            ; cmp DWORD [r10 + otter_vm::object::EXOTIC_SLOTS_SYMBOL_PROPS_BYTE as i32], 0 ; jne =>miss
            ; jmp =>proved
            ; =>symbols_absent);
        // Publish a new proof only for a target without own properties.
        dynasm!(ops ; .arch x64
            ; test Rq(cache), Rq(cache) ; jz =>proved
            ; mov DWORD [Rq(cache) + shape_byte], 0
            ; mov [Rq(cache) + prototype_byte], Rq(prototype)
            ; mov [Rq(cache) + target_byte], Rq(target)
            ; mov BYTE [Rq(rare) + layout.instanceof_cached_byte as i32], 1);
        dynasm!(ops ; .arch x64 ; =>proved);
        emit_cell_guard(ops, value, no);
        dynasm!(ops ; .arch x64 ; mov Rd(cursor), Rd(value) ; add Rq(cursor), Rq(cage)
            ; movzx r10d, BYTE [Rq(cursor)] ; cmp r10d, crate::entry::OBJECT_BODY_TYPE_TAG as i32 ; je =>walk);
        for primitive in view.primitive_cell_type_tags {
            dynasm!(ops ; .arch x64 ; cmp r10d, primitive as i32 ; je =>no);
        }
        dynasm!(ops ; .arch x64 ; jmp =>miss
            ; =>walk ; mov Rd(budget), crate::graph::INSTANCEOF_CHAIN_BOUND as i32
            ; =>step);
        dynasm!(ops ; .arch x64
            ; mov r10d, [Rq(cursor) + view.object_shape_byte as i32]
            ; add r10, Rq(cage)
            ; test BYTE [r10 + view.shape_state_byte as i32], ShapeState::OPAQUE_LOOKUP_MASK as i8
            ; jnz =>miss
            ; mov r10d, [r10 + view.shape_prototype_byte as i32]
            ; test r10d, r10d ; jz =>no
            ; lea Rq(cursor), [Rq(cage) + r10] ; cmp Rq(cursor), Rq(prototype) ; je =>matched
            ; cmp BYTE [Rq(cursor)], crate::entry::OBJECT_BODY_TYPE_TAG as i8 ; jne =>miss
            ; dec Rd(budget) ; jnz =>step ; jmp =>miss
            ; =>matched
            ; test Rq(cache), Rq(cache) ; jz =>yes
            ; cmp Rd(budget), crate::graph::INSTANCEOF_CHAIN_BOUND as i32 ; jne =>yes
            ; cmp Rq(target), [Rq(cache) + target_byte] ; jne =>yes
            ; mov r10d, [Rq(value) + JIT_MAP_WORD_BYTE as i32]
            ; mov [Rq(cache) + shape_byte], r10d
            ; jmp =>yes);
    }
}
