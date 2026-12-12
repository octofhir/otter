//! `for-in` key snapshots read from hidden classes' enum caches.
//!
//! # Contents
//! - [`Interpreter::for_in_cached_keys`]: the keys array `ForInKeys` hands
//!   the loop, read from the receiver shape's cache or, for a dictionary
//!   receiver, from its own storage.
//! - Empty arrays without expando properties share an empty snapshot when
//!   the live prototype chain contributes no enumerable string keys.
//!
//! # Invariants
//! - A shape fixes the string keys, their order and their attributes of every
//!   non-dictionary object without opaque lookup, so those objects'
//!   enumerable keys are a function of the shape: cached once, never changed.
//! - When no prototype has an enumerable string key, the receiver's own
//!   keys are the whole enumeration (§14.7.5.10). Dictionary objects'
//!   enumerable keys are read fresh because their storage can change
//!   without a shape change.
//! - The cached array never reaches script: the loop the compiler emits only
//!   reads it, re-checking each key against the live object.
//! - No object handle is held across an allocation: shapes live in
//!   non-moving old space, and each prototype is re-read from its shape.
//!
//! # See also
//! - `Interpreter::enumerable_for_in_string_keys_for_value` — every other
//!   receiver.

use crate::array::{self, JsArray};
use crate::object::shape_body::{self, ShapeHandle, ShapePrototype};
use crate::object::{self, JsObject};
use crate::{Interpreter, JsString, Value, VmError};

impl Interpreter {
    /// The keys `for (k in target)` visits when no prototype contributes an
    /// enumerable string key: a shaped receiver's from its shape's enum
    /// cache, a dictionary receiver's read from its own storage, and an
    /// empty array's from a shared empty snapshot. `None` when the receiver
    /// or a prototype needs the general enumeration. Building a
    /// prototype's key array may collect even on the way to `None`: the
    /// caller re-reads `target` from a root before using it again.
    pub(crate) fn for_in_cached_keys(&mut self, target: Value) -> Result<Option<Value>, VmError> {
        if let Some(array) = target.as_array() {
            if array::len(array, &self.gc_heap) != 0
                || array::expando_object(array, &self.gc_heap).is_some()
            {
                return Ok(None);
            }
            let prototype = shape_prototype(Some(self.array_prototype_value(array)));
            if !self.prototypes_enumerate_nothing(prototype)? {
                return Ok(None);
            }
            let empty = self.null_prototype_root();
            return Ok(Some(Value::array(self.shape_for_in_keys(empty)?)));
        }
        let Some(receiver) = target.as_object() else {
            return Ok(None);
        };
        let Some(dictionary) = self.gc_heap.read_payload(receiver, |body| {
            (!body.chain_link_opaque()).then(|| body.is_dictionary())
        }) else {
            return Ok(None);
        };
        let shape = object::shape(receiver, &self.gc_heap);
        let prototype = if dictionary {
            shape_prototype(object::prototype_value(receiver, &self.gc_heap))
        } else {
            shape_body::prototype_of(shape)
        };
        // Proving the prototypes may build their key arrays and collect: the
        // receiver is read back from a handle afterwards.
        self.with_handle_scope(|interp, scope| {
            let receiver_root = interp.scoped_value(scope, target);
            if !interp.prototypes_enumerate_nothing(prototype)? {
                return Ok(None);
            }
            if dictionary {
                // A dictionary's keys change without a shape change: read them
                // each time, in own-key order, without the general walk's
                // per-key descriptor reads and shadowing set.
                let receiver = interp
                    .escape_scoped(receiver_root)
                    .as_object()
                    .expect("for-in receiver stays an object");
                let names: Vec<String> = object::with_properties(receiver, &interp.gc_heap, |p| {
                    p.enumerable_keys().map(str::to_string).collect()
                });
                return interp.scoped_key_strings(&names).map(Some);
            }
            Ok(Some(Value::array(interp.shape_for_in_keys(shape)?)))
        })
    }

    /// Whether the live chain from `prototype` can be inspected without
    /// calling JavaScript and has no enumerable string key.
    fn prototypes_enumerate_nothing(
        &mut self,
        mut prototype: ShapePrototype,
    ) -> Result<bool, VmError> {
        for _ in 0..object::PROTO_CHAIN_HARD_CAP {
            let ShapePrototype::Object(holder) = prototype else {
                return Ok(prototype == ShapePrototype::Null);
            };
            let Some(dictionary) = self.gc_heap.read_payload(holder, |body| {
                (!body.chain_link_opaque()).then(|| body.is_dictionary())
            }) else {
                return Ok(false);
            };
            if dictionary {
                if object::dictionary_has_enumerable_string_keys(holder, &self.gc_heap) {
                    return Ok(false);
                }
                prototype = shape_prototype(object::prototype_value(holder, &self.gc_heap));
            } else {
                let holder_shape = object::shape(holder, &self.gc_heap);
                if array::len(self.shape_for_in_keys(holder_shape)?, &self.gc_heap) != 0 {
                    return Ok(false);
                }
                prototype = shape_body::prototype_of(holder_shape);
            }
        }
        Ok(false)
    }

    /// `Object.keys(obj)` for an object whose hidden class alone fixes its
    /// string keys and attributes: a fresh array copied from the class's
    /// cached key array. `None` for any other object.
    pub(crate) fn shaped_object_keys(&mut self, obj: JsObject) -> Result<Option<Value>, VmError> {
        let Some(shape) = plain_shape(obj, &self.gc_heap) else {
            return Ok(None);
        };
        let cached = self.shape_for_in_keys(shape)?;
        let Some(mut keys) = array::with_plain_dense_values(cached, &self.gc_heap, |values| {
            values.collect::<Vec<_>>()
        }) else {
            return Ok(None);
        };
        let keys = array::from_values_with_roots(
            &mut self.gc_heap,
            &mut keys,
            otter_gc::SitePlacement::Young(0),
            &mut |_| {},
        )?;
        Ok(Some(Value::array(keys)))
    }

    /// `shape`'s enumerable string keys as its cached array.
    fn shape_for_in_keys(&mut self, shape: ShapeHandle) -> Result<JsArray, VmError> {
        if let Some(keys) = shape_body::enum_cache_of(shape).as_array() {
            return Ok(keys);
        }
        let mut keys: Vec<Value> = shape_body::shape_enumerable_keys(&self.gc_heap, shape)
            .into_iter()
            .map(|key| Value::string(JsString::from_handle(key, &self.gc_heap)))
            .collect();
        let keys = array::from_values_with_roots(
            &mut self.gc_heap,
            &mut keys,
            otter_gc::SitePlacement::Young(0),
            &mut |_| {},
        )?;
        shape_body::set_enum_cache(&mut self.gc_heap, shape, Value::array(keys));
        Ok(keys)
    }
}

fn shape_prototype(value: Option<Value>) -> ShapePrototype {
    match value {
        None => ShapePrototype::Null,
        Some(value) if value.is_null() => ShapePrototype::Null,
        Some(value) => value
            .as_object()
            .map_or(ShapePrototype::Value(value), ShapePrototype::Object),
    }
}

/// `obj`'s shape when it alone fixes `obj`'s string keys and attributes.
fn plain_shape(obj: JsObject, heap: &otter_gc::GcHeap) -> Option<ShapeHandle> {
    heap.read_payload(obj, |body| {
        (!body.is_dictionary() && !body.chain_link_opaque()).then(|| object::shape(obj, heap))
    })
}
