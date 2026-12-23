//! Allocate small JSON records in their final ordinary-object layout.
//!
//! # Contents
//! - `materialize` resolves the ordered property layout and initializes its
//!   data slots before publishing the object.
//!
//! # Invariants
//! - Only distinct, non-index keys use this path. Their slot order is the
//!   input order, and every slot has a complete CreateDataProperty descriptor.
//! - The parser roots the entry values and enclosing containers while the
//!   shape interner prepares transitions. The allocator roots its own value
//!   slice while publishing the initialized object.
//! - Each parse may create only a bounded number of new transitions. Hits
//!   reuse the existing interner even after that budget is spent.
//! - A repeated layout in one parse can reuse its shape after an ordered key
//!   comparison. The cache borrows the input and holds only a weak shape id.
//!   The prototype is fixed for the duration of the parse.

#![forbid(unsafe_code)]

use std::borrow::Cow;

use otter_gc::{GcHeap, OutOfMemory, SitePlacement, heap::RootSlotVisitor};
use smallvec::SmallVec;

use crate::Value;
use crate::gc_trace::RootCell;
use crate::object::{self, PropertyFlags, ShapeState, shape_interner::ShapeInterner};

pub(super) const NEW_TRANSITIONS_PER_PARSE: u8 = 32;
// A newly seen layout must fit one parse's transition budget. Small records
// retain inline key/value scratch, while wider records can reuse the same shape.
pub(super) const MAX_RECORD_FIELDS: usize = NEW_TRANSITIONS_PER_PARSE as usize;
const INLINE_FIELDS: usize = 8;

#[derive(Default)]
pub(super) struct LastLayout<'input> {
    pub(super) keys: SmallVec<[&'input str; INLINE_FIELDS]>,
    pub(super) shape: Option<object::ShapeId>,
}

pub(super) fn materialize<'input>(
    heap: &mut GcHeap,
    prototype: Value,
    entries: &[(Cow<'input, str>, RootCell<Value>)],
    last: &mut LastLayout<'input>,
    remaining: &mut u8,
    roots: &mut RootSlotVisitor<'_>,
) -> Result<Option<Value>, OutOfMemory> {
    let shape = if let Some(id) = last.shape
        && entries.len() == last.keys.len()
        && entries
            .iter()
            .zip(&last.keys)
            .all(|((key, _), prior)| key == prior)
        && let Some(shape) = ShapeInterner::handle_for_id(heap, id)
    {
        shape
    } else {
        let Some(shape) = resolve_layout(heap, prototype, entries, remaining, roots)? else {
            return Ok(None);
        };
        last.keys.clear();
        last.shape = None;
        for (key, _) in entries {
            let Cow::Borrowed(spelling) = key else { break };
            last.keys.push(spelling);
        }
        if last.keys.len() == entries.len() {
            last.shape = Some(object::shape_body::id_of(shape));
        }
        shape
    };

    let mut values: SmallVec<[Value; INLINE_FIELDS]> =
        entries.iter().map(|(_, value)| value.get()).collect();
    let object = object::alloc_object_with_shape_and_values_roots(
        heap,
        shape,
        &mut values,
        SitePlacement::Young(0),
        roots,
    )?;
    Ok(Some(Value::object(object)))
}

fn resolve_layout(
    heap: &mut GcHeap,
    prototype: Value,
    entries: &[(Cow<'_, str>, RootCell<Value>)],
    remaining: &mut u8,
    roots: &mut RootSlotVisitor<'_>,
) -> Result<Option<object::shape_body::ShapeHandle>, OutOfMemory> {
    if entries.len() > MAX_RECORD_FIELDS
        || entries.iter().enumerate().any(|(index, (key, _))| {
            object::array_index_property_name(key).is_some()
                || entries[..index].iter().any(|(prior, _)| prior == key)
        })
    {
        return Ok(None);
    }

    let mut shape = object::heap_instance_root(
        prototype.as_object().map_or(
            object::ObjectPrototype::Null,
            object::ObjectPrototype::Object,
        ),
        heap,
        object::inline_capacity_for(entries.len()),
        ShapeState::ORDINARY,
        roots,
    )?;
    let flags = PropertyFlags::data_default();
    for (key, _) in entries {
        if let Some(child) = ShapeInterner::child_if_cached(heap, shape, key, flags, false) {
            shape = child;
        } else {
            if *remaining == 0 {
                return Ok(None);
            }
            *remaining -= 1;
            shape = ShapeInterner::child_with_roots(
                heap,
                shape,
                key.as_ref().into(),
                flags,
                false,
                roots,
            )?
            .0;
        }
    }

    Ok(Some(shape))
}
