//! Commit a built-in iterator step from its already classified inputs.
//!
//! # Contents
//! - [BuiltinStep] carries an indexed element or a collection cursor.
//! - [advance] commits the cursor and the yielded value, or exhausts the iterator.
//!
//! # Invariants
//! No collection may intervene between reading a snapshot and consuming it.
//! An entry allocation roots its two inputs and the tenured iterator.
//! String cursors count UTF-16 units. Map and Set use the backing table cursor.
//!
//! # See also
//! [super::Interpreter::iterator_step] handles observable reads and callbacks.

#![forbid(unsafe_code)]

use crate::heap_read::{CurrentEdit as _, CurrentMutation as _, RootCurrent as _};
use crate::iterator_state::ArrayIterKind;
use crate::{
    IteratorHandle, IteratorState, JsMap, JsSet, JsString, MapIteratorKind, SetIteratorKind, Value,
    VmError,
};

pub(crate) enum BuiltinStep {
    Indexed(Value, usize, ArrayIterKind),
    TypedArray(
        crate::binary::typed_array::JsTypedArray,
        usize,
        ArrayIterKind,
    ),
    String(JsString, u32),
    MapCollection(JsMap, usize, MapIteratorKind),
    SetCollection(JsSet, usize, SetIteratorKind),
    Exhausted,
}

/// The pending pair owns both elements until its slab is initialized.
/// Keep the tenured iterator live across the allocation, including its source.
fn iterator_entry(
    heap: &mut otter_gc::GcHeap,
    iter: IteratorHandle,
    key: Value,
    value: Value,
) -> Result<Value, VmError> {
    let scope = otter_gc::HandleScope::new(heap.handle_stack());
    let _iterator = scope.local(iter, heap);
    crate::array::from_values_with_roots(
        heap,
        &mut [key, value],
        otter_gc::SitePlacement::Young(0),
        &mut |_| {},
    )
    .map(Value::array)
    .map_err(VmError::from)
}

pub(crate) fn advance(
    iter: IteratorHandle,
    gc_heap: &mut otter_gc::GcHeap,
    snapshot: BuiltinStep,
) -> Result<(Value, bool), VmError> {
    let indexed = |heap: &mut otter_gc::GcHeap,
                   index: usize,
                   kind: ArrayIterKind,
                   element: Value|
     -> Result<_, VmError> {
        let key = || Value::number_f64(index as f64);
        let value = match kind {
            ArrayIterKind::Key => key(),
            ArrayIterKind::Value => element,
            ArrayIterKind::Entry => iterator_entry(heap, iter, key(), element)?,
        };
        crate::iterator_ops::advance_index(heap, iter);
        Ok(Some(value))
    };
    let outcome = match snapshot {
        BuiltinStep::Indexed(element, index, kind) => indexed(gc_heap, index, kind, element)?,
        BuiltinStep::TypedArray(typed_array, index, kind) => {
            // A detached or shrunk buffer can invalidate the view between steps.
            if typed_array.is_out_of_bounds(gc_heap) {
                return Err(VmError::TypeError);
            }
            if index >= typed_array.length(gc_heap) {
                None
            } else {
                let element = typed_array
                    .get(gc_heap, index)
                    .map_err(|_| VmError::TypeMismatch)?;
                indexed(gc_heap, index, kind, element)?
            }
        }
        BuiltinStep::String(string, index) => {
            let roots = otter_gc::HandleScope::new(gc_heap.handle_stack());
            let iterator = roots.local(iter, gc_heap);
            if let Some((value, next)) =
                crate::iterator_ops::string_iterator_step(string, index, gc_heap)?
            {
                iterator
                    .borrow_mut(gc_heap)
                    .change_scalar(next, |state, next| {
                        if let IteratorState::String { index, .. } = &mut **state {
                            *index = next;
                        }
                    });
                Some(value)
            } else {
                None
            }
        }
        BuiltinStep::MapCollection(map, index, kind) => {
            let mut next_index = index;
            let next_entry = crate::collections::map_next(map, gc_heap, &mut next_index);
            if let Some((key, value)) = next_entry {
                gc_heap.edit_current(iter, next_index, |state, next_index| {
                    if let IteratorState::MapCollection { index, .. } = &mut **state {
                        *index = next_index;
                    }
                });
                Some(match kind {
                    MapIteratorKind::Key => key,
                    MapIteratorKind::Value => value,
                    MapIteratorKind::Entry => iterator_entry(gc_heap, iter, key, value)?,
                })
            } else {
                None
            }
        }
        BuiltinStep::SetCollection(set, index, kind) => {
            let mut next_index = index;
            let next_value = crate::collections::set_next(set, gc_heap, &mut next_index);
            if let Some(value) = next_value {
                gc_heap.edit_current(iter, next_index, |state, next_index| {
                    if let IteratorState::SetCollection { index, .. } = &mut **state {
                        *index = next_index;
                    }
                });
                Some(match kind {
                    SetIteratorKind::Value => value,
                    SetIteratorKind::Entry => iterator_entry(gc_heap, iter, value, value)?,
                })
            } else {
                None
            }
        }
        BuiltinStep::Exhausted => None,
    };
    match outcome {
        Some(value) => Ok((value, false)),
        None => {
            crate::iterator_ops::exhaust(gc_heap, iter);
            Ok((Value::undefined(), true))
        }
    }
}
