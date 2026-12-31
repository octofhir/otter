//! `for-in` key snapshots from hidden classes and observable prototype walks.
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
//! - The compiler skips nullish inputs and emits ToObject before ForInKeys.
//! - The cached array never reaches script: the loop the compiler emits only
//!   reads it, re-checking each key against the live object.
//! - The cache probe only inspects immutable shape bits or live dictionary
//!   flags. Every miss returns before allocating, so the source register
//!   stays current. The accepted path can allocate its final key array.
//!
//! # See also
//! - [super::keys] owns [[OwnPropertyKeys]] and proxy validation.

use crate::array::{self, JsArray};
use crate::heap_read::CurrentPayload as _;
use crate::native_abi::CommittedValueError;
use crate::object::shape_body::{self, ShapeHandle, ShapePrototype};
use crate::object::{self, JsObject};
use crate::{ActivationStack, ExecutionContext, VmPropertyKey};
use crate::{Interpreter, Value, VmError};
use std::collections::HashSet;

impl Interpreter {
    /// Reuse the strings produced by [[OwnPropertyKeys]]. A missing
    /// descriptor leaves the name available to a prototype. A present
    /// non-enumerable descriptor shadows it without entering the output.
    pub(crate) fn for_in_keys(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        target: Value,
    ) -> Result<Value, CommittedValueError> {
        if !target.is_object_type() {
            return Err(CommittedValueError::Fatal(VmError::InvalidOperand));
        }
        if let Some(keys) = self
            .for_in_cached_keys(target)
            .map_err(CommittedValueError::JavaScript)?
        {
            return Ok(keys);
        }
        self.with_handle_scope(|vm, scope| {
            let holder = vm.scoped_value(scope, target);
            let mut visited = HashSet::new();
            let mut out = Vec::new();
            for _ in 0..object::PROTO_CHAIN_HARD_CAP {
                let current = vm.escape_scoped(holder);
                if current.is_nullish() {
                    break;
                }
                let keys = vm.own_property_keys_value(stack, context, &current)?;
                for key in vm.scoped_values(scope, &keys) {
                    let Some(name) = vm.escape_scoped(key).as_string(&vm.gc_heap) else {
                        continue;
                    };
                    let name = name.to_key_spelling(&vm.gc_heap);
                    if visited.contains(&name) {
                        continue;
                    }
                    if let Some(desc) = vm.ordinary_get_own_property_descriptor_value(
                        stack,
                        Some(context),
                        vm.escape_scoped(holder),
                        &VmPropertyKey::String(&name),
                        0,
                    )? {
                        visited.insert(name);
                        if desc.enumerable() {
                            out.push(key);
                        }
                    }
                }
                let next =
                    vm.ordinary_get_prototype_value(stack, context, vm.escape_scoped(holder), 0)?;
                vm.set_scoped(holder, next);
            }
            vm.scoped_array_from(scope, &out)
                .map(|array| vm.escape_scoped(array))
                .map_err(CommittedValueError::JavaScript)
        })
    }

    /// The keys `for (k in target)` visits when no prototype contributes an
    /// enumerable string key: a shaped receiver's from its shape's enum
    /// cache, a dictionary receiver's read from its own storage, and an
    /// empty array's from a shared empty snapshot. `None` when the receiver
    /// or a prototype needs the general enumeration. Only a successful
    /// lookup can trigger GC while building a keys array.
    fn for_in_cached_keys(&mut self, target: Value) -> Result<Option<Value>, VmError> {
        if let Some(array) = target.as_array() {
            if array::len(array, &self.gc_heap) != 0
                || array::expando_object(array, &self.gc_heap).is_some()
            {
                return Ok(None);
            }
            let prototype = shape_prototype(Some(self.array_prototype_value(array)));
            if !self.prototypes_enumerate_nothing(prototype) {
                return Ok(None);
            }
            let empty = self.null_prototype_root();
            return Ok(Some(Value::array(self.shape_for_in_keys(empty)?)));
        }
        let Some(receiver) = target.as_object() else {
            return Ok(None);
        };
        let shape = object::shape(receiver, &self.gc_heap);
        let Some((dictionary, prototype)) = self.gc_heap.read_payload(shape, |body| {
            (!body.state().is_opaque()).then(|| (body.is_dictionary(), body.prototype()))
        }) else {
            return Ok(None);
        };
        if !self.prototypes_enumerate_nothing(prototype) {
            return Ok(None);
        }
        if dictionary {
            // Slot flags can change without a new dictionary shape.
            let names: Vec<String> = object::with_properties(receiver, &self.gc_heap, |p| {
                p.enumerable_keys().map(str::to_string).collect()
            });
            return self.scoped_key_strings(&names).map(Some);
        }
        self.shape_for_in_keys(shape)
            .map(|keys| Some(Value::array(keys)))
    }

    /// Probe the live chain without materializing its key arrays or
    /// invoking user code. A proxy or any opaque link requires dispatch.
    fn prototypes_enumerate_nothing(&self, mut prototype: ShapePrototype) -> bool {
        for _ in 0..object::PROTO_CHAIN_HARD_CAP {
            let ShapePrototype::Object(holder) = prototype else {
                return prototype == ShapePrototype::Null;
            };
            let shape = object::shape(holder, &self.gc_heap);
            let Some(next) = self.gc_heap.read_payload(shape, |body| {
                if body.state().is_opaque() {
                    return None;
                }
                let enumerable = if body.is_dictionary() {
                    object::dictionary_has_enumerable_string_keys(holder, &self.gc_heap)
                } else {
                    body.enumerable_strings()
                };
                (!enumerable).then(|| body.prototype())
            }) else {
                return false;
            };
            prototype = next;
        }
        false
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
        let cached = shape_body::enum_cache_of(&self.gc_heap, shape);
        if !cached.is_null() {
            return Ok(cached);
        }
        let mut keys = shape_body::shape_string_key_values::<true>(&self.gc_heap, shape);
        let keys = array::from_values_with_roots(
            &mut self.gc_heap,
            &mut keys,
            otter_gc::SitePlacement::Young(0),
            &mut |_| {},
        )?;
        shape_body::set_enum_cache(&mut self.gc_heap, shape, keys);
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
    let shape = object::shape(obj, heap);
    heap.read_payload(shape, |body| {
        (!body.is_dictionary() && !body.state().is_opaque()).then_some(shape)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use object::PartialPropertyDescriptor;

    #[test]
    fn for_in_prototype_summary_follows_redefinitions_without_building_caches() {
        let mut vm = Interpreter::new().unwrap();
        let mut holder = vm.alloc_bare_object().unwrap();
        let symbol = vm
            .well_known_symbols()
            .get(crate::symbol::WellKnown::Iterator);
        assert!(
            object::define_own_symbol_property_partial(
                &mut holder,
                vm.gc_heap_mut(),
                symbol,
                PartialPropertyDescriptor {
                    value: Some(Value::undefined()),
                    enumerable: Some(true),
                    ..Default::default()
                }
            )
            .unwrap()
        );
        for enumerable in [false, true, false] {
            assert!(
                vm.define_own_property_partial(
                    &mut holder,
                    "name",
                    PartialPropertyDescriptor {
                        configurable: Some(true),
                        enumerable: Some(enumerable),
                        ..Default::default()
                    },
                )
                .unwrap()
            );
            let shape = plain_shape(holder, vm.gc_heap()).unwrap();
            assert_eq!(
                vm.prototypes_enumerate_nothing(ShapePrototype::Object(holder)),
                !enumerable
            );
            assert!(shape_body::enum_cache_of(vm.gc_heap(), shape).is_null());
        }
    }

    #[test]
    fn for_in_array_keeps_ordinary_key_order_across_collection_and_restore() {
        let mut vm = Interpreter::new().unwrap();
        let mut object = vm.alloc_bare_object().unwrap();
        for name in ["b", "10", "02", "2", "λ", "4294967295", "a"] {
            assert!(
                vm.define_own_property_partial(
                    &mut object,
                    name,
                    PartialPropertyDescriptor {
                        value: Some(Value::undefined()),
                        enumerable: Some(true),
                        ..Default::default()
                    },
                )
                .unwrap()
            );
        }
        vm.set_global("enumTarget", Value::object(object)).unwrap();
        let current = |vm: &Interpreter| {
            object::get(vm.global_this(), vm.gc_heap(), "enumTarget")
                .unwrap()
                .as_object()
                .unwrap()
        };
        let shape = plain_shape(current(&vm), vm.gc_heap()).unwrap();
        vm.shape_for_in_keys(shape).unwrap();
        vm.collect_minor_tracing_runtime_roots();
        let image = vm.capture_isolate_snapshot().unwrap();
        let vm =
            Interpreter::from_isolate_snapshot(&image, &otter_resource::ResourceAccount::default())
                .unwrap();
        let heap = vm.gc_heap();
        let shape = plain_shape(current(&vm), heap).unwrap();
        let cached = shape_body::enum_cache_of(heap, shape);
        assert!(!cached.is_null());
        let keys = array::with_plain_dense_values(cached, heap, |values| {
            values
                .map(|v| v.as_string(heap).unwrap().to_lossy_string(heap))
                .collect::<Vec<_>>()
        })
        .unwrap();
        assert_eq!(keys, ["2", "10", "b", "02", "λ", "4294967295", "a"]);
    }
}
