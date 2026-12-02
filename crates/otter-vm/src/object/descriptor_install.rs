//! Rooted ordinary descriptor installation with distinct rejection and OOM.
//!
//! # Contents
//! - Full descriptors enter the same partial validation algorithm.
//! - String installs prepare accessor cells, banks and dictionary metadata.
//! - An already resolved ordinary append uses existing dictionary capacity
//!   without reserving or rebuilding any bank.
//! - Symbol installs take a hidden-class slot first (`super::symbol_slots`), then
//!   keep the key and incoming values rooted across table growth.
//!
//! # Invariants
//! - `Ok(false)` means an ECMAScript descriptor rejection, never allocation failure.
//! - Actual receiver and incoming fields are rewritten through every allocation.
//! - Rejecting and identical descriptors do not allocate or retire watched proofs.
//! - A shaped definition carries its proven slot offset across shape preparation.
//! - Prepared metadata stays rooted until a non-allocating publication.
//! - No object payload borrow encloses allocation or collection.
//!
//! # See also
//! - `super::descriptor_core` owns ValidateAndApplyPropertyDescriptor.
//! - `super::descriptor_mutation` retires watched dictionary proofs before writes.

use super::*;
use crate::rooting::RootScopeExt;

/// The append index if keys, attributes and words already have capacity.
/// The caller has established ordinary dictionary state and a missing key.
pub(super) fn dictionary_append_index(body: &ObjectBody) -> Option<usize> {
    let keys = body.dict_keys()?;
    let index = keys.len();
    if index == keys.capacity() || index >= body.slab_capacity() {
        return None;
    }
    let metadata = slot_meta_body_of(body.exotic()?.slots)?;
    // SAFETY: the dictionary body keeps the table alive throughout this
    // payload borrow. Both tables and the word bank share one slot order.
    let metadata = unsafe { &*metadata };
    debug_assert_eq!(metadata.len(), index);
    (index < metadata.capacity()).then_some(index)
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
    heap.with_payload(object, |body| {
        debug_assert_eq!(dictionary_append_index(body), Some(index));
        debug_assert_eq!(body.dictionary_index_get(atom), None);
        body.enter_dictionary_mode(true);
        dict_push_key(body, atom);
        body.push_slot(index, SlotMeta::data_default(), value);
    });
    record_slot_write(heap, object, value);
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

fn resolve_string(
    object: JsObject,
    heap: &GcHeap,
    key: &str,
    descriptor: &PartialPropertyDescriptor,
    offset: Option<u32>,
) -> Result<SlotData, bool> {
    let slot = if let Some(offset) = offset {
        let current = heap.read_payload(object, |body| body.slot_data(heap, offset as usize));
        let Some(updated) = descriptor_core::validate_and_apply_partial(&current, descriptor, heap)
        else {
            return Err(false);
        };
        if identical(&current, &updated, heap)
            && heap
                .read_payload(object, |body| mapped_argument_cell(body, key))
                .is_none()
        {
            return Err(true);
        }
        updated
    } else {
        if !is_extensible(object, heap) {
            return Err(false);
        }
        SlotData::from_descriptor(descriptor.complete_for_new_property())
    };
    Ok(slot)
}

pub(super) fn define_string(
    object: &mut JsObject,
    heap: &mut GcHeap,
    key: &str,
    mut descriptor: PartialPropertyDescriptor,
) -> Result<bool, otter_gc::OutOfMemory> {
    let atom = crate::isolate_names::names(heap).lookup(key);
    let offset = heap.read_payload(*object, |body| body_offset_of_named_atom(heap, body, atom));
    let source = match resolve_string(*object, heap, key, &descriptor, offset) {
        Ok(resolved) => resolved,
        Err(outcome) => return Ok(outcome),
    };
    // A data-value update with unchanged attributes needs no sidecar, shape,
    // slab or accessor cell. This is the same publication owner for Define
    // and ordinary Set, including mapped-parameter alias writes.
    if let Some(offset) = offset
        && source.kind.is_data()
        && heap.read_payload(*object, |body| body.slot_attrs(heap, offset as usize))
            == (source.flags, false)
    {
        let stored = source.value;
        write_layout_slot(object, heap, offset as usize, stored);
        if descriptor.value.is_some() {
            descriptor.value = Some(stored);
        }
        apply_mapped_arguments_partial_define(object, heap, key, descriptor, Some(offset))?;
        return Ok(true);
    }
    let mut stored = Value::undefined();
    let mut roots = otter_gc::RootScope::new(heap);
    // SAFETY: the caller slot and local slots stay stationary until this owner
    // returns; the descriptor is cloned for the non-allocating mapped commit.
    unsafe {
        roots.add_object(object);
        roots.add_value(&mut stored);
        roots.add_pelt(&mut descriptor);
    }
    let (meta, value) = source.into_flat(heap, object)?;
    stored = value;
    ensure_exotic(object, heap)?;
    if offset.is_some() {
        materialize_slots_with_pending_values(object, heap, std::slice::from_mut(&mut stored))?;
        heap.with_payload(*object, |body| {
            body.set_slot(offset.unwrap() as usize, meta, stored, None)
        });
    } else {
        if heap.read_payload(*object, |body| {
            symbol_slots::shaped_symbol_count(heap, body)
        }) > 0
        {
            materialize_slots_with_pending_values(object, heap, std::slice::from_mut(&mut stored))?;
        }
        let index = heap.read_payload(*object, |body| body_property_count(heap, body));
        let keys = dictionary_keys_for_shape_transition(heap, *object, None);
        let metas = slot_metas_for_shape_transition(heap, *object, None);
        reserve_slot_capacity(object, heap, index + 1, std::slice::from_mut(&mut stored))?;
        reserve_slot_meta_capacity(object, heap, index + 1, std::slice::from_mut(&mut stored))?;
        // SAFETY: prepared metadata is kept in the same heap's handle arena
        // while the later table allocation can perform a full collection.
        let handles = unsafe { otter_gc::HandleScope::from_ptr(heap.handle_stack_ptr()) };
        let table = slot_meta_table_for_install(
            object,
            heap,
            &metas,
            index + 1,
            std::slice::from_mut(&mut stored),
        )?
        .map(|table| handles.local(table));
        let keys = dict_keys_table_for_install(
            object,
            heap,
            keys.as_deref(),
            std::slice::from_mut(&mut stored),
        )?
        .map(|table| handles.local(table));
        let table = table.map(|table| table.get());
        let keys = keys.map(|table| table.get());
        let atom = if atom == AtomId::NONE {
            crate::isolate_names::names_mut(heap).intern(key)
        } else {
            atom
        };
        heap.with_payload(*object, |body| {
            body.enter_dictionary_mode(true);
            if let Some(table) = table {
                body.exotic_mut().slots = table;
            }
            if let Some(keys) = keys {
                body.exotic_mut().dictionary_keys = keys;
            }
            dict_push_key(body, atom);
            body.push_slot(index, meta, stored);
        });
        let sidecar = heap.read_payload(*object, |body| body.exotic.get());
        if let Some(table) = table {
            heap.record_write(sidecar, &table);
        }
        if let Some(keys) = keys {
            heap.record_write(sidecar, &keys);
        }
    }
    if descriptor.value.is_some() && !meta.is_accessor {
        descriptor.value = Some(stored);
    }
    apply_mapped_arguments_partial_define(object, heap, key, descriptor.clone(), offset)?;
    record_slot_write(heap, *object, stored);
    Ok(true)
}

pub(super) fn define_string_with_shape(
    object: &mut JsObject,
    heap: &mut GcHeap,
    key: &str,
    mut descriptor: PartialPropertyDescriptor,
    offset: Option<u32>,
    mut next_shape: ShapeHandle,
) -> Result<bool, otter_gc::OutOfMemory> {
    let source = match resolve_string(*object, heap, key, &descriptor, offset) {
        Ok(resolved) => resolved,
        Err(outcome) => return Ok(outcome),
    };
    let mut stored = Value::undefined();
    let mut roots = otter_gc::RootScope::new(heap);
    // SAFETY: all registered slots remain stationary through publication.
    unsafe {
        roots.add_object(object);
        roots.add_value(&mut stored);
        roots.add_raw_slot((&mut next_shape as *mut ShapeHandle).cast::<RawGc>());
        roots.add_pelt(&mut descriptor);
    }
    let (meta, value) = source.into_flat(heap, object)?;
    stored = value;
    let index = offset.map_or_else(
        || shape_body::shape_property_count(heap, next_shape) as usize - 1,
        |offset| offset as usize,
    );
    reserve_slot_capacity(object, heap, index + 1, std::slice::from_mut(&mut stored))?;
    let physical = stored;
    heap.with_payload(*object, |body| {
        if offset.is_some() {
            body.set_slot(index, meta, physical, Some(next_shape));
        } else {
            debug_assert_object_shape_handle(next_shape, "shape-slot store");
            assert_eq!(
                body.inline_capacity(),
                shape_body::inline_capacity_of(next_shape),
                "shape transition changed object footprint"
            );
            body.invalidate_prototype_proofs();
            body.adopt_shape(next_shape);
            body.push_slot(index, meta, physical);
        }
    });
    if descriptor.value.is_some() && !meta.is_accessor {
        descriptor.value = Some(stored);
    }
    apply_mapped_arguments_partial_define(object, heap, key, descriptor.clone(), offset)?;
    record_slot_write(heap, *object, stored);
    record_exotic_write(heap, *object, &next_shape);
    #[cfg(debug_assertions)]
    if offset.is_none() {
        debug_assert_appended_shape_slot(*object, heap);
    }
    Ok(true)
}

pub(super) fn define_symbol(
    object: &mut JsObject,
    heap: &mut GcHeap,
    key: JsSymbol,
    mut descriptor: PartialPropertyDescriptor,
) -> Result<bool, otter_gc::OutOfMemory> {
    if let Some(outcome) = symbol_slots::define_shaped(object, heap, key, &mut descriptor)? {
        return Ok(outcome);
    }
    let existing = heap.read_payload(*object, |body| {
        body.symbol_props()
            .iter()
            .find(|(symbol, _)| symbol.ptr_eq(key))
            .map(|(_, slot)| slot.clone())
    });
    let append = existing.is_none();
    if let Some(existing) = existing {
        let Some(updated) =
            descriptor_core::validate_and_apply_partial(&existing, &descriptor, heap)
        else {
            return Ok(false);
        };
        if identical(&existing, &updated, heap) {
            return Ok(true);
        }
        if existing.kind.is_data() && updated.kind.is_data() && existing.flags == updated.flags {
            let stored = updated.value;
            heap.with_payload(*object, |body| {
                body.invalidate_prototype_proofs();
                let table = body
                    .symbol_props_mut()
                    .expect("existing symbol owns its table");
                assert!(
                    table.descriptor(key).is_some(),
                    "validated symbol remains present without JS or allocation"
                );
                table.put_descriptor(key, updated.to_descriptor());
            });
            record_symbol_entry_write(heap, *object, &key, &stored);
            return Ok(true);
        }
    } else if !key.is_private_name() && !is_extensible(*object, heap) {
        return Ok(false);
    }
    let mut key = Value::symbol(key);
    let mut roots = otter_gc::RootScope::new(heap);
    // SAFETY: receiver, key and incoming descriptor stay in their actual slots
    // until reservation completes; all later accesses reload their current values.
    unsafe {
        roots.add_object(object);
        roots.add_value(&mut key);
        roots.add_pelt(&mut descriptor);
    }
    if append {
        reserve_symbol_prop_capacity(object, heap, 1, &mut |_| {})?;
    }
    let current_key = key.as_symbol(heap).expect("rooted key stays a Symbol");
    let existing = heap.read_payload(*object, |body| {
        body.symbol_props()
            .iter()
            .position(|(symbol, _)| symbol.ptr_eq(current_key))
            .map(|index| (index, body.symbol_props()[index].1.clone()))
    });
    let (index, updated) = match existing {
        Some((index, slot)) => (
            Some(index),
            descriptor_core::validate_and_apply_partial(&slot, &descriptor, heap)
                .expect("validated without intervening JS"),
        ),
        None => (
            None,
            SlotData::from_descriptor(descriptor.complete_for_new_property()),
        ),
    };
    let previous = heap.read_payload(*object, |body| {
        index.map(|index| {
            let slot = &body.symbol_props()[index].1;
            SlotMeta {
                flags: slot.flags,
                is_accessor: !slot.kind.is_data(),
                watched: false,
            }
        })
    });
    let next = SlotMeta {
        flags: updated.flags,
        is_accessor: !updated.kind.is_data(),
        watched: false,
    };
    let barrier = updated.to_descriptor();
    heap.with_payload(*object, |body| {
        if let Some(previous) = previous {
            descriptor_mutation::DescriptorChanges::for_slot(previous, next).retire(body);
        } else if body.is_dictionary() {
            body.exotic_mut().dictionary_shape_id = next_shape_id();
        }
        body.invalidate_prototype_proofs();
        let table = body
            .symbol_props_mut()
            .expect("symbol table reserved before publication");
        table.put_descriptor(current_key, updated.to_descriptor());
    });
    record_symbol_entry_write(heap, *object, &current_key, &barrier);
    Ok(true)
}

#[cfg(test)]
mod tests;
