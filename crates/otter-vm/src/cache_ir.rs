//! Resolve a named property for the VM's site and shared caches.
//!
//! # Contents
//! - [Lookup] is one result of an own-slot check or a bounded prototype walk.
//! - [resolve_atom] starts on a shaped receiver. [resolve_chain] starts
//!   past a receiver whose own table the caller has already checked.
//! - [resolve_proved_inherited_atom_data_slot] only reads existing proofs.
//!
//! # Invariants
//! - One descriptor lookup per visited object. No guest code or GC.
//! - Only a verified null terminator proves absence. Opaque links, missing
//!   proofs and depth exhaustion cannot grant cache entries. A current
//!   descriptor survives a failed proof. Otherwise resume at the first
//!   unchecked link, carrying the original lookup depth.
//! - Inherited answers carry the validity of the first prototype, including
//!   when a dictionary receiver's own table can shadow that answer.
//!
//! # See also
//! [object::prototype_validity] owns the proof, [crate::property_ic] its handlers.

use crate::object::prototype_validity::{PrototypeValidity, capture_chain, current_chain_validity};
use std::sync::Arc;

use crate::object::{self, AtomOwnPropertyHit, ShapeId};
use crate::property_atom::AtomizedPropertyKey;
use crate::{JsObject, Value};

/// Where a named data property lives relative to the receiver, and what it
/// currently holds.
#[derive(Debug, Clone)]
pub(crate) struct ResolvedDataSlot {
    pub(crate) validity: Option<Arc<PrototypeValidity>>,
    pub(crate) holder_root: object::ShapeHandle,
    pub(crate) holder_root_id: ShapeId,
    /// Holder category: `0` for own data, `1` for inherited data at any depth.
    pub(crate) hops: u8,
    /// The holder's own-slot hit, guarded by its shape.
    pub(crate) hit: AtomOwnPropertyHit,
    /// The value the slot holds right now.
    pub(crate) value: Value,
    /// Whether the resolved data descriptor accepts an ordinary assignment.
    pub(crate) is_writable: bool,
}

/// An accessor a prototype of the receiver owns, under the receiver's chain
/// proof.
#[derive(Debug, Clone)]
pub(crate) struct ResolvedAccessorSlot {
    pub(crate) validity: Arc<PrototypeValidity>,
    pub(crate) holder_root: object::ShapeHandle,
    pub(crate) holder_root_id: ShapeId,
    /// The holder's own-slot hit, guarded by its shape. The slot holds the
    /// accessor's cell.
    pub(crate) hit: AtomOwnPropertyHit,
    /// `[[Get]]`, when the accessor has one.
    pub(crate) getter: Option<Value>,
    /// `[[Set]]`, when the accessor has one.
    pub(crate) setter: Option<Value>,
}

/// A descriptor and the proof required to reuse it. An accessor without
/// a getter is still present, and shadows the rest of the chain.
#[derive(Debug, Clone)]
pub(crate) enum Lookup {
    Data(ResolvedDataSlot),
    OwnAccessor {
        hit: AtomOwnPropertyHit,
        getter: Option<Value>,
        setter: Option<Value>,
    },
    Accessor(ResolvedAccessorSlot),
    Absent(Option<Arc<PrototypeValidity>>),
    /// The first descriptor is definitive for this operation only.
    Uncached(object::PropertyLookup),
    /// An ordinary prefix was checked. Continue before any allocation.
    Resume {
        base: Value,
        hops: usize,
    },
    /// No part of the source operation has been discharged.
    Unknown,
}

/// Check the receiver once. A nonordinary prototype does not invalidate
/// ordinary own data, but it cannot establish an inherited or absent key.
pub(crate) fn resolve_atom(
    obj: JsObject,
    heap: &otter_gc::GcHeap,
    key: AtomizedPropertyKey<'_>,
) -> Lookup {
    if !object::supports_fast_own_property_ic(obj, heap) {
        return Lookup::Unknown;
    }
    resolve_own(object::lookup_own_atom(obj, heap, key))
        .unwrap_or_else(|| resolve_chain(obj, heap, key))
}

/// Decode one storage lookup. A missing own property leaves continuation
/// to its semantic owner, which may be different from the storage object.
pub(crate) fn resolve_own(own: object::AtomPropertyLookup) -> Option<Lookup> {
    Some(match (own.hit, own.lookup) {
        (Some(hit), object::PropertyLookup::Data { value, flags }) => {
            Lookup::Data(ResolvedDataSlot {
                hops: 0,
                validity: None,
                holder_root: object::ShapeHandle::null(),
                holder_root_id: ShapeId::UNASSIGNED,
                hit,
                value,
                is_writable: flags.writable(),
            })
        }
        (Some(hit), object::PropertyLookup::Accessor { getter, setter, .. }) => {
            Lookup::OwnAccessor {
                hit,
                getter,
                setter,
            }
        }
        (_, object::PropertyLookup::Absent) => return None,
        (_, own) => Lookup::Uncached(own),
    })
}

pub(crate) fn resolve_chain(
    obj: JsObject,
    heap: &otter_gc::GcHeap,
    key: AtomizedPropertyKey<'_>,
) -> Lookup {
    let Some(proto) = object::prototype_value(obj, heap) else {
        return Lookup::Absent(None);
    };
    let Some(first) = proto.as_object() else {
        return Lookup::Resume {
            base: proto,
            hops: 1,
        };
    };
    if let Some(validity) = current_chain_validity(first, heap) {
        return walk_proved(first, heap, key, validity);
    }
    // Capture must reach null even if lookup finds the property early.
    // The current operation can use the first descriptor even if a later
    // link prevents the cache from publishing a proof.
    let mut found = None;
    let validity = capture_chain(first, heap, |proto| {
        if found.is_none() {
            if !object::supports_fast_property_ic(proto, heap) {
                return None;
            }
            let own = object::lookup_own_atom(proto, heap, key);
            if !matches!(own.lookup, object::PropertyLookup::Absent) {
                found = Some((proto, own));
            }
        }
        Some(())
    });
    match (found, validity) {
        (Some((holder, own)), Ok(validity)) => inherited(holder, heap, own, validity),
        (Some((_, own)), Err(_)) => Lookup::Uncached(own.lookup),
        (None, Ok(validity)) => Lookup::Absent(Some(validity)),
        (None, Err((base, hops))) => Lookup::Resume { base, hops },
    }
}

/// Existing proof, including compiler reads. Stop at the first descriptor.
fn walk_proved(
    mut proto: JsObject,
    heap: &impl crate::heap_read::HeapRead,
    key: AtomizedPropertyKey<'_>,
    validity: Arc<PrototypeValidity>,
) -> Lookup {
    for hops in 1..object::PROTO_CHAIN_HARD_CAP {
        if !object::supports_fast_property_ic(proto, heap) {
            return Lookup::Resume {
                base: Value::object(proto),
                hops,
            };
        }
        let own = object::lookup_own_atom(proto, heap, key);
        if !matches!(own.lookup, object::PropertyLookup::Absent) {
            return inherited(proto, heap, own, validity);
        }
        let Some(next) = object::prototype_value_in(proto, heap) else {
            return Lookup::Absent(Some(validity));
        };
        let Some(next) = next.as_object() else {
            return Lookup::Resume {
                base: next,
                hops: hops + 1,
            };
        };
        proto = next;
    }
    Lookup::Resume {
        base: Value::object(proto),
        hops: object::PROTO_CHAIN_HARD_CAP,
    }
}

fn inherited(
    holder: JsObject,
    heap: &impl crate::heap_read::HeapRead,
    own: object::AtomPropertyLookup,
    validity: Arc<PrototypeValidity>,
) -> Lookup {
    let Some(hit) = own.hit else {
        return Lookup::Uncached(own.lookup);
    };
    let Some(holder_root) = object::cached_instance_root(holder, heap) else {
        return Lookup::Uncached(own.lookup);
    };
    let holder_root_id = heap.read_payload(holder_root, object::shape_body::ShapeBody::id);
    match own.lookup {
        object::PropertyLookup::Data { value, flags } => Lookup::Data(ResolvedDataSlot {
            hops: 1,
            hit,
            value,
            is_writable: flags.writable(),
            validity: Some(validity),
            holder_root,
            holder_root_id,
        }),
        object::PropertyLookup::Accessor { getter, setter, .. } => {
            Lookup::Accessor(ResolvedAccessorSlot {
                validity,
                holder_root,
                holder_root_id,
                hit,
                getter,
                setter,
            })
        }
        object::PropertyLookup::Absent => unreachable!(),
    }
}

pub(crate) fn resolve_atom_data_slot(
    obj: JsObject,
    heap: &otter_gc::GcHeap,
    key: AtomizedPropertyKey<'_>,
) -> Option<ResolvedDataSlot> {
    match resolve_atom(obj, heap, key) {
        Lookup::Data(data) => Some(data),
        _ => None,
    }
}

pub(crate) fn resolve_atom_inherited_accessor(
    obj: JsObject,
    heap: &otter_gc::GcHeap,
    key: AtomizedPropertyKey<'_>,
) -> Option<ResolvedAccessorSlot> {
    match resolve_atom(obj, heap, key) {
        Lookup::Accessor(accessor) => Some(accessor),
        _ => None,
    }
}

pub(crate) fn resolve_proved_inherited_atom_data_slot(
    first: JsObject,
    heap: &impl crate::heap_read::HeapRead,
    key: AtomizedPropertyKey<'_>,
) -> Option<ResolvedDataSlot> {
    let validity = current_chain_validity(first, heap)?;
    match walk_proved(first, heap, key, validity) {
        Lookup::Data(data) => Some(data),
        _ => None,
    }
}
