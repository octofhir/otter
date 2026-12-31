//! The `prototype` property of ordinary functions, held in a dedicated slot.
//!
//! # Contents
//! - [`Interpreter::function_prototype_slot`] — the slot's value and
//!   writability for a function kind that owns `prototype`.
//! - [`Interpreter::materialized_function_prototype`] — `[[Get]]` of the slot,
//!   allocating the default prototype object on first use.
//! - [`Interpreter::define_function_prototype`] validates value and writability
//!   together and preserves lazy allocation until the value is observed.
//!
//! # Invariants
//! - The property lives in the closure's rare record (a bare function
//!   value's in a side table), never in the own-property bag: assigning
//!   `F.prototype` gives a closure no bag, so its named lookups stay ordinary
//!   and generated `F.call`, construct and `instanceof` proofs read one slot.
//! - The property exists from creation for every kind
//!   [`crate::ExecutionContext::function_has_prototype_property`] admits:
//!   `{writable: true, enumerable: false, configurable: false}`. The value is
//!   the hole until the default object is allocated, exactly once. Only the
//!   writable attribute changes, and only from true to false.
//! - Functions whose kind has no `prototype` keep any user-created
//!   `prototype` property in the bag like every other own property.
//!
//! # See also
//! - `crate::closure_construct` — the rare record's layout.
//! - `crate::function_ops` — the ordinary function property operations.

#![forbid(unsafe_code)]

use crate::{ActivationStack, ExecutionContext, Interpreter, JsObject, Value, VmError, object};

impl Interpreter {
    /// The `prototype` slot of a function whose kind owns one: its value (the
    /// hole until the default object is allocated) and whether it is
    /// writable. `None` for a kind with no `prototype` property.
    pub(crate) fn function_prototype_slot(
        &self,
        context: &ExecutionContext,
        owner: Option<crate::closure::JsClosure>,
        function_id: u32,
    ) -> Option<(Value, bool)> {
        let owner_context = context.for_function(function_id).ok()?;
        if !owner_context.function_has_prototype_property(function_id) {
            return None;
        }
        Some(match owner {
            Some(closure) => closure
                .prototype_slot(&self.gc_heap)
                .unwrap_or((Value::hole(), true)),
            None => self
                .cached_roots()
                .function_prototype_slots
                .get(&function_id)
                .map(|(value, writable)| (value.get(), *writable))
                .unwrap_or((Value::hole(), true)),
        })
    }

    /// The hole denotes the unique default object, which cannot compare
    /// equal to any guest value until a read has materialized it.
    pub(crate) fn define_function_prototype(
        &mut self,
        stack: &ActivationStack,
        owner: Option<crate::closure::JsClosure>,
        function_id: u32,
        (current, writable): (Value, bool),
        descriptor: &object::PartialPropertyDescriptor,
    ) -> Result<bool, VmError> {
        let existing = object::PropertyDescriptor::data(current, writable, false, false);
        let Some(updated) =
            object::validate_descriptor_partial(&existing, descriptor, &self.gc_heap)
        else {
            return Ok(false);
        };
        if writable && (descriptor.value.is_some() || !updated.writable()) {
            self.store_function_prototype(
                stack,
                owner,
                function_id,
                descriptor.value.unwrap_or(current),
                updated.writable(),
            )?;
        }
        Ok(true)
    }

    /// Publish the value and any writable-to-readonly transition with one
    /// rare-record reservation. Materializing a frozen hole keeps it frozen.
    fn store_function_prototype(
        &mut self,
        stack: &ActivationStack,
        owner: Option<crate::closure::JsClosure>,
        function_id: u32,
        value: Value,
        writable: bool,
    ) -> Result<(), VmError> {
        match owner {
            Some(closure) => self.with_handle_scope(|interp, scope| {
                let value = interp.scoped_value(scope, value);
                let owner = interp.scoped_value(scope, Value::closure(closure));
                let closure =
                    interp.with_allocation_roots(stack, |vm| vm.ensure_closure_rare(owner))?;
                let value = interp.escape_scoped(value);
                interp.retire_instanceof_proofs_for(closure);
                closure.set_prototype_value(&mut interp.gc_heap, value);
                if !writable {
                    closure.freeze_prototype(&mut interp.gc_heap);
                }
                Ok::<(), VmError>(())
            })?,
            None => {
                let slot = self
                    .cached_roots_mut()
                    .function_prototype_slots
                    .entry(function_id)
                    .or_insert_with(|| (crate::gc_trace::RootCell::new(Value::hole()), true));
                slot.0.set(value);
                slot.1 &= writable;
            }
        }
        Ok(())
    }

    /// Read the value and writability together. Only an uninitialized slot
    /// allocates. The owning function is the default constructor backlink.
    pub(crate) fn materialized_function_prototype(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        owner: Option<crate::closure::JsClosure>,
        function_id: u32,
    ) -> Result<(Value, bool), VmError> {
        let (value, writable) = self
            .function_prototype_slot(context, owner, function_id)
            .ok_or(VmError::InvalidOperand)?;
        if !value.is_hole() {
            return Ok((value, writable));
        }
        self.with_handle_scope(|interp, scope| {
            let constructor = owner
                .map(Value::closure)
                .unwrap_or_else(|| Value::function(function_id));
            let constructor_handle = interp.scoped_value(scope, constructor);
            let prototype = interp
                .realm_intrinsics()
                .object_prototype()
                .or_else(|| {
                    object::get(interp.global_this(), &interp.gc_heap, "Object")
                        .and_then(|v| v.as_object())
                        .and_then(|object_ctor| {
                            object::get(object_ctor, &interp.gc_heap, "prototype")
                        })
                        .and_then(|v| v.as_object())
                })
                .map_or_else(Value::null, Value::object);
            let proto = interp
                .with_allocation_roots(stack, |vm| vm.alloc_object_with_prototype(prototype))?;
            let proto_handle = interp.scoped_value(scope, Value::object(proto));
            let proto_now = |interp: &Self| -> JsObject {
                interp
                    .escape_scoped(proto_handle)
                    .as_object()
                    .expect("rooted prototype")
            };
            let is_generator = context
                .function(function_id)
                .is_some_and(|function| function.is_generator);
            if is_generator {
                let is_async = context
                    .function(function_id)
                    .is_some_and(|function| function.is_async_generator);
                if let Some(shared) = interp.shared_generator_object_prototype(is_async) {
                    // §27.5.1 / §27.6.1 — generator-function `.prototype`
                    // objects inherit from the one shared
                    // %GeneratorPrototype% / %AsyncGeneratorPrototype%.
                    let mut prototype = proto_now(interp);
                    if !object::set_prototype(&mut prototype, &mut interp.gc_heap, Some(shared))? {
                        return Err(VmError::TypeError);
                    }
                } else {
                    let parent = interp.with_allocation_roots(stack, Self::alloc_bare_object)?;
                    let proto = proto_now(interp);
                    interp.finish_generator_function_prototype(
                        context,
                        function_id,
                        proto,
                        parent,
                    )?;
                }
            }
            // §27.5.1 — a generator function's `.prototype` object has NO own
            // properties (no back-pointing `constructor`); ordinary functions
            // get the §10.2.5 MakeConstructor pair. The install advances the
            // hidden class, so the prototype keeps a fast shape and
            // prototype-style method definitions land in shape slots.
            if !is_generator {
                let constructor_desc = object::PartialPropertyDescriptor {
                    value: Some(interp.escape_scoped(constructor_handle)),
                    writable: Some(true),
                    enumerable: Some(false),
                    configurable: Some(true),
                    ..Default::default()
                };
                let mut proto = proto_now(interp);
                let _ = interp.define_own_property_partial(
                    &mut proto,
                    "constructor",
                    constructor_desc,
                )?;
            }
            let value = Value::object(proto_now(interp));
            let owner = interp
                .escape_scoped(constructor_handle)
                .as_closure(&interp.gc_heap);
            interp.store_function_prototype(stack, owner, function_id, value, writable)?;
            Ok((interp.escape_scoped(proto_handle), writable))
        })
    }
}
