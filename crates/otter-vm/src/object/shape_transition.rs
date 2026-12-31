//! Store-property shape transitions and IC replay guards.
//!
//! This module is the internal contract between ordinary object storage and
//! monomorphic property inline caches. It owns the rules for when a named
//! `StoreProperty` may be replayed as a shape transition and which receiver /
//! prototype facts must be revalidated before replay.
//!
//! # Contents
//! - [`StorePropertyTransition`] — frozen replay record for one own-slot add.
//! - [`StorePropertyTransitionKind`] — explicit transition categories cached by
//!   StoreProperty ICs.
//! - [`StorePropertyAppend`] — prove an absent own key and a writable chain
//!   once, then publish the child shape and slot after preparation.
//! - [`super::append_cached_field`] publishes resident IC hits without reservation.
//! - [`StorePropertyTransition::commit`] owns dictionary and capacity growth after publication.
//! - [`shape_store`] — what a named store does to any object of one exact
//!   shape, from the shape, its interned children and the live chain alone.
//!
//! # Invariants
//! - Replay only applies to fast-shape ordinary objects. Preparation leaves
//!   the receiver unchanged and holds no moving pointers except its slots
//!   explicitly rooted by the caller during child interning.
//! - A resident append barriers both edges in one noncollecting store.
//! - Replay guards run before sidecar or slab growth, so a failed probe is
//!   allocation-free and cannot relocate a caller-owned receiver handle.
//! - Capture and replay publish Value-valid words without changing layout for
//!   numeric representation; every structural guard precedes allocation or writes.
//! - Allocation failure after a matched transition propagates as OOM; it is
//!   never converted into a miss that could reuse a stale receiver.
//! - Receiver shapes fix prototype identity. A shared validity cell proves
//!   inherited absence or writable data; prototype mutation invalidates it
//!   before publication. A miss never traverses the old chain.
//! - Generated stores into watched prototypes enter the mutation boundary
//!   before committing, so they cannot bypass invalidation.
//! - Accessors, proxies, string wrapper objects, non-writable inherited data,
//!   and dictionary-compatible objects remain fallback paths. Writable
//!   inherited data at any depth is shadowed under the chain's proof.
//!
//! # See also
//! - [`crate::property_ic`]
//! - [`crate::property_dispatch`]

#![forbid(unsafe_code)]

use super::prototype_validity::{PrototypeValidity, chain_validity};
use super::{
    JsObject, ObjectBody, ObjectPrototype, PropertyLookup, ShapeHandle, ShapeId, SlotMeta,
    lookup_own_atom, prototype_value_in,
};
use crate::Value;
use crate::heap_read::CurrentMutation as _;
use crate::heap_read::CurrentPayload as _;
use crate::heap_read::RootCurrent as _;
use crate::property_atom::{AtomId, AtomizedPropertyKey};
#[cfg(test)]
use otter_gc::raw::LocalTransfer as _;
use std::sync::Arc;

/// Atom-aware hidden-class transition for adding one ordinary own data slot.
#[derive(Debug, Clone)]
pub(crate) struct StorePropertyTransition {
    /// Shape observed before adding the property.
    pub(crate) from_shape_id: ShapeId,
    /// Atomized named-property key from the executable context.
    pub(crate) atom_id: AtomId,
    /// Either a live shape or the destination dictionary identity.
    pub(crate) target: TransitionTarget,
    /// Transition category and replay guard.
    pub(crate) kind: StorePropertyTransitionKind,
    /// Slot offset added by this transition.
    pub(crate) slot: u16,
}

/// Explicit StoreProperty transition categories.
#[derive(Debug, Clone)]
pub(crate) enum StorePropertyTransitionKind {
    /// Existing receiver had `null` prototype and added a new own data slot.
    OwnAdd,
    /// An ordinary prototype chain had no inherited property of this name.
    PrototypeChainMissing {
        /// Shared proof invalidated by any mutation along the chain.
        validity: Arc<PrototypeValidity>,
    },
    /// A link of the ordinary prototype chain had writable data of this name;
    /// the appended own property shadows it.
    PrototypeWritableData {
        /// Shared proof includes descriptor and value mutations.
        validity: Arc<PrototypeValidity>,
    },
}

impl StorePropertyTransitionKind {
    fn is_live(&self) -> bool {
        match self {
            Self::OwnAdd => true,
            Self::PrototypeChainMissing { validity } | Self::PrototypeWritableData { validity } => {
                validity.is_valid()
            }
        }
    }
}

/// Apply a resolved data assignment and capture replay metadata.
///
/// Callers must only use this after ordinary `[[Set]]` selected
/// [`PropertyLookup`]-compatible data assignment. The helper deliberately
/// refuses unsupported object/prototype shapes instead of approximating.
#[cfg(test)]
pub(crate) fn capture_store_property_transition(
    obj: JsObject,
    heap: &mut otter_gc::GcHeap,
    key: AtomizedPropertyKey<'_>,
    value: &Value,
) -> Option<StorePropertyTransition> {
    // Symbol-keyed slots leave the hidden class through the ordinary
    // dictionary conversion, not this replay.
    if key.symbol_handle().is_some() || super::shape_body::has_symbol_keys(super::shape(obj, heap))
    {
        return None;
    }
    let mut obj = obj;
    let mut stored = *value;
    let index = heap.read_payload(obj, |body| super::body_property_count(heap, body));
    let slot = u16::try_from(index).ok()?;
    let kind = transition_kind(obj, heap, key)?;
    let from_shape_id = super::shape_id(obj, heap);
    if !heap.read_payload(obj, |body| {
        is_fast_shape_body(body)
            && body.extensible()
            && transition_kind_matches_receiver_body(body, &kind)
            && super::body_offset_of_named_atom(heap, body, key.atom().id()).is_none()
    }) {
        return None;
    }
    super::descriptor_install::reserve_dictionary_append(&mut obj, heap, index, &mut stored)
        .ok()?;
    let key_atom = crate::isolate_names::names_mut(heap).intern(key.name());
    let to_shape_id = super::next_shape_id();
    heap.store_with(
        obj,
        stored,
        (to_shape_id, key_atom, index),
        |body, stored, (to_shape_id, key_atom, index)| {
            body.enter_dictionary_mode_as(to_shape_id, true);
            super::dict_push_key(body, key_atom);
            body.push_dictionary_slot(index, SlotMeta::data_default(), stored);
        },
    );
    Some(StorePropertyTransition {
        from_shape_id,
        atom_id: key.atom().id(),
        target: TransitionTarget::Dictionary(to_shape_id),
        kind,
        slot,
    })
}

/// An absent own key and the live prototype proof authorizing an ordinary
/// addition. Preparing this before interning the child avoids allocating
/// shape metadata for a rejected store and re-walking the same chain.
pub(crate) struct StorePropertyAppend {
    pub(crate) parent: ShapeHandle,
    atom: AtomId,
    from_shape_id: ShapeId,
    slot: u16,
    kind: StorePropertyTransitionKind,
}

impl StorePropertyAppend {
    pub(crate) fn prepare(
        obj: JsObject,
        heap: &otter_gc::GcHeap,
        key: AtomizedPropertyKey<'_>,
        has_own_slot: impl FnOnce(ShapeHandle, AtomId) -> bool,
    ) -> Option<Self> {
        Self::prepare_with(obj, heap, key, |parent, prototype| {
            let atom = key.atom().id();
            if atom != AtomId::NONE && has_own_slot(parent, atom) {
                return None;
            }
            append_kind(heap, prototype, key)
        })
    }

    /// Reuse an immediately preceding lookup that proved own absence.
    pub(crate) fn from_absent(
        obj: JsObject,
        heap: &otter_gc::GcHeap,
        key: AtomizedPropertyKey<'_>,
        kind: StorePropertyTransitionKind,
    ) -> Option<Self> {
        Self::prepare_with(obj, heap, key, |_, _| Some(kind))
    }

    fn prepare_with(
        obj: JsObject,
        heap: &otter_gc::GcHeap,
        key: AtomizedPropertyKey<'_>,
        resolve: impl FnOnce(ShapeHandle, ObjectPrototype) -> Option<StorePropertyTransitionKind>,
    ) -> Option<Self> {
        let (parent, prototype) = heap.read_payload(obj, |body| {
            (is_fast_shape_body(body)
                && body.extensible()
                && (key.symbol_handle().is_none()
                    || body.with_symbol_props(heap, |entries| entries.is_empty())))
            .then(|| (body.shape, body.prototype()))
        })?;
        let slot = super::shape_body::property_count_of(parent);
        if slot >= super::MAX_NAMED_FAST_PROPERTIES {
            return None;
        }
        let atom = key.atom().id();
        let kind = resolve(parent, prototype)?;
        Some(Self {
            parent,
            atom,
            from_shape_id: super::shape_body::id_of(parent),
            slot: u16::try_from(slot).ok()?,
            kind,
        })
    }

    /// Commit the prepared write. Reservation may collect; the proof and
    /// exact parent are revalidated before publishing any slot or shape.
    pub(crate) fn install(
        self,
        obj: &mut JsObject,
        heap: &mut otter_gc::GcHeap,
        value: &mut Value,
        child: ShapeHandle,
    ) -> Result<Option<StorePropertyTransition>, otter_gc::OutOfMemory> {
        let index = usize::from(self.slot);
        let (parent, count) =
            heap.read_payload(child, |body| (body.parent(), body.property_count()));
        if parent != self.parent || count as usize != index + 1 || !self.kind.is_live() {
            return Ok(None);
        }
        // Reservation protects the receiver and unpublished slot. The
        // prepared child is not reachable through the receiver until commit.
        let scope = otter_gc::HandleScope::new(heap.handle_stack());
        let child = scope.local(child, heap);
        super::reserve_slot_capacity(obj, heap, index + 1, std::slice::from_mut(value))?;
        if !heap.read_payload(*obj, |body| body.shape == self.parent && body.extensible())
            || !self.kind.is_live()
        {
            return Ok(None);
        }
        super::descriptor_install::append_shaped(
            &scope.local(*obj, heap),
            heap,
            &child,
            index,
            *value,
        );
        let child = super::shape(*obj, heap);
        Ok(Some(StorePropertyTransition {
            from_shape_id: self.from_shape_id,
            atom_id: self.atom,
            target: TransitionTarget::Shape(child),
            kind: self.kind,
            slot: self.slot,
        }))
    }
}

/// Install a real prepared append in heap-only tests that create the child
/// while setting up the fixture.
#[cfg(test)]
pub(crate) fn capture_store_property_transition_with_shape(
    obj: &mut JsObject,
    heap: &mut otter_gc::GcHeap,
    key: AtomizedPropertyKey<'_>,
    value: &mut Value,
    child: ShapeHandle,
) -> Result<Option<StorePropertyTransition>, otter_gc::OutOfMemory> {
    let Some(append) = StorePropertyAppend::prepare(*obj, heap, key, |parent, atom| {
        super::shape_body::shape_slot_of_atom(heap, parent, atom).is_some()
    }) else {
        return Ok(None);
    };
    append.install(obj, heap, value, child)
}

/// Only a dictionary carries a separate identity. A shaped addition uses
/// the live child for layout, observation and publication.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TransitionTarget {
    Shape(ShapeHandle),
    Dictionary(ShapeId),
}

impl TransitionTarget {
    /// The physical cache encodes a dictionary as a null child.
    pub(crate) fn shape(self) -> ShapeHandle {
        match self {
            Self::Shape(child) => child,
            Self::Dictionary(_) => ShapeHandle::null(),
        }
    }
}

impl StorePropertyTransition {
    /// All refusals precede reservation. No cache reference survives GC.
    /// A failed reservation propagates OOM and cannot retry the guest store.
    pub(crate) fn commit(
        &self,
        mut obj: JsObject,
        heap: &mut otter_gc::GcHeap,
        key: AtomizedPropertyKey<'_>,
        mut stored: Value,
    ) -> Result<Option<()>, otter_gc::OutOfMemory> {
        if key.atom().id() != self.atom_id {
            return Ok(None);
        }
        let offset = usize::from(self.slot);
        if !self.kind.is_live()
            || super::shape_id(obj, heap) != self.from_shape_id
            || !heap.read_payload(obj, |body| {
                is_fast_shape_body(body)
                    && body.extensible()
                    && transition_kind_matches_receiver_body(body, &self.kind)
                    && match self.target {
                        TransitionTarget::Shape(child) => {
                            super::shape_body::parent_of(child) == body.shape
                        }
                        TransitionTarget::Dictionary(_) => true,
                    }
            })
        {
            return Ok(None);
        }
        match self.target {
            TransitionTarget::Dictionary(target_shape_id) => {
                if key.symbol_handle().is_some()
                    || super::shape_body::has_symbol_keys(super::shape(obj, heap))
                {
                    return Ok(None);
                }
                super::descriptor_install::reserve_dictionary_append(
                    &mut obj,
                    heap,
                    offset,
                    &mut stored,
                )?;
                let atom = crate::isolate_names::names_mut(heap).intern(key.name());
                heap.store_with(
                    obj,
                    stored,
                    (target_shape_id, atom, offset),
                    |body, stored, (target_shape_id, atom, offset)| {
                        body.enter_dictionary_mode_as(target_shape_id, !body.is_dictionary());
                        super::dict_push_key(body, atom);
                        body.push_dictionary_slot(offset, SlotMeta::data_default(), stored);
                    },
                );
            }
            TransitionTarget::Shape(child) => {
                let scope = otter_gc::HandleScope::new(heap.handle_stack());
                let child = scope.local(child, heap);
                super::reserve_slot_capacity(
                    &mut obj,
                    heap,
                    offset + 1,
                    std::slice::from_mut(&mut stored),
                )?;
                super::descriptor_install::append_shaped(
                    &scope.local(obj, heap),
                    heap,
                    &child,
                    offset,
                    stored,
                );
            }
        }
        Ok(Some(()))
    }
}

#[cfg(test)]
fn transition_kind(
    obj: JsObject,
    heap: &otter_gc::GcHeap,
    key: AtomizedPropertyKey<'_>,
) -> Option<StorePropertyTransitionKind> {
    let prototype = heap.read_payload(obj, |body| {
        is_fast_shape_body(body).then(|| body.prototype())
    })?;
    append_kind(heap, prototype, key)
}

fn append_kind(
    heap: &otter_gc::GcHeap,
    prototype: ObjectPrototype,
    key: AtomizedPropertyKey<'_>,
) -> Option<StorePropertyTransitionKind> {
    match prototype {
        ObjectPrototype::Null => Some(StorePropertyTransitionKind::OwnAdd),
        ObjectPrototype::Object(first) => chain_append_kind(heap, first, key),
        ObjectPrototype::Value(_) | ObjectPrototype::Proxy(_) => None,
    }
}

/// The proof an own append of `key` under the ordinary prototype chain
/// starting at `first` needs: the key is absent from the whole chain, or its
/// first holder has writable data the append shadows.
fn chain_append_kind(
    heap: &impl crate::heap_read::HeapRead,
    first: JsObject,
    key: AtomizedPropertyKey<'_>,
) -> Option<StorePropertyTransitionKind> {
    let mut proto = first;
    for _ in 0..super::PROTO_CHAIN_HARD_CAP {
        if !super::supports_fast_property_ic(proto, heap) {
            return None;
        }
        match lookup_own_atom(proto, heap, key).lookup {
            PropertyLookup::Absent => {}
            PropertyLookup::Data { flags, .. } if flags.writable() => {
                return Some(StorePropertyTransitionKind::PrototypeWritableData {
                    validity: chain_validity(first, heap)?,
                });
            }
            PropertyLookup::Data { .. } | PropertyLookup::Accessor { .. } => return None,
        }
        if prototype_value_in(proto, heap).is_none() {
            return Some(StorePropertyTransitionKind::PrototypeChainMissing {
                validity: chain_validity(first, heap)?,
            });
        }
        proto = super::prototype_in(proto, heap)?;
    }
    None
}

/// What a named `[[Set]]` of `key` does to any extensible ordinary object of
/// the exact `shape`, as far as the shape, its interned children and the live
/// prototype chain fix it.
#[derive(Debug, Clone)]
pub(crate) enum ShapeStore {
    /// Overwrite the existing own writable data slot.
    Own(super::FieldLocation),
    /// Append the slot at `field` and publish the interned `child`, under the
    /// chain proof `kind` names.
    Append {
        child: ShapeHandle,
        field: super::FieldLocation,
        kind: StorePropertyTransitionKind,
    },
}

/// [`ShapeStore`] of `key` on objects of `shape`. `None` for a non-ordinary
/// shape, an accessor or read-only own property, a key never appended to
/// this shape, an append outside its inline geometry, or a chain whose
/// holder forbids the append. Reads only; never allocates.
pub(crate) fn shape_store(
    heap: &impl crate::heap_read::HeapRead,
    shape: ShapeHandle,
    key: AtomizedPropertyKey<'_>,
) -> Option<ShapeStore> {
    use super::shape_body;
    let atom = key.atom().id();
    if shape.is_null()
        || atom == AtomId::NONE
        || shape_body::state_of(shape) != super::ShapeState::ORDINARY
    {
        return None;
    }
    if let Some(slot) = shape_body::shape_slot_of_atom(heap, shape, atom) {
        return (!slot.is_accessor && slot.flags.writable()).then(|| {
            ShapeStore::Own(super::FieldLocation::for_slot(
                slot.offset,
                shape_body::inline_capacity_of(shape),
            ))
        });
    }
    let child = super::shape_interner::ShapeInterner::data_child(heap, shape, atom)?;
    let field = shape_body::append_field(shape, child)?;
    let kind = match shape_body::prototype_of(shape) {
        shape_body::ShapePrototype::Null => StorePropertyTransitionKind::OwnAdd,
        shape_body::ShapePrototype::Object(first) => chain_append_kind(heap, first, key)?,
        shape_body::ShapePrototype::Value(_) => return None,
    };
    Some(ShapeStore::Append { child, field, kind })
}

fn transition_kind_matches_receiver_body(
    body: &ObjectBody,
    kind: &StorePropertyTransitionKind,
) -> bool {
    matches!(
        (kind, &body.prototype()),
        (StorePropertyTransitionKind::OwnAdd, ObjectPrototype::Null)
            | (
                StorePropertyTransitionKind::PrototypeChainMissing { .. }
                    | StorePropertyTransitionKind::PrototypeWritableData { .. },
                ObjectPrototype::Object(_),
            )
    )
}

fn is_fast_shape_body(body: &ObjectBody) -> bool {
    super::shape_cache::supports_fast_property_ic(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matched_transition_allocation_failure_is_not_a_cache_miss() {
        let mut interp = crate::Interpreter::with_string_heap_cap(4 * 1024 * 1024)
            .expect("fixture interpreter bootstrap");
        {
            let scope = otter_gc::HandleScope::new(interp.gc_heap().handle_stack());
            let first = scope.local(
                interp.alloc_bare_object().expect("first receiver"),
                interp.gc_heap(),
            );
            let second = scope.local(
                interp.alloc_bare_object().expect("second receiver"),
                interp.gc_heap(),
            );
            let key = super::super::intern_fixture_key(interp.gc_heap_mut(), "x");
            let transition = capture_store_property_transition(
                first.for_store(interp.gc_heap()),
                interp.gc_heap_mut(),
                key,
                &Value::boolean(true),
            )
            .expect("capture an allocating dictionary transition");
            assert!(matches!(transition.target, TransitionTarget::Dictionary(_)));
            assert_eq!(
                super::super::shape_id(second.for_store(interp.gc_heap()), interp.gc_heap()),
                transition.from_shape_id
            );
            // A bootstrap allocation may survive its first collection. Settle
            // the live set before filling the cap so emergency GC cannot simply
            // reclaim unrelated bootstrap garbage and make the request succeed.
            let mut settled = false;
            for round in 0..8 {
                let before = interp.gc_heap().stats().allocated_bytes;
                interp
                    .gc_heap_mut()
                    .collect_full(&mut |_| {})
                    .expect("settle live heap");
                if round > 0 && before == interp.gc_heap().stats().allocated_bytes {
                    settled = true;
                    break;
                }
            }
            assert!(settled, "bootstrap live set must stabilize");
            let stats = interp.gc_heap().stats();
            // Admission recomputes allocated + reserved after emergency GC;
            // explicit collection leaves the conservative tracked counter intact.
            let remaining =
                stats.max_heap_bytes - stats.allocated_bytes as u64 - stats.reserved_bytes;
            interp
                .gc_heap_mut()
                .reserve_bytes(remaining)
                .expect("fill cap");
            let before = (
                interp.gc_heap().tracked_bytes(),
                interp.gc_heap().gc_cycle_counts(),
            );
            let result = transition.commit(
                second.for_store(interp.gc_heap()),
                interp.gc_heap_mut(),
                key,
                Value::null(),
            );
            assert!(
                matches!(result, Err(otter_gc::OutOfMemory::HeapCapExceeded { .. })),
                "{result:?}: before={before:?}, after={:?}, cycles={:?}",
                interp.gc_heap().tracked_bytes(),
                interp.gc_heap().gc_cycle_counts()
            );
            assert_ne!(
                interp.gc_heap().gc_cycle_counts(),
                before.1,
                "allocation must attempt GC before refusal"
            );
            assert_eq!(
                super::super::get_own(second.for_store(interp.gc_heap()), interp.gc_heap(), "x"),
                None
            );
            interp.gc_heap_mut().release_bytes(remaining);
        }
    }
}
