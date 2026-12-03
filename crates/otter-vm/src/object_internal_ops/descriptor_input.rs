//! Read ordinary data descriptor literals for ToPropertyDescriptor.
//!
//! # Contents
//! - `DescriptorInputs` caches the slots of the four data descriptor fields.
//!
//! # Invariants
//! - Only an ordinary shaped receiver with no exotic sidecar is admitted.
//!   Its prototype is null or the current realm's ordinary root prototype.
//! - Receiver and parent layout IDs are never reused. A getter, setter field,
//!   or inherited descriptor field takes the observable Has/Get algorithm.
//!   Cached plans contain no values or GC handles.
//!
//! # See also
//! - `super::keys` owns the complete ordered ToPropertyDescriptor operation.

use crate::object::{self, JsObject, PartialPropertyDescriptor, PropertyLookup, ShapeId};
use otter_gc::GcHeap;

const FIELDS: [&str; 4] = ["enumerable", "configurable", "value", "writable"];

#[derive(Clone, Copy)]
struct Plan {
    receiver: ShapeId,
    parent: Option<ShapeId>,
    slots: [Option<u16>; 4],
}

#[derive(Default)]
pub(crate) struct DescriptorInputs {
    plans: [Option<Plan>; 8],
}

impl DescriptorInputs {
    pub(super) fn read(
        &mut self,
        obj: JsObject,
        heap: &GcHeap,
        object_prototype: Option<JsObject>,
    ) -> Option<PartialPropertyDescriptor> {
        let (receiver, parent) = object::plain_record::layout(obj, heap, object_prototype)?;
        let parent_id = parent.map(|parent| object::shape_id(parent, heap));
        let entry = &mut self.plans[receiver.raw() as usize % 8];
        let plan = match *entry {
            Some(plan) if (plan.receiver, plan.parent) == (receiver, parent_id) => plan,
            _ => {
                if parent.is_some_and(|parent| {
                    object::state_in(parent, heap).is_opaque()
                        || object::prototype_value(parent, heap).is_some()
                        || FIELDS.iter().copied().chain(["get", "set"]).any(|name| {
                            !matches!(
                                object::lookup_own(parent, heap, name),
                                PropertyLookup::Absent
                            )
                        })
                }) || ["get", "set"].iter().any(|name| {
                    !matches!(object::lookup_own(obj, heap, name), PropertyLookup::Absent)
                }) {
                    return None;
                }
                let mut slots = [None; 4];
                for (slot, key) in slots.iter_mut().zip(FIELDS) {
                    match object::lookup_own_slot(obj, heap, key) {
                        (Some(hit), PropertyLookup::Data { .. }) => *slot = Some(hit.slot),
                        (None, PropertyLookup::Absent) => {}
                        _ => return None,
                    }
                }
                let plan = Plan {
                    receiver,
                    parent: parent_id,
                    slots,
                };
                *entry = Some(plan);
                plan
            }
        };
        object::plain_record::with_slots(obj, heap, |read| {
            let mut values = [None; 4];
            for (value, slot) in values.iter_mut().zip(plan.slots) {
                if let Some(slot) = slot {
                    *value = Some(read(slot)?);
                }
            }
            let [enumerable, configurable, value, writable] = values;
            Some(PartialPropertyDescriptor {
                value,
                writable: writable.map(|v| v.to_boolean(heap)),
                enumerable: enumerable.map(|v| v.to_boolean(heap)),
                configurable: configurable.map(|v| v.to_boolean(heap)),
                get: None,
                set: None,
            })
        })
    }
}
