//! `arguments` object construction.
//!
//! This module builds the strict-mode / unmapped and sloppy mapped
//! arguments object shapes used by
//! [`otter_bytecode::Op::CollectArguments`]. The unmapped variant
//! follows ECMA-262 §10.4.4.6: indexed own data properties, a
//! non-enumerable `length`, and a restricted `callee` accessor using
//! the realm's shared `%ThrowTypeError%` function in one accessor cell all
//! of the realm's unmapped objects share. The mapped variant
//! adds a VM-internal ParameterMap over selected indexed properties: each
//! mapped index aliases a slot of the parameter-scope context.
//!
//! # Contents
//! - [`ArgumentsShapeKind`] — the variant a cached final shape stands for.
//! - [Interpreter::materialize_arguments] publishes one identity per activation.
//! - [Interpreter::with_arguments_range] checks the same layout for direct reads.
//! - The verified sparse bindings describe the parameter map.
//! - The realm owns the restricted callee cell and iterator method.
//!
//! # Invariants
//! - The object is represented with the ordinary descriptor-capable
//!   object storage; no array identity is exposed.
//! - The frame owns incoming values during all shape and accessor work.
//!   Only then are the slots read into the allocator's pending bank.
//! - Every indexed and named slot is initialized before the brand or map is
//!   installed. The frame publishes the result only after the last barrier.
//! - Indexed properties are writable, enumerable, and configurable.
//! - `length` is writable, non-enumerable, and configurable.
//! - Unmapped `callee` is the restricted accessor with
//!   `[[Configurable]]: false`; mapped sloppy `callee` is an
//!   ordinary writable, non-enumerable, configurable data property.
//!
//! # See also
//! - <https://tc39.es/ecma262/#sec-createunmappedargumentsobject>

#![forbid(unsafe_code)]

use smallvec::SmallVec;

use crate::heap_read::RootCurrent as _;
use crate::object::{self, MappedArguments, PropertyFlags, ShapeHandle};
use crate::{ActiveFrameMut, ActiveFrameRef, CodeBlock, Interpreter, Value, VmError};
use otter_bytecode::{ArgumentBindingStorage, ArgumentsObjectKind};

/// The sloppy object has a writable callee even if none of the actual
/// arguments alias formals. Only the aliased form carries a lookup fact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum ArgumentsShapeKind {
    Restricted,
    Sloppy,
    Aliased,
}

/// Every layout has length and callee after its indexed data slots.
/// The iterator slot is absent only during realm bootstrap.
const NAMED_SLOTS: usize = 2;
const FULL_SUFFIX: usize = NAMED_SLOTS + 1;

impl Interpreter {
    /// The caller owns a published activation throughout this operation.
    /// No user code runs between checking and publishing the cached identity.
    pub(crate) fn materialize_arguments(
        &mut self,
        function: &CodeBlock,
        frame: &mut ActiveFrameMut<'_>,
    ) -> Result<Value, VmError> {
        let source = frame.as_ref();
        if let Some(object) = source.native_arguments_object() {
            return Ok(Value::object(object));
        }
        let count = source.incoming_argument_count();
        let mapped = function.arguments_object_kind == ArgumentsObjectKind::Mapped;
        let scope = otter_gc::HandleScope::new(self.gc_heap.handle_stack());
        let aliases = self.parameter_map(&scope, function, &source)?;
        // Both realm slots survive all the allocations needed to build a
        // shape. Read their current values only after those allocations.
        if !mapped && self.realm_intrinsics().restricted_callee().is_none() {
            let thrower = self.restricted_throw_type_error()?;
            let cell = self.gc_heap.alloc_with_roots(
                object::AccessorCellBody {
                    getter: thrower,
                    setter: thrower,
                },
                &mut |_| {},
            )?;
            self.realm_intrinsics_mut().set_restricted_callee(cell);
        }
        let iterator = self.realm_intrinsics().array_values().is_some();
        let kind = if aliases.is_some() {
            ArgumentsShapeKind::Aliased
        } else if mapped {
            ArgumentsShapeKind::Sloppy
        } else {
            ArgumentsShapeKind::Restricted
        };
        let shape = self.arguments_object_shape(count, kind, iterator)?;

        let mut values = SmallVec::<[Value; 8]>::with_capacity(count + FULL_SUFFIX);
        source.append_actuals(0..count, &mut values)?;
        values.push(crate::arguments_access::length_value(count as u32));
        values.push(if mapped {
            source.self_value()
        } else {
            self.realm_intrinsics()
                .restricted_callee()
                .ok_or(VmError::InvalidOperand)?
        });
        values.extend(self.realm_intrinsics().array_values());
        let mut object = object::alloc_object_with_shape_and_values_roots(
            &mut self.gc_heap,
            shape,
            &mut values,
            otter_gc::SitePlacement::Young(0),
            &mut |_| {},
        )?;
        object::install_arguments(&mut object, &mut self.gc_heap, aliases)?;
        frame.set_native_arguments_object(object)?;
        Ok(Value::object(object))
    }

    /// Verified bindings are ordered and all context entries name the same
    /// parameter environment. Duplicate formals leave gaps. Omitted actuals
    /// never acquire a mapping, even if the callee writes the formal later.
    fn parameter_map<'s>(
        &self,
        scope: &'s otter_gc::HandleScope,
        function: &CodeBlock,
        frame: &ActiveFrameRef<'_>,
    ) -> Result<Option<MappedArguments<'s>>, VmError> {
        let mut entries = SmallVec::new();
        let mut context = None;
        let count = frame.incoming_argument_count();
        for (index, storage) in function.forwarded_argument_bindings() {
            if usize::from(index) >= count {
                break;
            }
            if let ArgumentBindingStorage::Context { reg, slot } = storage {
                context = Some(reg);
                entries.push(object::MappedArgumentEntry {
                    index: index.into(),
                    slot,
                });
            }
        }
        let Some(reg) = context else {
            return Ok(None);
        };
        let handle = frame
            .read(reg)?
            .as_context()
            .ok_or(VmError::InvalidOperand)?;
        Ok(Some(MappedArguments {
            context: scope.local(handle, &self.gc_heap),
            entries,
        }))
    }

    /// Visit the requested slots of an untouched `arguments` object.
    ///
    /// Sound exactly when nothing observable diverged from construction: the
    /// current hidden class is still the canonical arity shape (any add,
    /// delete, redefine, or attribute change moves or nulls it), no mapped
    /// parameter aliases exist, and the `length` slot still holds the arity.
    /// Value writes through the untouched shape land in the slab this reads.
    pub(crate) fn with_arguments_range<R>(
        &self,
        value: Value,
        range: impl FnOnce(usize) -> std::ops::Range<usize>,
        visit: impl FnOnce(&mut dyn Iterator<Item = Value>) -> R,
    ) -> Option<R> {
        let obj = value.as_object()?;
        let shape = object::unaliased_arguments_shape(obj, &self.gc_heap)?;
        let slots = object::shape_body::shape_property_count(&self.gc_heap, shape) as usize;
        let argc = slots.checked_sub(FULL_SUFFIX)?;
        let cache = &self.cached_roots().arguments_shape_cache;
        let canonical = [ArgumentsShapeKind::Restricted, ArgumentsShapeKind::Sloppy]
            .into_iter()
            .any(|kind| {
                cache
                    .get(&(argc as u32, kind))
                    .is_some_and(|cached| *cached == shape)
            });
        if !canonical {
            return None;
        }
        let length_slot = u16::try_from(argc).ok()?;
        if object::data_value_at(obj, &self.gc_heap, length_slot)
            != crate::arguments_access::length_value(argc as u32)
        {
            return None;
        }
        let range = range(argc);
        if range.start > range.end || range.end > argc {
            return None;
        }
        Some(visit(&mut range.map(|index| {
            object::data_value_at(obj, &self.gc_heap, index as u16)
        })))
    }

    /// Cache common arities only while the root still belongs to the
    /// active realm. The transition interner owns both hits and misses.
    fn arguments_object_shape(
        &mut self,
        count: usize,
        kind: ArgumentsShapeKind,
        iterator: bool,
    ) -> Result<ShapeHandle, VmError> {
        let prototype = self.object_prototype_object_opt();
        let key = (count as u32, kind);
        let cache = iterator && count <= 64;
        if cache
            && let Some(&shape) = self.cached_roots().arguments_shape_cache.get(&key)
            && match object::shape_body::prototype_of(shape) {
                object::shape_body::ShapePrototype::Object(parent) => Some(parent) == prototype,
                _ => prototype.is_none(),
            }
        {
            return Ok(shape);
        }
        let state = object::ShapeState::ORDINARY.with_lookup(
            object::LookupFact::MappedArguments,
            kind == ArgumentsShapeKind::Aliased,
        );
        let mut shape = self.object_root(
            prototype,
            object::inline_capacity_for(count + NAMED_SLOTS + usize::from(iterator)),
            state,
        )?;
        let mut index = itoa::Buffer::new();
        let hidden = PropertyFlags::new(true, false, true);
        for slot in 0..count + NAMED_SLOTS {
            let (name, flags, accessor) = match slot {
                i if i < count => (index.format(i), PropertyFlags::data_default(), false),
                i if i == count => ("length", hidden, false),
                _ if kind != ArgumentsShapeKind::Restricted => ("callee", hidden, false),
                _ => ("callee", PropertyFlags::new(false, false, false), true),
            };
            shape = self.shape_runtime.child_with_roots(
                &mut self.gc_heap,
                shape,
                name,
                flags,
                accessor,
                &mut |_| {},
            )?;
        }
        if iterator {
            let symbol = self
                .well_known_symbols()
                .get(crate::symbol::WellKnown::Iterator);
            shape = self.shape_runtime.symbol_child_with_roots(
                &mut self.gc_heap,
                shape,
                symbol,
                hidden,
                false,
                &mut |_| {},
            )?;
        }
        if cache {
            self.cached_roots_mut()
                .arguments_shape_cache
                .insert(key, shape);
        }
        Ok(shape)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::heap_read::CurrentPayload as _;

    #[test]
    fn arguments_receiver_allocates_arity_capacity_before_initialization() {
        for argc in 0..=3 {
            let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
            interp.gc_heap_mut().set_gc_stress(0, false);
            let mut module = crate::test_support::minimal_bytecode_module("arguments.js");
            module.functions[0].arguments_object_kind = ArgumentsObjectKind::Mapped;
            let mut frame = interp
                .test_frame_for_function(&module.functions[0])
                .unwrap();
            frame.set_self_value(Value::UNDEFINED);
            let context = interp.link_module(module, Default::default()).unwrap();
            let function = context.exec_function(context.function_base()).unwrap();
            let mut stack = crate::test_support::FrameChainFixture::new();
            interp.with_handle_scope(|interp, scope| {
                let (mut elements, offsets) = interp.with_handle_scope(|interp, children| {
                    let mut elements = SmallVec::<[Value; 8]>::new();
                    let mut offsets = Vec::new();
                    for index in 0..argc {
                        let child = interp.scoped_object(children).expect("argument child");
                        let marker = interp.scoped_number(children, index as f64 + 317.0);
                        interp
                            .scoped_set(children, child, "marker", marker)
                            .expect("argument marker");
                        let value = interp.escape_scoped(child);
                        offsets.push(value.as_raw_gc().unwrap().offset());
                        elements.push(value);
                    }
                    (elements, offsets)
                });
                frame.set_incoming_arguments(elements.as_mut_ptr(), argc as u32);
                stack.push(frame);
                let value = interp
                    .with_runtime_turn(&mut stack, |turn| {
                        let (vm, stack) = turn.into_parts();
                        let mut frame = ActiveFrameMut::from_frame(&mut stack[0]);
                        vm.materialize_arguments(function, &mut frame)
                    })
                    .expect("arguments exact-capacity allocation");
                let arguments = interp.scoped_value(scope, value);
                let object = value.as_object().unwrap();
                let receiver_offset = value.as_raw_gc().unwrap().offset();
                assert_eq!(
                    interp
                        .gc_heap()
                        .read_payload(object, crate::object::ObjectBody::inline_capacity),
                    argc + 3,
                );
                assert_eq!(
                    crate::object::get_own(object, interp.gc_heap(), "length"),
                    Some(Value::number_i32(argc as i32))
                );
                assert_eq!(
                    crate::object::get_own(object, interp.gc_heap(), "callee"),
                    Some(Value::undefined())
                );
                interp.collect_minor_tracing_runtime_roots();
                assert_ne!(
                    interp
                        .escape_scoped(arguments)
                        .as_raw_gc()
                        .unwrap()
                        .offset(),
                    receiver_offset,
                    "actual arguments receiver move",
                );
                for (index, offset) in offsets.into_iter().enumerate() {
                    let child = interp
                        .scoped_get(scope, arguments, &index.to_string())
                        .expect("moved argument");
                    let value = interp.escape_scoped(child);
                    assert_ne!(
                        value.as_raw_gc().unwrap().offset(),
                        offset,
                        "actual argument-child move"
                    );
                    let marker = interp
                        .scoped_get(scope, child, "marker")
                        .expect("moved argument marker");
                    assert_eq!(
                        interp.escape_scoped(marker).as_f64(),
                        Some(index as f64 + 317.0)
                    );
                }
                interp.force_gc().expect("full arguments collection");
                let object = interp.escape_scoped(arguments).as_object().unwrap();
                assert!(crate::object::is_arguments_object(object, interp.gc_heap()));
                assert_eq!(
                    interp
                        .gc_heap()
                        .read_payload(object, crate::object::ObjectBody::inline_capacity),
                    argc + 3,
                );
            });
        }
    }
}
