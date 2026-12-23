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
//! - [`allocate`] — one unmapped or mapped arguments object, its slots
//!   filled by its allocation.
//!
//! # Invariants
//! - The object is represented with the ordinary descriptor-capable
//!   object storage; no array identity is exposed.
//! - The final shape names every own property, `@@iterator` last, so the
//!   object's one allocation fills it; no empty object is ever reachable.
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

use crate::Value;
use crate::number::NumberValue;
use crate::object::{self, JsObject, MappedArguments};

/// Which final hidden class of one arity an arguments object takes: mapped
/// or not, whether its lineage carries the ParameterMap lookup fact, and
/// whether it owns `@@iterator` (absent only before the realm has
/// `%Array.prototype.values%`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct ArgumentsShapeKind(u8);

impl ArgumentsShapeKind {
    pub(crate) const fn new(mapped: bool, parameter_map: bool, iterator: bool) -> Self {
        Self(mapped as u8 | (parameter_map as u8) << 1 | (iterator as u8) << 2)
    }
}

/// Allocate an arguments object of the final `shape` with every slot it
/// names already filled: `elements`, `length`, `callee` (the realm's shared
/// `%ThrowTypeError%` accessor cell when unmapped, the function when mapped),
/// then `@@iterator` when `iterator` is given. The object is marked as an
/// arguments exotic and, with `mapped`, given its ParameterMap.
///
/// One allocation publishes the object with its values, as an object
/// literal's is. The marker sidecar and the ParameterMap allocate after it;
/// the sidecar allocator updates the receiver, and a local keeps the
/// parameter-scope context live until the map takes ownership.
/// `external_visit` keeps the caller's own pending values current.
pub(crate) fn allocate(
    heap: &mut otter_gc::GcHeap,
    shape: object::ShapeHandle,
    elements: &[Value],
    callee: Value,
    iterator: Option<Value>,
    mapped: Option<MappedArguments>,
    external_visit: &mut otter_gc::heap::RootSlotVisitor<'_>,
) -> Result<JsObject, otter_gc::OutOfMemory> {
    let mut values: SmallVec<[Value; 8]> = SmallVec::with_capacity(elements.len() + 3);
    values.extend(elements.iter().copied());
    values.push(Value::number(NumberValue::from_i32(elements.len() as i32)));
    values.push(callee);
    values.extend(iterator);
    let scope = otter_gc::HandleScope::new(heap.handle_stack());
    let mapped = mapped.map(|map| (scope.local(map.context), map.entries));
    let mut obj = object::alloc_object_with_shape_and_values_roots(
        heap,
        shape,
        &mut values,
        otter_gc::SitePlacement::Young(0),
        external_visit,
    )?;
    object::mark_as_arguments_object(&mut obj, heap)?;
    if let Some((context, entries)) = mapped {
        object::install_mapped_arguments(
            &mut obj,
            heap,
            MappedArguments {
                context: context.get(),
                entries,
            },
        )?;
    }
    Ok(obj)
}
