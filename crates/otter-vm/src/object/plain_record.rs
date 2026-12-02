//! Shared-heap reads of ordinary records with immutable shaped descriptors.
//!
//! # Contents
//! - `layout` admits records with no exotic state and at most the canonical
//!   object prototype between the receiver and null.
//! - `with_slots` reads the proved data slots during a noncollecting walk.
//!
//! # Invariants
//! - A borrowed heap prevents layout changes, user code and moving GC.
//! - The consumer proves each requested word is a data descriptor of the
//!   same shape. Physical capacity is checked before a slot is read.
//!
//! # See also
//! - `crate::json::serialize` owns the toJSON, accessor and enumeration proofs.

use super::{JsObject, ObjectPrototype, ShapeId, body_shape_id};
use crate::Value;
use otter_gc::GcHeap;

pub(crate) fn layout(
    obj: JsObject,
    heap: &GcHeap,
    intrinsic: Option<JsObject>,
) -> Option<(ShapeId, Option<JsObject>)> {
    heap.read_payload(obj, |body| {
        if !body.exotic.get().is_null() || body.is_dictionary() || body.state().is_opaque() {
            return None;
        }
        let parent = match body.prototype() {
            ObjectPrototype::Null => None,
            ObjectPrototype::Object(parent) if Some(parent) == intrinsic => Some(parent),
            _ => return None,
        };
        Some((body_shape_id(heap, body), parent))
    })
}

pub(crate) fn with_slots<R>(
    obj: JsObject,
    heap: &GcHeap,
    visit: impl FnOnce(&dyn Fn(u16) -> Option<Value>) -> R,
) -> R {
    heap.read_payload(obj, |body| {
        let count = body.slot_count();
        visit(&|slot| {
            let slot = usize::from(slot);
            (slot < count).then(|| body.slot_word(slot))
        })
    })
}
