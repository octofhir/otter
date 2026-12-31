//! Managed named-property storage and canonical Array key classification.
//!
//! # Contents
//! - Pure length/index/expando classification and current bag projection.
//! - Present indices for descriptor checks and sorted keys for enumeration.
//!
//! # Invariants
//! - The bag is storage only; accessors and Set retain the original Array receiver.
//! - Canonical indices never enter the bag, and holes never count as own keys.
//! - Readers do not allocate VM values or reenter JavaScript.
//!
//! # See also
//! - [`crate::handles`] owns scoped bag birth and attachment.
//! - [`crate::object_internal_ops`] owns descriptor and completion semantics.

#![forbid(unsafe_code)]

use super::{ArrayExoticSlots, JsArray};
use crate::heap_read::CurrentPayload as _;
use crate::{VmPropertyKey, object::JsObject};
use otter_gc::GcHeap;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ArrayPropertyKey {
    Length,
    Index(u32),
    Expando,
}

pub(crate) fn classify_property_key(key: &VmPropertyKey<'_>) -> ArrayPropertyKey {
    match key.string_name() {
        Some("length") => ArrayPropertyKey::Length,
        Some(name) => crate::object::array_index_property_name(name)
            .map_or(ArrayPropertyKey::Expando, ArrayPropertyKey::Index),
        None => ArrayPropertyKey::Expando,
    }
}

pub(crate) fn expando_object(array: JsArray, heap: &GcHeap) -> Option<JsObject> {
    heap.read_payload(array, |body| {
        (!body.expando.is_null()).then_some(body.expando)
    })
}

impl ArrayExoticSlots {
    pub(super) fn rare_indices(&self) -> impl Iterator<Item = u32> + '_ {
        let sparse = self
            .sparse_elements
            .iter()
            .flat_map(|map| map.keys().map(|&i| i as u32));
        let accessors = self.accessors.iter().flat_map(|map| map.keys().copied());
        sparse.chain(accessors)
    }
}

pub(crate) fn own_indices(array: JsArray, heap: &GcHeap) -> Vec<u32> {
    heap.read_payload(array, |body| {
        let mut indices = Vec::new();
        body.with_dense(heap, |slab| {
            let Some(slab) = slab else { return };
            if let Some(count) = slab.present_count() {
                if count == slab.len() {
                    indices.extend(0..count as u32);
                    return;
                }
                indices.reserve(count);
            }
            indices.extend(slab.present_indices());
        });
        let dense_count = indices.len();
        body.with_exotic(heap, |slots| {
            if let Some(slots) = slots {
                indices.extend(slots.rare_indices());
            }
        });
        // The dense prefix already contributes distinct keys in index order.
        if indices.len() != dense_count {
            indices.sort_unstable();
            indices.dedup();
        }
        indices
    })
}

#[cfg(test)]
mod tests;
