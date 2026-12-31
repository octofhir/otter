//! x86-64 machine handlers over one named-property IC slot, shared by the
//! Template IC routines and Graph generic property nodes.
//!
//! # Contents
//! - [`emit_select_entry`] — the source receiver selects a current storage
//!   shape through the shared checked projection key.
//! - [`emit_slot_load`] — own field, prototype field under its chain proof,
//!   nonexistent key, a typed view's intrinsic `length`, and a dictionary-mode
//!   receiver's own key table followed by its shape's chain answer.
//! - [`emit_slot_store`] — own-field store and add-transition (write, shape
//!   publication), returning the actual storage parent and optional child
//!   shape for the caller's barriers.
//!
//! # Invariants
//! - Callers name every register; the emitters additionally clobber only
//!   `r10`/`r11` and flags. The receiver, value and slot registers survive
//!   every miss.
//! - Handler checks precede the first effect; a miss has no effects and
//!   allocates nothing. A megamorphic slot branches to its own label so the
//!   caller can probe the isolate's shared action table.
//! - Feedback is read from the slot at run time; nothing is baked.
//! - An append clears the source shape's stability byte before publishing
//!   its child; overwrite stores preserve the shape's stability.
//! - Stores observe their defining field owner after complete publication.
//!   Membership misses call a noncollecting leaf that preserves live registers.
//! - Stores retain Value-valid words and observe physical numeric categories;
//!   every loaded Double becomes canonical before it enters Tagged state.
//!
//! # See also
//! - `otter_vm::property_ic` owns the slot layout and handler kinds.
//! - `crate::x86_64::property_actions` owns the shared-table probe.

use dynasmrt::{DynamicLabel, DynasmApi, DynasmLabelApi, dynasm, x64::Assembler};
use otter_vm::JitCompileSnapshot;
use otter_vm::jit::{
    PROPERTY_IC_LAYOUT as IC, PropertyIcHandlerKind as Kind,
    PropertyStorageProjection as Projection,
};
use otter_vm::object::FieldLocation;

use super::values::emit_load_u64;
use crate::artifact::relocation::RelocationCapture;
use crate::entry::{
    OBJECT_BODY_TYPE_TAG, THREAD_OFFSET, VALUE_UNDEFINED, VM_THREAD_ACTIVE_REALM_CELL_OFFSET,
};

const CAGE_MASK: u64 = 0xffff_ffff_0000_0000;

fn distinct(registers: &[u8]) -> bool {
    registers
        .iter()
        .enumerate()
        .all(|(i, r)| *r < 16 && !matches!(*r, 4 | 10 | 11) && !registers[..i].contains(r))
}

/// Read a tagged live named-storage object without changing the source receiver.
/// The nullable compressed edge is reloaded on every access; no payload pointer
/// is retained across a helper or collection.
pub(crate) fn emit_array_expando(
    ops: &mut Assembler,
    layout: otter_vm::jit::JitArrayLayout,
    receiver: u8,
    destination: u8,
    miss: DynamicLabel,
) {
    emit_load_u64(ops, 10, otter_vm::value::tag::NOT_CELL_MASK);
    dynasm!(ops ; .arch x64
        ; test Rq(receiver), r10 ; jnz =>miss
        ; test Rq(receiver), Rq(receiver) ; jz =>miss
        ; cmp BYTE [Rq(receiver)], layout.type_tag as i8 ; jne =>miss);
    emit_load_u64(ops, 11, CAGE_MASK);
    dynasm!(ops ; .arch x64
        ; and r11, Rq(receiver)
        ; mov Rd(destination), [Rq(receiver) + layout.expando_byte as i32]
        ; test Rd(destination), Rd(destination) ; jz =>miss
        ; add Rq(destination), r11);
}

/// Select the entry of the receiver's map in the slot at `Rq(slot)`:
/// `Rq(entry)` addresses it on fall-through. An ordinary object's map is its
/// shape. With `start` given, an Array selects the live expando's shape with
/// `ArrayExpando`, and a closure or native function whose bag carries its own
/// `[[Prototype]]` (bag present, no override, default realm active) selects
/// that shape with `LookupStart`. `Rq(start)` receives the storage object,
/// including the receiver itself for an ordinary object. A megamorphic slot
/// jumps to `megamorphic`, anything else to
/// `miss`. Clobbers `Rq(entry)`, `Rq(scratch)`, `r10`, `r11`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn emit_select_entry(
    ops: &mut Assembler,
    view: &JitCompileSnapshot,
    receiver: u8,
    slot: u8,
    [entry, scratch]: [u8; 2],
    start: Option<u8>,
    megamorphic: DynamicLabel,
    miss: DynamicLabel,
) {
    debug_assert!(distinct(&[receiver, slot, entry, scratch]));
    debug_assert!(start.is_none_or(|start| distinct(&[receiver, slot, entry, scratch, start])));
    let scan = ops.new_dynamic_label();
    let found = ops.new_dynamic_label();
    let keyed = ops.new_dynamic_label();
    let projected = ops.new_dynamic_label();
    // A megamorphic slot leaves before the receiver is decoded: the shared
    // table's probe decodes it once. `Rd(scratch)` keeps the state word for
    // the entry count.
    dynasm!(ops ; .arch x64
        ; mov Rd(scratch), [Rq(slot) + IC.state_byte as i32]
        ; test Rd(scratch), IC.megamorphic_bit as i32 ; jnz =>megamorphic);
    emit_load_u64(ops, 10, otter_vm::value::tag::NOT_CELL_MASK);
    dynasm!(ops ; .arch x64
        ; test Rq(receiver), r10 ; jnz =>miss
        ; test Rq(receiver), Rq(receiver) ; jz =>miss
        ; cmp BYTE [Rq(receiver)], OBJECT_BODY_TYPE_TAG as i8);
    match start {
        None => dynasm!(ops ; .arch x64
            ; jne =>miss
            ; mov r11d, [Rq(receiver) + view.object_shape_byte as i32]),
        // An ordinary object is its own storage and falls through to the scan;
        // every projected receiver kind selects out of line.
        Some(start) => dynasm!(ops ; .arch x64
            ; jne =>projected
            ; mov r11d, [Rq(receiver) + view.object_shape_byte as i32]
            ; mov Rq(start), Rq(receiver)),
    }
    dynasm!(ops ; .arch x64
        ; =>keyed
        ; and Rd(scratch), IC.count_mask as i32 ; jz =>miss
        ; lea Rq(entry), [Rq(slot) + IC.first_entry_byte as i32]
        ; cmp r11d, [Rq(entry) + IC.entry_shape_byte as i32] ; je =>found
        ; dec Rd(scratch) ; jz =>miss
        ; mov Rq(entry), [Rq(slot) + IC.overflow_entries_byte as i32]
        ; =>scan
        ; cmp r11d, [Rq(entry) + IC.entry_shape_byte as i32] ; je =>found
        ; dec Rd(scratch) ; jz =>miss
        ; add Rq(entry), IC.entry_bytes as i32 ; jmp =>scan
    );
    if let Some(start) = start {
        let array = ops.new_dynamic_label();
        let typed = ops.new_dynamic_label();
        let native = ops.new_dynamic_label();
        let class = ops.new_dynamic_label();
        let bag = ops.new_dynamic_label();
        let typed_layout = view.typed_array_length;
        let layout = view.closure_call_layout;
        let native_layout = view.native_call_layout;
        // A closure's bag mirrors its [[Prototype]], override or not.
        dynasm!(ops ; .arch x64
            ; =>projected
            ; cmp BYTE [Rq(receiver)], view.array_layout.type_tag as i8
            ; je =>array
            ; cmp BYTE [Rq(receiver)], typed_layout.type_tag as i8
            ; je =>typed
            ; cmp BYTE [Rq(receiver)], otter_vm::native_function::NATIVE_FUNCTION_BODY_TYPE_TAG as i8
            ; je =>native
            ; cmp BYTE [Rq(receiver)], view.class_constructor_layout.type_tag as i8
            ; je =>class
            ; cmp BYTE [Rq(receiver)], otter_vm::closure::JS_CLOSURE_BODY_TYPE_TAG as i8
            ; jne =>miss
            ; test BYTE [Rq(receiver) + otter_vm::closure::CLOSURE_NAMED_LOOKUP_BYTE as i32],
                otter_vm::closure::CLOSURE_LOOKUP_OWN_PROPS as i8
            ; jz =>miss
            ; mov r10d, [Rq(receiver) + layout.rare_byte as i32]
            ; test r10d, r10d ; jz =>miss);
        emit_load_u64(ops, 11, CAGE_MASK);
        dynasm!(ops ; .arch x64
            ; and r11, Rq(receiver) ; add r10, r11
            ; mov Rd(start), [r10 + layout.own_props_byte as i32]
            ; jmp =>bag
            // A class's statics carry its [[Prototype]] chain.
            ; =>class
            ; mov Rd(start), [Rq(receiver) + view.class_constructor_layout.statics_byte as i32]
            ; jmp =>bag
            ; =>native
            ; test BYTE [Rq(receiver) + native_layout.flags_byte as i32],
                native_layout.prototype_override_flag as i8
            ; jnz =>miss
            ; mov Rd(start), [Rq(receiver) + native_layout.own_props_byte as i32]
            // The bag of either function kind: present, in the default
            // realm, keyed by its shape.
            ; =>bag
            ; test Rd(start), Rd(start) ; jz =>miss
            ; mov r10, [r15 + THREAD_OFFSET as i32]
            ; mov r10, [r10 + VM_THREAD_ACTIVE_REALM_CELL_OFFSET as i32]
            ; test r10, r10 ; jz =>miss
            ; cmp DWORD [r10], 0 ; jne =>miss);
        emit_load_u64(ops, 11, CAGE_MASK);
        dynasm!(ops ; .arch x64
            ; and r11, Rq(receiver)
            ; add Rq(start), r11
            ; mov r11d, [Rq(start) + view.object_shape_byte as i32]
            ; or r11d, Projection::LookupStart as i32
            ; jmp =>keyed
            ; =>array
            ; mov Rd(start), [Rq(receiver) + view.array_layout.expando_byte as i32]
            ; test Rd(start), Rd(start) ; jz =>miss);
        emit_load_u64(ops, 11, CAGE_MASK);
        dynasm!(ops ; .arch x64
            ; and r11, Rq(receiver) ; add Rq(start), r11
            ; mov r11d, [Rq(start) + view.object_shape_byte as i32]
            ; or r11d, Projection::ArrayExpando as i32
            ; jmp =>keyed
            // A typed view's named lookup starts at its proven prototype,
            // recorded while it owns no named property.
            ; =>typed
            ; mov Rd(start), [Rq(receiver) + typed_layout.lookup_start_byte as i32]
            ; test Rd(start), Rd(start) ; jz =>miss);
        emit_load_u64(ops, 11, CAGE_MASK);
        dynasm!(ops ; .arch x64
            ; and r11, Rq(receiver) ; add Rq(start), r11
            ; mov r11d, [Rq(start) + view.object_shape_byte as i32]
            ; or r11d, Projection::TypedArrayStart as i32
            ; jmp =>keyed);
    }
    dynasm!(ops ; .arch x64 ; =>found);
}

/// Jump to `miss` unless the entry at `Rq(entry)` carries no proof (when
/// `required` is false) or a valid one. Clobbers `r10`.
fn emit_entry_proof(ops: &mut Assembler, entry: u8, required: bool, miss: DynamicLabel) {
    let held = ops.new_dynamic_label();
    dynasm!(ops ; .arch x64
        ; mov r10, [Rq(entry) + IC.entry_validity_byte as i32]
        ; test r10, r10);
    if required {
        dynasm!(ops ; .arch x64 ; jz =>miss);
    } else {
        dynasm!(ops ; .arch x64 ; jz =>held);
    }
    dynasm!(ops ; .arch x64 ; cmp DWORD [r10], 0 ; je =>miss ; =>held);
}

/// `r10` = first word of the slab the field key in `Rd(index)` selects on
/// the object at `Rq(holder)` and `Rq(index)` its bank-relative index, or
/// `Rq(index)` the inline index when the key selects the in-object bank
/// (then control continues at `inline`). A missing slab jumps to `miss`.
/// Clobbers `r11`.
fn emit_field_bank(
    ops: &mut Assembler,
    view: &JitCompileSnapshot,
    holder: u8,
    index: u8,
    inline: DynamicLabel,
    miss: DynamicLabel,
) {
    let layout = view.field_layout;
    dynasm!(ops ; .arch x64
        ; test Rd(index), Rd(index) ; js =>inline
        ; and Rd(index), FieldLocation::INDEX_MASK as i32
        ; mov r10d, [Rq(holder) + layout.slab_handle_byte as i32]
        ; test r10d, r10d ; jz =>miss);
    emit_load_u64(ops, 11, CAGE_MASK);
    dynasm!(ops ; .arch x64 ; and r11, Rq(holder) ; add r10, r11);
}

/// Complete a load through the slot at `Rq(slot)`: on a hit
/// `Rq(destination)` holds the value and control jumps to `done`.
/// `destination` may alias the receiver; it is written after every check.
#[allow(clippy::too_many_arguments)]
pub(crate) fn emit_slot_load(
    ops: &mut Assembler,
    view: &JitCompileSnapshot,
    receiver: u8,
    slot: u8,
    [entry, index, holder]: [u8; 3],
    destination: u8,
    megamorphic: DynamicLabel,
    miss: DynamicLabel,
    done: DynamicLabel,
) {
    debug_assert!(distinct(&[receiver, slot, entry, index, holder]));
    debug_assert!(destination != slot && destination != entry && destination != holder);
    let own = ops.new_dynamic_label();
    let prototype = ops.new_dynamic_label();
    let field = ops.new_dynamic_label();
    let inline = ops.new_dynamic_label();
    let field_loaded = ops.new_dynamic_label();
    let typed_length = ops.new_dynamic_label();
    let dictionary = ops.new_dynamic_label();
    let layout = view.field_layout;
    emit_select_entry(
        ops,
        view,
        receiver,
        slot,
        [entry, index],
        Some(holder),
        megamorphic,
        miss,
    );
    dynasm!(ops ; .arch x64
        ; movzx r10d, BYTE [Rq(entry) + IC.entry_kind_byte as i32]
        ; cmp r10d, Kind::OwnField as i32 ; je =>own
        ; cmp r10d, Kind::PrototypeField as i32 ; je =>prototype
        ; cmp r10d, Kind::TypedArrayLength as i32 ; je =>typed_length
        ; cmp r10d, Kind::DictionaryField as i32 ; je =>dictionary
        ; cmp r10d, Kind::DictionaryNonExistent as i32 ; je =>dictionary
        ; cmp r10d, Kind::DictionaryPrototypeField as i32 ; je =>dictionary
        ; cmp r10d, Kind::DictionaryPrototypeAccessor as i32 ; je =>dictionary
        ; cmp r10d, Kind::NonExistent as i32 ; jne =>miss);
    emit_entry_proof(ops, entry, false, miss);
    emit_load_u64(ops, destination, VALUE_UNDEFINED);
    dynasm!(ops ; .arch x64 ; jmp =>done ; =>dictionary);
    emit_dictionary_load(
        ops,
        view,
        receiver,
        [entry, index, holder],
        destination,
        prototype,
        miss,
        done,
    );
    dynasm!(ops ; .arch x64 ; =>prototype);
    emit_entry_proof(ops, entry, true, miss);
    emit_load_u64(ops, 11, CAGE_MASK);
    dynasm!(ops ; .arch x64
            ; and r11, Rq(receiver)
            ; mov Rd(holder), [Rq(entry) + IC.entry_aux_byte as i32] ; add Rq(holder), r11
            ; mov Rd(holder), [Rq(holder) + view.shape_prototype_byte as i32]
            ; test Rd(holder), Rd(holder) ; jz =>miss ; add Rq(holder), r11
            ; jmp =>field
            // An own field lives on the lookup-start object the selection left
            // in the holder register.
            ; =>own
            ; =>field
            ; mov Rd(index), [Rq(entry) + IC.entry_field_byte as i32]
    );
    emit_field_bank(ops, view, holder, index, inline, miss);
    dynasm!(ops ; .arch x64
            ; mov Rq(destination), [r10 + Rq(index) * 8 + layout.slab_words_byte as i32]
            ; jmp =>field_loaded
            ; =>inline
            ; and Rd(index), FieldLocation::INDEX_MASK as i32
            ; mov Rq(destination), [Rq(holder) + Rq(index) * 8 + layout.inline_values_byte as i32]
            ; =>field_loaded
            ; jmp =>done
            // The chain still reaches the intrinsic getter: the view's count.
            ; =>typed_length
    );
    emit_entry_proof(ops, entry, true, miss);
    crate::x86_64::values::emit_typed_view_count(ops, view.typed_array_length, receiver, miss);
    dynasm!(ops ; .arch x64 ; cmp r10, i32::MAX ; ja =>miss);
    crate::x86_64::values::emit_box_int32(ops, 10, destination, 11);
    dynasm!(ops ; .arch x64 ; jmp =>done);
}

/// The dictionary handler at `Rq(entry)` for the dictionary-mode receiver in
/// `Rq(receiver)`: own data the key table holds for the entry's atom lands in
/// `Rq(destination)` and jumps to `done`; an own accessor misses. A key the
/// table lacks continues with the entry's chain answer: `undefined` under
/// its proof, or the prototype field at `prototype` (which reads the proof,
/// the holder and the field from the same entry words), else `miss`.
/// Writes `Rq(index)`, `Rq(holder)`, `r10`, `r11` and, on a hit,
/// `destination`.
#[allow(clippy::too_many_arguments)]
fn emit_dictionary_load(
    ops: &mut Assembler,
    view: &JitCompileSnapshot,
    receiver: u8,
    [entry, index, holder]: [u8; 3],
    destination: u8,
    prototype: DynamicLabel,
    miss: DynamicLabel,
    done: DynamicLabel,
) {
    let layout = otter_vm::object::DictionaryLayout::current();
    let field = view.field_layout;
    let chain = ops.new_dynamic_label();
    let found = ops.new_dynamic_label();
    let suffix = ops.new_dynamic_label();
    let absent = ops.new_dynamic_label();
    emit_load_u64(ops, 11, CAGE_MASK);
    dynasm!(ops ; .arch x64
        ; and r11, Rq(receiver)
        ; mov Rd(holder), [Rq(receiver) + layout.exotic_byte as i32]
        ; test Rd(holder), Rd(holder) ; jz =>miss
        ; add Rq(holder), r11
        ; mov Rd(holder), [Rq(holder) + layout.keys_byte as i32]
        ; test Rd(holder), Rd(holder) ; jz =>miss
        ; add Rq(holder), r11
        ; mov Rd(index), [Rq(entry) + IC.entry_atom_byte as i32]
    );
    emit_load_u64(ops, 10, layout.hash_multiplier);
    dynasm!(ops ; .arch x64
        ; imul Rq(index), r10
        ; shr Rq(index), 32
        ; mov r10d, [Rq(holder) + layout.mask_byte as i32]
        ; and Rd(index), r10d
        ; lea Rq(holder), [Rq(holder) + layout.buckets_byte as i32]
        ; mov Rd(index), [Rq(holder) + Rq(index) * 4]
        // The entry records follow the `mask + 1` buckets.
        ; add r10d, 1
        ; lea Rq(holder), [Rq(holder) + r10 * 4]
        ; =>chain
        ; cmp Rd(index), -1
        ; je =>absent
        ; mov r10d, Rd(index)
        ; shl r10, layout.entry_shift as i8
        ; add r10, Rq(holder)
        ; mov r11d, [Rq(entry) + IC.entry_atom_byte as i32]
        ; cmp [r10 + layout.entry_atom_byte as i32], r11d
        ; je =>found
        ; mov Rd(index), [r10 + layout.entry_next_byte as i32]
        ; jmp =>chain
        // The entry index is the slot index; its metadata says data or
        // accessor.
        ; =>found
    );
    emit_load_u64(ops, 11, CAGE_MASK);
    dynasm!(ops ; .arch x64
        ; and r11, Rq(receiver)
        ; mov Rd(holder), [Rq(receiver) + layout.exotic_byte as i32]
        ; add Rq(holder), r11
        ; mov Rd(holder), [Rq(holder) + layout.metas_byte as i32]
        ; test Rd(holder), Rd(holder) ; jz =>miss
        ; add Rq(holder), r11
        ; imul r10d, Rd(index), layout.meta_bytes as i32
        ; add r10, Rq(holder)
        ; cmp BYTE [r10 + (layout.metas_records_byte + layout.meta_accessor_byte) as i32], 0
        ; jne =>miss
        ; mov r10d, [Rq(receiver) + view.object_shape_byte as i32]
        ; add r10, r11
        ; movzx r10d, BYTE [r10 + view.shape_inline_capacity_byte as i32]
        ; cmp Rd(index), r10d
        ; jae =>suffix
        ; mov Rq(destination), [Rq(receiver) + Rq(index) * 8 + field.inline_values_byte as i32]
        ; jmp =>done
        ; =>suffix
        ; sub Rd(index), r10d
        ; mov r10d, [Rq(receiver) + field.slab_handle_byte as i32]
        ; test r10d, r10d ; jz =>miss
        ; add r10, r11
        ; mov Rq(destination), [r10 + Rq(index) * 8 + field.slab_words_byte as i32]
        ; jmp =>done
        ; =>absent
        ; movzx r10d, BYTE [Rq(entry) + IC.entry_kind_byte as i32]
        ; cmp r10d, Kind::DictionaryPrototypeField as i32 ; je =>prototype
        ; cmp r10d, Kind::DictionaryNonExistent as i32 ; jne =>miss
    );
    emit_entry_proof(ops, entry, false, miss);
    emit_load_u64(ops, destination, VALUE_UNDEFINED);
    dynasm!(ops ; .arch x64 ; jmp =>done);
}

/// Complete a store of `Rq(value)` through the slot at `Rq(slot)`: on a hit
/// the field is written, an append has published its target shape, and
/// control jumps to `stored` with `Rd(child)` holding the compressed child
/// shape (zero for an overwrite), and `slot` naming the actual storage owner.
/// Misses preserve the source receiver and slot; the caller owns both barriers.
#[allow(clippy::too_many_arguments)]
pub(crate) fn emit_slot_store(
    ops: &mut Assembler,
    relocations: &mut RelocationCapture,
    view: &JitCompileSnapshot,
    receiver: u8,
    value: u8,
    slot: u8,
    [entry, index, child]: [u8; 3],
    megamorphic: DynamicLabel,
    miss: DynamicLabel,
    stored: DynamicLabel,
) {
    debug_assert!(distinct(&[receiver, value, slot, entry, index, child]));
    let own = ops.new_dynamic_label();
    let append_inline = ops.new_dynamic_label();
    let publish = ops.new_dynamic_label();
    let own_inline = ops.new_dynamic_label();
    let overwritten = ops.new_dynamic_label();
    let layout = view.field_layout;
    emit_select_entry(
        ops,
        view,
        receiver,
        slot,
        [entry, index],
        Some(child),
        megamorphic,
        miss,
    );
    dynasm!(ops ; .arch x64
        ; movzx r10d, BYTE [Rq(entry) + IC.entry_kind_byte as i32]
        ; cmp r10d, Kind::StoreField as i32 ; je =>own
        ; cmp r10d, Kind::StoreTransition as i32 ; jne =>miss
        ; test DWORD [Rq(entry) + IC.entry_shape_byte as i32], Projection::KEY_MASK as i32 ; jnz =>miss);
    // Append: the chain proof (absent for a `null` prototype, which the
    // receiver shape fixes), a resident target layout and storage, then the
    // write and the target shape's publication.
    emit_entry_proof(ops, entry, false, miss);
    // Code subscribed to the shape the receiver leaves: the runtime store
    // fires it, before anything is written.
    emit_load_u64(ops, 11, CAGE_MASK);
    dynasm!(ops ; .arch x64
        ; and r11, Rq(receiver)
        ; mov r10d, [Rq(receiver) + view.object_shape_byte as i32]
        ; add r10, r11
        ; test BYTE [r10 + view.shape_watched_byte as i32], otter_vm::code_dependencies::ShapeFact::Stable as i8 ; jnz =>miss
        ; mov Rd(child), [Rq(entry) + IC.entry_aux_byte as i32]
        ; test Rd(child), Rd(child) ; jz =>miss);
    dynasm!(ops ; .arch x64
        ; mov Rd(index), [Rq(entry) + IC.entry_field_byte as i32]);
    emit_field_bank(ops, view, receiver, index, append_inline, miss);
    dynasm!(ops ; .arch x64
        ; cmp Rd(index), [r10 + layout.slab_capacity_byte as i32] ; jae =>miss
        ; mov [r10 + Rq(index) * 8 + layout.slab_words_byte as i32], Rq(value)
        ; jmp =>publish
        ; =>append_inline
        ; and Rd(index), FieldLocation::INDEX_MASK as i32
        ; mov [Rq(receiver) + Rq(index) * 8 + layout.inline_values_byte as i32], Rq(value)
        ; =>publish);
    emit_load_u64(ops, 11, CAGE_MASK);
    dynasm!(ops ; .arch x64
        ; and r11, Rq(receiver)
        ; mov r10d, [Rq(receiver) + view.object_shape_byte as i32]
        ; add r10, r11
        ; mov BYTE [r10 + view.shape_stable_byte as i32], 0
        ; mov [Rq(receiver) + view.object_shape_byte as i32], Rd(child)
        ; mov Rd(entry), [Rq(entry) + IC.entry_owner_byte as i32]
    );
    super::field_type::emit_observe(ops, relocations, view, entry, value);
    dynasm!(ops ; .arch x64
        ; mov Rq(slot), Rq(receiver)
        ; jmp =>stored
        ; =>own
        ; mov Rd(index), [Rq(entry) + IC.entry_field_byte as i32]);
    emit_field_bank(ops, view, child, index, own_inline, miss);
    dynasm!(ops ; .arch x64
        ; mov [r10 + Rq(index) * 8 + layout.slab_words_byte as i32], Rq(value)
        ; jmp =>overwritten
        ; =>own_inline
        ; and Rd(index), FieldLocation::INDEX_MASK as i32
        ; mov [Rq(child) + Rq(index) * 8 + layout.inline_values_byte as i32], Rq(value)
        ; =>overwritten
        ; mov Rd(entry), [Rq(entry) + IC.entry_owner_byte as i32]
    );
    super::field_type::emit_observe(ops, relocations, view, entry, value);
    dynasm!(ops ; .arch x64
        ; mov Rq(slot), Rq(child)
        ; xor Rd(child), Rd(child)
        ; jmp =>stored);
}

#[cfg(test)]
#[path = "property_ic_tests.rs"]
mod tests;
