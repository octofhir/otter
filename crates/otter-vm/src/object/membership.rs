//! String-keyed `in` on ordinary object chains.
//!
//! # Contents
//! - `probe` checks each own key table without fetching a property value.
//!
//! # Invariants
//! - An ordinary own accessor is present without invoking its getter.
//! - A proxy, exotic absence or unresolved string resumes the full operation
//!   before observable work. The walk neither allocates nor changes a slot.
//!
//! # See also
//! - `Interpreter::ordinary_has_property_value` handles every slow case.

use super::{ObjectPrototype, body_offset_of_named_atom};
use crate::{Value, property_atom::AtomId, string::gc_body};
use otter_gc::GcHeap;
use std::ops::ControlFlow::{Break, Continue};

pub(crate) fn probe(heap: &GcHeap, key: Value, receiver: Value) -> Option<bool> {
    let mut object = receiver.as_object()?;
    let key = key.as_string(heap)?.handle();
    let atom = heap
        .read_payload(key, gc_body::JsStringBody::cached_atom)
        .or_else(|| gc_body::lookup_atom_in_place(heap, key, crate::isolate_names::names(heap)))?;
    for _ in 0..8 {
        let next = heap.read_payload(object, |body| {
            if body.state().is_opaque() {
                return None;
            }
            if atom != AtomId::NONE && body_offset_of_named_atom(heap, body, atom).is_some() {
                return Some(Break(true));
            }
            if !body.exotic.get().is_null() {
                return None;
            }
            match body.prototype() {
                ObjectPrototype::Null => Some(Break(false)),
                ObjectPrototype::Object(parent) => Some(Continue(parent)),
                _ => None,
            }
        })?;
        match next {
            Break(found) => return Some(found),
            Continue(parent) => object = parent,
        }
    }
    None
}
