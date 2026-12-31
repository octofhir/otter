//! Symbol-keyed own properties held in hidden-class slots.
//!
//! A shaped object keys its symbol properties the way it keys its string
//! ones: the hidden class names each slot by the symbol's property atom, so a
//! symbol read is a shape lookup and objects built alike share one class.
//! The side table ([`super::symbol_table`]) keeps the symbol properties of
//! dictionary objects and every symbol added once the hidden class could not
//! take one.
//!
//! # Contents
//! - [`own_slot`] resolves the storage location and descriptor together.
//! - [`shaped_well_known`] — allocation-free well-known key probe.
//! - [`own_symbol_entries`] — every own symbol property in insertion order.
//! - [`append_shaped`] adds a confirmed missing symbol to a shape.
//! - [super::materialize] moves retained symbol entries to the side table.
//!
//! # Invariants
//! - Hidden-class symbols precede side-table symbols in insertion order: an
//!   append takes a slot only while the side table is empty.
//! - A dictionary object's slots are all string-keyed: every conversion to
//!   dictionary storage moves the class's symbol slots into the side table
//!   ahead of its existing entries.
//! - Attribute changes leave the hidden class first; the side table owns every
//!   descriptor change other than a value write.
//! - Private Names live in the same slots and stay out of every enumeration
//!   and integrity level.
//!
//! # See also
//! - `super::descriptor_install` routes symbol descriptors here first.
//! - `super::shape_interner::ShapeInterner::symbol_child_with_roots` mints the
//!   transitions.

#![forbid(unsafe_code)]

use super::*;
use crate::pelt::PeltField;

/// The value word of an accessor is always undefined, whether the
/// descriptor was read from an accessor cell or a symbol table record.
pub(super) fn own_slot(
    heap: &GcHeap,
    body: &ObjectBody,
    key: JsSymbol,
) -> Option<(SlotLocation, SlotData)> {
    if !body.is_dictionary()
        && shape_body::has_symbol_keys(body.shape)
        && let Some(atom) = key.minted_atom(heap)
        && let Some(slot) = shape_body::shape_slot_of_atom(heap, body.shape, atom)
    {
        let current = body.slot_data(heap, slot);
        return Some((SlotLocation::Field(slot.offset), current));
    }
    body.with_symbol_props(heap, |entries| {
        let (index, current) = entries.find(key.handle())?;
        Some((
            SlotLocation::Symbol {
                index,
                flags: current.flags,
            },
            current,
        ))
    })
}

/// The well-known symbol `tag` when a shaped object's hidden class keys a
/// slot by it, walking the transition chain without collecting it.
#[must_use]
pub(super) fn shaped_well_known(
    heap: &GcHeap,
    body: &ObjectBody,
    tag: crate::symbol::WellKnown,
) -> Option<shape_body::ShapeSlot> {
    if body.is_dictionary() || !shape_body::has_symbol_keys(body.shape) {
        return None;
    }
    let mut shape = body.shape;
    while !shape.is_null() {
        let (parent, slot) = heap.read_payload(shape, |node| {
            let slot = node
                .transition_key()
                .as_symbol()
                .filter(|&key| JsSymbol::from_handle(heap, key).well_known_tag() == Some(tag))
                .map(|_| node.own_slot());
            (node.parent(), slot)
        });
        if slot.is_some() {
            return slot;
        }
        shape = parent;
    }
    None
}

/// Whether slot `index` of a shaped object holds a Private Name.
#[must_use]
pub(super) fn is_private_slot(heap: &GcHeap, body: &ObjectBody, index: usize) -> bool {
    !body.is_dictionary()
        && shape_body::has_symbol_keys(body.shape)
        && shape_body::shape_key_at_offset(heap, body.shape, index as u32)
            .and_then(shape_body::ShapeKey::as_symbol)
            .is_some_and(|key| JsSymbol::from_handle(heap, key).is_private_name())
}

impl ObjectBody {
    pub(crate) fn lookup_symbol_bank(
        &self,
        heap: &GcHeap,
        symbol: crate::symbol::SymbolHandle,
    ) -> PropertyLookup {
        self.with_symbol_props(heap, |entries| {
            entries
                .find(symbol)
                .map_or(PropertyLookup::Absent, |(_, slot)| slot.to_lookup())
        })
    }
}

/// How many of a shaped object's slots are symbol-keyed.
#[must_use]
pub(super) fn shaped_symbol_count(heap: &GcHeap, body: &ObjectBody) -> usize {
    if body.is_dictionary() || !shape_body::has_symbol_keys(body.shape) {
        return 0;
    }
    shape_body::shape_keys_ordered(heap, body.shape)
        .into_iter()
        .filter(|(key, _)| key.as_symbol().is_some())
        .count()
}

/// Every own symbol-keyed property, Private Names included, in insertion
/// order: the hidden-class slots, then the side table.
#[must_use]
pub(super) fn own_symbol_entries(heap: &GcHeap, body: &ObjectBody) -> Vec<(JsSymbol, SlotData)> {
    let mut entries = Vec::new();
    if !body.is_dictionary() && shape_body::has_symbol_keys(body.shape) {
        for (key, slot) in shape_body::shape_keys_ordered(heap, body.shape) {
            if let Some(symbol) = key.as_symbol() {
                entries.push((
                    JsSymbol::from_handle(heap, symbol),
                    body.slot_data(heap, slot),
                ));
            }
        }
    }
    body.with_symbol_props(heap, |slots| slots.extend(heap, &mut entries));
    entries
}

/// The caller has proved absence in both symbol stores.
pub(super) fn append_shaped(
    object: &mut JsObject,
    heap: &mut GcHeap,
    key: JsSymbol,
    descriptor: &mut PropertyDescriptor,
) -> Result<bool, otter_gc::OutOfMemory> {
    let Some(parent) = heap.read_payload(*object, |body| {
        (!body.is_dictionary()
            && body.extensible()
            && body_property_count(heap, body) < MAX_FAST_PROPERTIES as usize
            && body.with_symbol_props(heap, |entries| entries.is_empty()))
        .then_some(body.shape)
    }) else {
        return Ok(false);
    };
    let flags = descriptor.flags;
    let is_accessor = matches!(descriptor.kind, DescriptorKind::Accessor { .. });
    let (child, _) = with_rooted_receiver(object, heap, |heap, _| {
        shape_interner::ShapeInterner::symbol_child_with_roots(
            heap,
            parent,
            key,
            flags,
            is_accessor,
            &mut |visitor| descriptor.pelt_trace(visitor),
        )
    })?;
    let scope = otter_gc::HandleScope::new(heap.handle_stack());
    let child = scope.local(child, heap);
    let source = SlotData::from_descriptor(descriptor.clone());
    let (_, mut stored) = source.into_flat(heap, object)?;
    let index = child.read(heap, shape_body::ShapeBody::property_count) as usize - 1;
    reserve_slot_capacity(object, heap, index + 1, std::slice::from_mut(&mut stored))?;
    descriptor_install::append_shaped(&scope.local(*object, heap), heap, &child, index, stored);
    Ok(true)
}
