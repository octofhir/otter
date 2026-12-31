//! Typed, noncollecting operations on resolved builtin receivers.
//!
//! # Contents
//! Collection reads, deletes and capacity-bounded inserts share their key guard.
//! Array removals require private storage and present own elements.
//!
//! # Invariants
//! The caller establishes callable identity. A refusal has no observable
//! effects. No root, heap borrow or key survives the call. Collection writes
//! go through the table's barrier and never grow its allocation.
//!
//! # See also
//! [super::builtin] checks prototype and receiver guards.
//! [crate::runtime_stubs] adapts these operations to native register pairs.

#![forbid(unsafe_code)]

use super::CollectionFastOp;
use crate::{Value, array, collections};
use otter_gc::GcHeap;

fn materialized(heap: &GcHeap, key: Value) -> bool {
    key.as_string(heap)
        .is_none_or(|string| string.is_flat_or_latin1(heap))
}

pub(crate) fn collection_read(
    op: CollectionFastOp,
    heap: &GcHeap,
    recv: Value,
    key: Value,
) -> Option<Value> {
    if !materialized(heap, key) {
        return None;
    }
    Some(match op {
        CollectionFastOp::MapGet => {
            collections::map_get(recv.as_map()?, heap, &key).unwrap_or(Value::UNDEFINED)
        }
        CollectionFastOp::MapHas => {
            Value::boolean(collections::map_has(recv.as_map()?, heap, &key))
        }
        CollectionFastOp::SetHas => {
            Value::boolean(collections::set_has(recv.as_set()?, heap, &key))
        }
        _ => return None,
    })
}

pub(crate) fn map_set(heap: &mut GcHeap, recv: Value, key: Value, value: Value) -> Option<Value> {
    if !materialized(heap, key) {
        return None;
    }
    collections::map_set_if_room(recv.as_map()?, heap, key, value).then_some(recv)
}

/// Read, remove or insert without crossing a collection boundary.
/// An unmaterialized key must first be flattened by the rooted driver.
pub(super) fn collection(
    op: CollectionFastOp,
    heap: &mut GcHeap,
    recv: Value,
    key: Value,
    value: Value,
) -> Option<Value> {
    use CollectionFastOp as Op;
    match op {
        Op::MapGet | Op::MapHas | Op::SetHas => collection_read(op, heap, recv, key),
        Op::MapSet => map_set(heap, recv, key, value),
        _ if !materialized(heap, key) => None,
        Op::MapDelete => Some(Value::boolean(collections::map_delete(
            recv.as_map()?,
            heap,
            &key,
        ))),
        Op::SetDelete => Some(Value::boolean(collections::set_delete(
            recv.as_set()?,
            heap,
            &key,
        ))),
        Op::SetAdd => collections::set_add_if_room(recv.as_set()?, heap, key).then_some(recv),
    }
}

/// After resolving the actual method, a named expando cannot alter its
/// indexed effects. A shared slab must detach in the rooted driver.
pub(crate) fn dense_range_is_fast(
    arr: array::JsArray,
    heap: &GcHeap,
    start: usize,
    end: usize,
) -> bool {
    array::is_ordinary_indexed(arr, heap)
        && !array::has_shared_elements(arr, heap)
        && array::length_writable(arr, heap)
        && array::can_fast_fill_dense_range(arr, heap, start, end)
}

pub(crate) fn pop(heap: &mut GcHeap, recv: Value) -> Option<Value> {
    let arr = recv.as_array()?;
    let len = array::len(arr, heap);
    let last = len.checked_sub(1)?;
    if !array::has_own_element(arr, heap, last) || !dense_range_is_fast(arr, heap, last, len) {
        return None;
    }
    Some(array::pop(arr, heap))
}

pub(crate) fn shift(heap: &mut GcHeap, recv: Value) -> Option<Value> {
    const SCAN_LIMIT: usize = 128;
    let arr = recv.as_array()?;
    let len = array::len(arr, heap);
    // A hole would require an inherited Get. Bound the search on the leaf.
    if len == 0
        || len > SCAN_LIMIT
        || !array::is_fully_dense(arr, heap)
        || !dense_range_is_fast(arr, heap, 0, len)
    {
        return None;
    }
    Some(array::dense_shift(arr, heap))
}
