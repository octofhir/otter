//! Ordinary assignment gates over the sole descriptor publication owner.
//!
//! # Contents
//! - String-keyed writes with optional prepared append shapes.
//! - Symbol-keyed writes with the same descriptor rejection contract.
//! - Non-collecting dictionary overwrites and in-capacity string appends.
//!
//! # Invariants
//! - `Ok(false)` means an ECMAScript assignment rejection, never actual OOM.
//! - Existing writable data preserves attributes; accessors reject this data half.
//! - Missing keys use ordinary default data attributes only on extensible objects.
//! - Descriptor installation roots all pending receiver/key/value/shape slots.
//! - Prepared dictionary stores prove every live slot and prototype premise
//!   before touching the receiver. No GC or user code runs before their commit.
//! - Construction uses CreateDataProperty through descriptor installation directly.
//!
//! # See also
//! - `super::descriptor_install` owns preparation and noncollecting publication.
//! - `super::lookup` describes the preceding receiver/prototype resolver.

use super::*;

/// One computed string write completely resolved against an ordinary
/// dictionary receiver. Any case that can invoke JS or grow storage leaves
/// the original operation to the full Set driver.
pub(crate) struct DictionaryStringStore {
    object: JsObject,
    index: usize,
    append: bool,
}

impl DictionaryStringStore {
    /// `atom` may be unresolved: a non-interned string cannot name a stored
    /// key in an ordinary receiver or prototype. Check for an opaque edge
    /// even in that case.
    pub(crate) fn prepare(object: JsObject, heap: &GcHeap, atom: AtomId) -> Option<Self> {
        let (index, append, parent) = heap.read_payload(object, |body| {
            let state = body.state();
            // The canonical Array prototype holds the prototype role from
            // birth, including after normalization to dictionary storage.
            if !state.is_dictionary() || state.is_opaque() || state.is_prototype() {
                return None;
            }
            if let Some(index) = body.dictionary_index_get(atom) {
                let index = index as usize;
                let (flags, accessor) = body.slot_attrs(heap, index);
                return (flags.writable() && !accessor).then_some((index, false, None));
            }
            if !state.is_extensible() {
                return None;
            }
            let index = descriptor_install::dictionary_append_index(body)?;
            Some((index, true, body.prototype().as_value()))
        })?;
        if append && !inherited_dictionary_append(heap, atom, parent) {
            return None;
        }
        Some(Self {
            object,
            index,
            append,
        })
    }

    /// The same atom used by preparation, or the newly interned spelling if
    /// it was unresolved. Neither string interning nor this commit collects.
    pub(crate) fn commit(mut self, heap: &mut GcHeap, atom: AtomId, value: Value) {
        if self.append {
            descriptor_install::append_reserved_dictionary_data(
                self.object,
                heap,
                self.index,
                atom,
                value,
            );
        } else {
            write_layout_slot(&mut self.object, heap, self.index, value);
        }
    }
}

/// An inherited writable data property, or a null terminator, permits
/// CreateDataProperty on the original receiver.
fn inherited_dictionary_append(heap: &GcHeap, atom: AtomId, mut parent: Option<Value>) -> bool {
    enum InheritedSlot {
        Found(bool),
        Next(Option<Value>),
    }
    // The original receiver already consumed the first step.
    for _ in 1..PROTO_CHAIN_HARD_CAP {
        let Some(value) = parent else {
            return true;
        };
        let Some(object) = value.as_object() else {
            return false;
        };
        match heap.read_payload(object, |body| {
            if body.state().is_opaque()
                || body
                    .exotic()
                    .is_some_and(|exotic| exotic.array_prototype_brand)
            {
                return InheritedSlot::Found(false);
            }
            if atom != AtomId::NONE
                && let Some(index) = body_offset_of_named_atom(heap, body, atom)
            {
                let (flags, accessor) = body.slot_attrs(heap, index as usize);
                return InheritedSlot::Found(flags.writable() && !accessor);
            }
            InheritedSlot::Next(body.prototype().as_value())
        }) {
            InheritedSlot::Found(writable) => return writable,
            InheritedSlot::Next(next) => parent = next,
        }
    }
    parent.is_none()
}

fn descriptor(lookup: PropertyLookup, value: Value) -> Option<PartialPropertyDescriptor> {
    match lookup {
        PropertyLookup::Absent => Some(PartialPropertyDescriptor::from_full(
            &PropertyDescriptor::data(value, true, true, true),
        )),
        PropertyLookup::Data { flags, .. } if flags.writable() => Some(PartialPropertyDescriptor {
            value: Some(value),
            ..PartialPropertyDescriptor::default()
        }),
        _ => None,
    }
}

pub(super) fn string(
    object: &mut JsObject,
    heap: &mut GcHeap,
    key: &str,
    value: Value,
    next_shape: Option<ShapeHandle>,
) -> Result<bool, otter_gc::OutOfMemory> {
    if let Some(shape) = next_shape {
        let descriptor = PartialPropertyDescriptor::from_full(&PropertyDescriptor::data(
            value, true, true, true,
        ));
        return descriptor_install::define_string_with_shape(
            object, heap, key, descriptor, None, shape,
        );
    }
    let Some(descriptor) = descriptor(lookup_own(*object, heap, key), value) else {
        return Ok(false);
    };
    descriptor_install::define_string(object, heap, key, descriptor)
}

pub(super) fn symbol(
    object: &mut JsObject,
    heap: &mut GcHeap,
    key: JsSymbol,
    value: Value,
) -> Result<bool, otter_gc::OutOfMemory> {
    let Some(descriptor) = descriptor(lookup_own_symbol(*object, heap, key), value) else {
        return Ok(false);
    };
    descriptor_install::define_symbol(object, heap, key, descriptor)
}

#[cfg(test)]
mod tests;
