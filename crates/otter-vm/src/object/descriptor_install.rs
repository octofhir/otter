//! Rooted ordinary descriptor installation with distinct rejection and OOM.
//!
//! # Contents
//! - Full descriptors enter the same partial validation algorithm.
//! - String definitions consume a resolved slot. Data-only writes with unchanged
//!   attributes finish before any shape transition or dictionary preparation.
//! - An already resolved ordinary append uses existing dictionary capacity
//!   without reserving or rebuilding any bank.
//! - Symbol definitions validate once. Layout changes publish the merged
//!   descriptor while transferring the field into the symbol table.
//!
//! # Invariants
//! - `Ok(false)` means an ECMAScript descriptor rejection, never allocation failure.
//! - Reservation protects the receiver and unpublished values. Mapped arguments
//!   use the published value and only the field-presence facts of the input.
//! - Rejecting and identical descriptors do not allocate or retire watched proofs.
//! - A shaped definition carries its proven slot offset across shape preparation.
//!   Dictionary conversion remaps that offset before publishing the write.
//! - String and symbol appends share one barrier for the shape and slot.
//! - Prepared metadata stays rooted until a non-allocating publication.
//! - No object payload borrow encloses allocation or collection.
//!
//! # See also
//! - `super::descriptor_core` owns ValidateAndApplyPropertyDescriptor.
//! - `super::descriptor_mutation` retires watched dictionary proofs before writes.

#![forbid(unsafe_code)]

use super::*;
use crate::pelt::PeltField;
use std::ops::ControlFlow;

/// The append index if keys, attributes and words already have capacity.
/// The caller has established ordinary dictionary state and a missing key.
pub(super) fn dictionary_append_index(body: &ObjectBody) -> Option<usize> {
    let (index, capacity) = body.with_dict_keys(|keys| (keys.len(), keys.capacity()))?;
    if index == capacity || index >= body.slab_capacity() {
        return None;
    }
    let (len, capacity) = body.meta_geometry()?;
    debug_assert_eq!(len, index);
    (index < capacity).then_some(index)
}

/// Publish a prepared ordinary data append, preserving the dictionary layout
/// epoch while advancing the structural identity for enumeration.
pub(super) fn append_reserved_dictionary_data(
    object: JsObject,
    heap: &mut GcHeap,
    index: usize,
    atom: AtomId,
    value: Value,
) {
    heap.store_with(
        object,
        value,
        (index, atom),
        |body, value, (index, atom)| {
            debug_assert_eq!(dictionary_append_index(body), Some(index));
            debug_assert_eq!(body.dictionary_index_get(atom), None);
            body.enter_dictionary_mode(true);
            dict_push_key(body, atom);
            body.push_dictionary_slot(index, SlotMeta::data_default(), value);
        },
    );
}

pub(super) fn identical(existing: &SlotData, updated: &SlotData, heap: &GcHeap) -> bool {
    if existing.flags != updated.flags {
        return false;
    }
    let same = |a: Value, b: Value| crate::abstract_ops::same_value(&a, &b, heap);
    match (&existing.kind, &updated.kind) {
        (SlotKind::Data, SlotKind::Data) => same(existing.value, updated.value),
        (SlotKind::Accessor(a), SlotKind::Accessor(b)) => {
            same(
                a.getter.unwrap_or_else(Value::undefined),
                b.getter.unwrap_or_else(Value::undefined),
            ) && same(
                a.setter.unwrap_or_else(Value::undefined),
                b.setter.unwrap_or_else(Value::undefined),
            )
        }
        _ => false,
    }
}

/// Complete a refusal, no-op or data-only write here. The remaining cases
/// require storage preparation from the merged descriptor. No key or slot
/// lookup occurs after the caller supplies the current layout.
pub(crate) fn prepare_string(
    object: &mut JsObject,
    heap: &mut GcHeap,
    key: &str,
    descriptor: &PartialPropertyDescriptor,
    slot: Option<shape_body::ShapeSlot>,
) -> ControlFlow<bool, SlotData> {
    use ControlFlow::{Break, Continue};
    let Some(slot) = slot else {
        if !is_extensible(*object, heap) {
            return Break(false);
        }
        return Continue(SlotData::from_descriptor(
            descriptor.complete_for_new_property(),
        ));
    };
    let current = heap.read_payload(*object, |body| body.slot_data(heap, slot));
    let Some(updated) = descriptor_core::validate_and_apply_partial(&current, descriptor, heap)
    else {
        return Break(false);
    };
    if identical(&current, &updated, heap)
        && heap
            .read_payload(*object, |body| mapped_argument_cell(body, key))
            .is_none()
    {
        return Break(true);
    }
    if !slot.is_accessor && updated.kind.is_data() && slot.flags == updated.flags {
        overwrite_slot(*object, heap, slot.offset as usize, updated.value);
        apply_mapped_arguments_partial_define(
            object,
            heap,
            key,
            descriptor.into(),
            updated.value,
            Some(slot.offset),
        );
        return Break(true);
    }
    Continue(updated)
}

/// Ordinary own assignment preserves existing attributes. Accessors must
/// be dispatched by the caller implementing full [[Set]].
pub(crate) fn assign_field(
    object: JsObject,
    heap: &mut GcHeap,
    key: &str,
    slot: shape_body::ShapeSlot,
    value: Value,
) -> bool {
    if slot.is_accessor || !slot.flags.writable() {
        return false;
    }
    write_field_data(object, heap, key, slot.offset, value);
    true
}

/// No observable operation separates the writable slot proof from this update.
pub(crate) fn write_resolved_data(
    object: JsObject,
    heap: &mut GcHeap,
    key: AtomizedPropertyKey<'_>,
    slot: SlotLocation,
    value: Value,
) {
    match slot {
        SlotLocation::Field(offset) => write_field_data(object, heap, key.name(), offset, value),
        SlotLocation::Symbol { index, flags } => {
            let symbol = JsSymbol::from_handle(heap, key.symbol_handle().expect("resolved symbol"));
            let meta = SlotMeta {
                flags,
                is_accessor: false,
                watched: false,
            };
            let updated = SlotData {
                flags,
                kind: SlotKind::Data,
                value,
            };
            publish_symbol(object, heap, symbol, Some((index, meta)), updated);
        }
    }
}

fn write_field_data(object: JsObject, heap: &mut GcHeap, key: &str, offset: u32, value: Value) {
    let mapped = heap.read_payload(object, |body| mapped_argument_cell(body, key));
    if mapped.is_none()
        && heap.read_payload(object, |body| {
            crate::abstract_ops::same_value(&body.data_value(heap, offset as usize), &value, heap)
        })
    {
        return;
    }
    overwrite_slot(object, heap, offset as usize, value);
    if let Some(cell) = mapped {
        mapped_write(heap, cell, value);
    }
}

/// The caller has already proved the key absent on this receiver.
pub(crate) fn append_string(
    object: &mut JsObject,
    heap: &mut GcHeap,
    key: &str,
    atom: AtomId,
    value: Value,
) -> Result<bool, otter_gc::OutOfMemory> {
    define_at(
        object,
        heap,
        key,
        PartialPropertyDescriptor::from_full(&PropertyDescriptor::data(value, true, true, true)),
        atom,
        None,
    )
}

pub(super) fn define_string(
    object: &mut JsObject,
    heap: &mut GcHeap,
    key: &str,
    descriptor: PartialPropertyDescriptor,
) -> Result<bool, otter_gc::OutOfMemory> {
    let atom = crate::isolate_names::names(heap).lookup(key);
    let slot = heap.read_payload(*object, |body| own_atom_slot(heap, body, atom));
    define_at(object, heap, key, descriptor, atom, slot)
}

pub(crate) fn define_at(
    object: &mut JsObject,
    heap: &mut GcHeap,
    key: &str,
    descriptor: PartialPropertyDescriptor,
    atom: AtomId,
    slot: Option<shape_body::ShapeSlot>,
) -> Result<bool, otter_gc::OutOfMemory> {
    let source = match prepare_string(object, heap, key, &descriptor, slot) {
        ControlFlow::Continue(resolved) => resolved,
        ControlFlow::Break(outcome) => return Ok(outcome),
    };
    let mapped = MappedDefine::from(&descriptor);
    let (meta, mut stored) = source.into_flat(heap, object)?;
    let mut offset = slot.map(|slot| slot.offset);
    if let Some(index) = &mut offset {
        let scope = otter_gc::HandleScope::new(heap.handle_stack());
        if let Some(tables) = materialize::prepare(
            object,
            heap,
            std::slice::from_mut(&mut stored),
            &scope,
            None,
            0,
        )? {
            *index = tables.string_index(*index as usize) as u32;
            tables.into_dictionary(*object, heap, None);
        }
        heap.store_with(
            *object,
            stored,
            (*index, meta),
            |body, stored, (index, meta)| body.set_dictionary_slot(index as usize, meta, stored),
        );
    } else {
        let index = heap.read_payload(*object, |body| body_property_count(heap, body));
        let index = reserve_dictionary_append(object, heap, index, &mut stored)?;
        let atom = if atom == AtomId::NONE {
            crate::isolate_names::names_mut(heap).intern(key)
        } else {
            atom
        };
        heap.store_with(
            *object,
            stored,
            (index, atom, meta),
            |body, stored, (index, atom, meta)| {
                body.enter_dictionary_mode(true);
                dict_push_key(body, atom);
                body.push_dictionary_slot(index, meta, stored);
            },
        );
    }
    apply_mapped_arguments_partial_define(object, heap, key, mapped, stored, offset);
    Ok(true)
}

/// Prepare every allocating part of a confirmed dictionary append before
/// publishing either table. A growing key table can relocate the slot table.
pub(super) fn reserve_dictionary_append(
    object: &mut JsObject,
    heap: &mut GcHeap,
    index: usize,
    stored: &mut Value,
) -> Result<usize, otter_gc::OutOfMemory> {
    let pending = std::slice::from_mut(stored);
    let scope = otter_gc::HandleScope::new(heap.handle_stack());
    if let Some(tables) = materialize::prepare(object, heap, pending, &scope, None, 1)? {
        let index = tables.string_index(index);
        tables.install(*object, heap, None);
        return Ok(index);
    }
    ensure_exotic_with_pending_values(object, heap, pending)?;
    reserve_slot_capacity(object, heap, index + 1, pending)?;
    if let Some(keys) = dict_keys_table_for_install(object, heap, None, pending)? {
        let sidecar = heap.read_payload(*object, |body| body.exotic.get());
        heap.store_field(sidecar, keys, |body| &mut body.dictionary_keys);
    }
    Ok(index)
}

/// Write the reserved physical word before switching the shape. Attributes
/// live on the shape, so no side table or dictionary metadata is touched.
pub(super) fn append_shaped(
    object: &otter_gc::Local<'_, ObjectBody>,
    heap: &mut GcHeap,
    child: &otter_gc::Local<'_, shape_body::ShapeBody>,
    index: usize,
    stored: Value,
) {
    let previous = object.read(heap, |body| body.shape);
    let capacity = child.read(heap, shape_body::ShapeBody::inline_capacity);
    object.borrow_mut(heap).publish_root(
        child,
        (capacity, index),
        stored,
        |body, (capacity, index), stored| {
            assert_eq!(
                body.inline_capacity(),
                capacity,
                "shape transition changed object footprint"
            );
            debug_assert_eq!(body.slot_count(), index);
            body.write_reserved_word(index, stored);
            &mut body.shape
        },
    );
    object.read(heap, |body| {
        debug_assert_eq!(body.slot_count(), index + 1);
        body.retire_shape(previous);
        field_type::RetainedFields::for_change(body, previous, index).observe_body(heap, body);
        field_type::observe_append(heap, body.shape, stored);
    });
}

/// Install the resolved slot word and its matching shape without rereading
/// the old descriptor. Only the original field presence matters for arguments.
pub(crate) fn publish_shaped(
    object: &mut JsObject,
    heap: &mut GcHeap,
    key: &str,
    mapped: MappedDefine,
    offset: Option<u32>,
    next_shape: ShapeHandle,
    mut stored: Value,
) -> Result<(), otter_gc::OutOfMemory> {
    let scope = otter_gc::HandleScope::new(heap.handle_stack());
    let next_shape = scope.local(next_shape, heap);
    let index = offset.map_or_else(
        || next_shape.read(heap, shape_body::ShapeBody::property_count) as usize - 1,
        |offset| offset as usize,
    );
    reserve_slot_capacity(object, heap, index + 1, std::slice::from_mut(&mut stored))?;
    let owner = scope.local(*object, heap);
    if offset.is_some() {
        let previous = owner.read(heap, |body| body.shape);
        owner
            .borrow_mut(heap)
            .publish_root(&next_shape, index, stored, |body, index, stored| {
                body.set_data_value(index, stored);
                &mut body.shape
            });
        owner.read(heap, |body| {
            assert!(
                !body.is_dictionary(),
                "attribute shape owns all descriptors"
            );
            body.retire_shape(previous);
            field_type::RetainedFields::for_change(body, previous, body.slot_count())
                .observe_body(heap, body);
            field_type::observe_slot(heap, body.shape, index, stored);
        });
    } else {
        append_shaped(&owner, heap, &next_shape, index, stored);
    }
    apply_mapped_arguments_partial_define(object, heap, key, mapped, stored, offset);
    #[cfg(debug_assertions)]
    if offset.is_none() {
        debug_assert_appended_shape_slot(*object, heap);
    }
    Ok(())
}

pub(crate) fn define_symbol(
    object: &mut JsObject,
    heap: &mut GcHeap,
    key: JsSymbol,
    descriptor: PartialPropertyDescriptor,
    allow_new: bool,
) -> Result<bool, otter_gc::OutOfMemory> {
    let Some((location, existing)) =
        heap.read_payload(*object, |body| symbol_slots::own_slot(heap, body, key))
    else {
        if !allow_new {
            return Ok(false);
        }
        return append_symbol(object, heap, key, descriptor.complete_for_new_property());
    };
    let Some(updated) = descriptor_core::validate_and_apply_partial(&existing, &descriptor, heap)
    else {
        return Ok(false);
    };
    if identical(&existing, &updated, heap) {
        return Ok(true);
    }
    match location {
        SlotLocation::Field(offset)
            if existing.kind.is_data()
                && updated.kind.is_data()
                && existing.flags == updated.flags =>
        {
            write_layout_slot(object, heap, offset as usize, updated.value);
        }
        SlotLocation::Field(offset) => materialize::replace_symbol(object, heap, offset, updated)?,
        SlotLocation::Symbol { index, flags } => {
            let previous = SlotMeta {
                flags,
                is_accessor: !existing.kind.is_data(),
                watched: false,
            };
            publish_symbol(*object, heap, key, Some((index, previous)), updated);
        }
    }
    Ok(true)
}

/// Append a known-absent symbol without searching the shape or table again.
pub(crate) fn append_symbol(
    object: &mut JsObject,
    heap: &mut GcHeap,
    key: JsSymbol,
    mut descriptor: PropertyDescriptor,
) -> Result<bool, otter_gc::OutOfMemory> {
    if !key.is_private_name() && !is_extensible(*object, heap) {
        return Ok(false);
    }
    if symbol_slots::append_shaped(object, heap, key, &mut descriptor)? {
        return Ok(true);
    }
    let mut rooted_key = Value::symbol(key);
    reserve_symbol_prop_capacity(object, heap, 1, &mut |visitor| {
        rooted_key.trace_body(visitor);
        descriptor.pelt_trace(visitor);
    })?;
    let key = rooted_key.as_symbol(heap).expect("rooted symbol");
    let updated = SlotData::from_descriptor(descriptor);
    publish_symbol(*object, heap, key, None, updated);
    Ok(true)
}

fn publish_symbol(
    object: JsObject,
    heap: &mut GcHeap,
    key: JsSymbol,
    previous: Option<(usize, SlotMeta)>,
    updated: SlotData,
) {
    let next = SlotMeta {
        flags: updated.flags,
        is_accessor: !updated.kind.is_data(),
        watched: false,
    };
    let index = previous.map(|(index, _)| index);
    let previous = previous.map(|(_, meta)| meta);
    let table = heap.edit_current(object, (previous, next), |body, (previous, next)| {
        if let Some(previous) = previous {
            descriptor_mutation::DescriptorChanges::for_slot(previous, next).retire(body);
        } else if body.is_dictionary() {
            body.edit_exotic(|exotic| exotic.dictionary_shape_id = next_shape_id());
        }
        body.invalidate_prototype_proofs();
        body.with_exotic(|exotic| exotic.symbol_props)
            .expect("symbol table reserved before publication")
    });
    super::symbol_table::put_descriptor(heap, table, index, key, updated.to_descriptor());
}

#[cfg(test)]
mod tests;
