//! Noncollecting `in` on array indices and ordinary object chains.
//!
//! # Contents
//! - `probe` checks array storage and each ordinary own key table.
//!
//! # Invariants
//! - An own accessor is present without invoking its getter. An absent
//!   array slot only proves absence over a null or protected intrinsic chain.
//! - A proxy, exotic absence or unresolved string resumes the full operation
//!   before observable work. The walk neither allocates nor changes a slot.
//!
//! # See also
//! - `Interpreter::ordinary_has_property_value` handles every slow case.

use super::{ObjectPrototype, body_offset_of_named_atom};
use crate::heap_read::CurrentPayload as _;
use crate::{Interpreter, Value, array, property_atom::AtomId, string::gc_body};
use std::ops::ControlFlow::{Break, Continue};

pub(crate) fn probe(vm: &Interpreter, key: Value, receiver: Value) -> Option<bool> {
    let heap = &vm.gc_heap;
    if let Some(array) = receiver.as_array() {
        let index = u32::try_from(key.as_i32()?).ok()?;
        if array::has_own_element(array, heap, index as usize) {
            return Some(true);
        }
        if !array::is_ordinary_indexed(array, heap) {
            if array::get_index_accessor(array, heap, index).is_some() {
                return Some(true);
            }
            if let Some(prototype) = array::prototype_override(array, heap) {
                if prototype.is_null() {
                    return Some(false);
                }
                // A branded prototype can outlive the realm whose writes
                // the protector observes. Never assume it stayed clean.
                if !vm.is_realm_element_prototype(prototype)
                    || !vm.is_array_prototype_object(prototype.as_object()?)
                {
                    return None;
                }
            }
        }
        // The isolate-wide latch observes indexed definitions and prototype
        // changes in every realm, including an array's creation realm.
        return (!vm.array_index_accessor_protector).then_some(false);
    }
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
