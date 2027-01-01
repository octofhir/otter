//! Allocate an array and its dense storage.
//!
//! # Contents
//! - [from_dense] classifies literal operands, pending values or published actuals.
//! - [try_place_dense_array] reserves a young slab and its shell together.
//! - [from_shared_slab] publishes a copy-on-write literal before sampling it.
//! - [slice_plain_dense] and [place_tagged_array] build derived arrays.
//!
//! # Invariants
//! Only the shell carries the site. A tenured owner gets a tenured private
//! slab. Register reads end before any safepoint. Published actuals retain
//! their frame roots. Only private pending inputs need a separate visitor. The
//! shell then owns the slab edge through its own collecting admission.
//!
//! # See also
//! [super::elements] owns physical encoding and barrier publication.

#![forbid(unsafe_code)]

use super::{
    ArrayBody, DenseElementKind, DenseInput, DenseLayout, JsArray, dense_kind, elements,
    replace_slab,
};
use crate::Value;
use crate::heap_read::{CurrentPayload as _, RootCurrent as _};
use otter_gc::{GcHeap, OutOfMemory, SitePlacement, heap::PendingRoots};
use std::cell::Cell;

/// Allocate an old-space empty array for raw GC fixtures.
///
/// # Errors
///
/// Returns [`OutOfMemory`] if the array shell allocation
/// would exceed the configured heap cap.
#[cfg(test)]
pub(crate) fn alloc_array_old_for_fixture(heap: &mut GcHeap) -> Result<JsArray, OutOfMemory> {
    heap.alloc_old(ArrayBody::default())
}

/// Allocate a fresh array with no own elements and the given logical length.
pub(crate) fn alloc_array_with_roots(
    heap: &mut GcHeap,
    len: u32,
    external_visit: &mut PendingRoots<'_>,
) -> Result<JsArray, OutOfMemory> {
    let body = ArrayBody {
        logical_length: len,
        ..ArrayBody::default()
    };
    heap.alloc_with_roots(body, external_visit)
}

/// Construct an old-space fixture array from initial elements.
///
/// # Errors
///
/// Returns [`OutOfMemory`] if either the array shell or
/// off-slot dense storage reservation would exceed the heap cap.
#[cfg(test)]
pub(crate) fn from_elements_old_for_fixture(
    heap: &mut GcHeap,
    values: impl IntoIterator<Item = Value>,
) -> Result<JsArray, OutOfMemory> {
    let mut collected: Vec<Value> = values.into_iter().collect();
    let cells = Cell::from_mut(collected.as_mut_slice()).as_slice_of_cells();
    let kind = dense_kind(cells.iter().map(Cell::get));
    let slab = allocate_dense_slab(
        heap,
        DenseInput::Pending(cells),
        kind,
        SitePlacement::Young(0),
        &mut |_| {},
    )?;
    let body = dense_body(heap, slab);
    heap.alloc_old(body)
}

/// Construct an array from initial elements through the young-generation
/// allocation path.
///
/// The caller-provided roots cover interpreter/runtime slots. The allocation
/// API also traces the pending [`ArrayBody`] payload itself, so the copied
/// element values are visible if a collection runs before the array shell is
/// materialised.
pub(crate) fn from_elements_with_roots(
    heap: &mut GcHeap,
    values: impl IntoIterator<Item = Value>,
    external_visit: &mut PendingRoots<'_>,
) -> Result<JsArray, OutOfMemory> {
    let mut collected: smallvec::SmallVec<[Value; 8]> = values.into_iter().collect();
    from_values_with_roots(
        heap,
        &mut collected,
        SitePlacement::Young(0),
        external_visit,
    )
}

/// Allocate from a caller-owned mutable buffer. The collector updates
/// pending elements in place until the slab owns them.
pub(crate) fn from_values_with_roots(
    heap: &mut GcHeap,
    values: &mut [Value],
    placement: SitePlacement,
    external_visit: &mut PendingRoots<'_>,
) -> Result<JsArray, OutOfMemory> {
    from_dense(heap, DenseInput::pending(values), placement, external_visit)
}

/// Decide the representation once. Both collecting and grouped placements
/// use this decision even when the source must move to a temporary buffer.
pub(crate) fn from_dense(
    heap: &mut GcHeap,
    input: DenseInput<'_>,
    placement: SitePlacement,
    external_visit: &mut PendingRoots<'_>,
) -> Result<JsArray, OutOfMemory> {
    let length = input.len();
    if length == 0 {
        return alloc_shell(heap, ArrayBody::default(), placement, external_visit);
    }
    let kind = match input {
        DenseInput::Pending(cells) | DenseInput::Published(cells) => {
            dense_kind(cells.iter().map(Cell::get))
        }
        DenseInput::Registers(registers) => dense_kind(registers.iter()),
    };
    if let SitePlacement::Young(site) = placement
        && let Some(array) = try_place_dense_array(heap, length, kind, site, input)
    {
        return Ok(array);
    }

    let slab = allocate_dense_slab(heap, input, kind, placement, external_visit)?;
    alloc_shell(heap, dense_body(heap, slab), placement, external_visit)
}

/// Only registers borrowed for a noncollecting read need staging. Published
/// frame slots are visited by the frame chain, pending slots by this call.
fn allocate_dense_slab(
    heap: &mut GcHeap,
    input: DenseInput<'_>,
    kind: DenseElementKind,
    placement: SitePlacement,
    external_visit: &mut PendingRoots<'_>,
) -> Result<elements::ElementSlabHandle, OutOfMemory> {
    if input.len() == 0 {
        return Ok(elements::ElementSlabHandle::null());
    }
    let mut pending: smallvec::SmallVec<[Value; 8]>;
    let input = match input {
        DenseInput::Registers(registers) => {
            pending = registers.iter().collect();
            DenseInput::pending(&mut pending)
        }
        values => values,
    };
    let slab_placement = match placement {
        SitePlacement::Young(_) => SitePlacement::Young(0),
        SitePlacement::Old => SitePlacement::Old,
    };
    elements::alloc_initialized_slab(
        heap,
        input.len(),
        kind,
        slab_placement,
        &mut |visitor| {
            external_visit(visitor);
            if let DenseInput::Pending(cells) = input {
                for value in cells {
                    Value::trace_body_cell(value, visitor);
                }
            }
        },
        elements::SlabInit::Values(input),
    )
}

/// Newly built and shared slabs already carry the exact logical length.
fn dense_body(heap: &GcHeap, slab: elements::ElementSlabHandle) -> ArrayBody {
    let mut body = ArrayBody::default();
    body.adopt_slab(slab, heap);
    body.set_length(body.dense_len());
    body
}

fn alloc_shell(
    heap: &mut GcHeap,
    body: ArrayBody,
    placement: SitePlacement,
    external_visit: &mut PendingRoots<'_>,
) -> Result<JsArray, OutOfMemory> {
    heap.alloc_trailing_at_site_with_roots_initialized(
        body,
        0,
        placement,
        external_visit,
        |_, _| {},
    )
}

/// One reservation covers both cells. The slab writer publishes its live
/// prefix and the birth barrier visits tagged edges during marking. Only the
/// shell carries the allocation site, and its sole edge is the young slab.
fn try_place_dense_array(
    heap: &mut GcHeap,
    len: usize,
    kind: DenseElementKind,
    site: u16,
    input: DenseInput<'_>,
) -> Option<JsArray> {
    let extra = elements::ElementSlabBody::trailing_bytes(len, kind);
    let bytes = GcHeap::cell_bytes::<elements::ElementSlabBody>(extra);
    if bytes > otter_gc::page::LARGE_OBJECT_THRESHOLD {
        return None;
    }
    let table = heap.trace_table();
    if !table.registered_as::<ArrayBody>() || !table.registered_as::<elements::ElementSlabBody>() {
        return None;
    }
    let mut carve = heap.carve(bytes + GcHeap::cell_bytes::<ArrayBody>(0))?;
    let slab = carve.place_inline_storage(
        elements::ElementSlabBody::new(len, kind),
        elements::ElementInput(elements::SlabInit::Values(input)),
    );
    let mut body = ArrayBody::default();
    body.set_length(len);
    body.install_slab(
        slab,
        DenseLayout {
            len: len as u32,
            capacity: len as u32,
            kind,
            shared: false,
        },
    );
    Some(carve.finish_with_owner(body, site))
}

/// `Array.prototype.slice` of a plain array over a range of present dense
/// elements: one slab of the source's representation sized to the range,
/// with its words copied under a fresh shell. The range is evaluated against
/// the logical length, and an implicit hole falls outside the dense prefix.
/// `None` leaves the operation to ordinary indexed reads. The allocations
/// rewrite the `source` root slot if it moves.
pub(crate) fn slice_plain_dense(
    heap: &mut GcHeap,
    source: &mut JsArray,
    range: impl FnOnce(usize) -> std::ops::Range<usize>,
    external_visit: &mut PendingRoots<'_>,
) -> Option<Result<JsArray, OutOfMemory>> {
    let (start, count, kind, slab) = heap.read_payload(*source, |body| {
        if !body.exotic.is_null() {
            return None;
        }
        let len = body.length();
        let range = range(len);
        let start = range.start.min(len);
        let end = range.end.min(len).max(start);
        if start != end
            && (end > body.dense_len()
                || body.slab.is_null()
                || elements::read_slab(heap, body.slab, |slab| slab.has_hole_in(start, end)))
        {
            return None;
        }
        Some((start, end - start, body.dense_kind().packed(), body.slab))
    })?;
    if count == 0 {
        return Some(alloc_array_with_roots(heap, 0, external_visit));
    }
    let scope = otter_gc::HandleScope::new(heap.handle_stack());
    let mut visit = |visitor: &mut otter_gc::BodyTracer<'_>| {
        external_visit(visitor);
        visitor.handle(source);
    };
    let slab = match elements::alloc_initialized_slab(
        heap,
        count,
        kind,
        SitePlacement::Young(0),
        &mut visit,
        elements::SlabInit::Range {
            source: scope.local(slab, heap),
            start,
            count,
        },
    ) {
        Ok(slab) => slab,
        Err(error) => return Some(Err(error)),
    };
    Some(alloc_shell(
        heap,
        dense_body(heap, slab),
        SitePlacement::Young(0),
        &mut visit,
    ))
}

/// Allocation-buffer bytes [`place_tagged_array`] takes for `len` elements:
/// the shell and, for a non-empty array, its slab.
pub(crate) fn tagged_array_cell_bytes(len: usize) -> usize {
    let slab = if len == 0 {
        0
    } else {
        GcHeap::cell_bytes::<elements::ElementSlabBody>(elements::ElementSlabBody::trailing_bytes(
            len,
            DenseElementKind::Tagged,
        ))
    };
    GcHeap::cell_bytes::<ArrayBody>(0) + slab
}

/// Place tagged values and their owner in the same nursery group. A short
/// result initializes the exact slab directly from the stack. Longer results
/// extend a private live prefix in bounded batches. Each batch releases its
/// word borrow before placing any further children in the remaining space.
pub(crate) fn place_tagged_array<const BATCH: usize>(
    mut carve: otter_gc::CellCarve<'_>,
    len: usize,
    expando: crate::object::JsObject,
    mut element: impl FnMut(&mut otter_gc::CellCarve<'_>, usize) -> Value,
) -> JsArray {
    const { assert!(BATCH > 0) };
    let mut batch = [Value::UNDEFINED; BATCH];
    let new_slab = || elements::ElementSlabBody::new(len, DenseElementKind::Tagged);
    let slab = if len == 0 {
        elements::ElementSlabHandle::null()
    } else if len <= BATCH {
        let values = &mut batch[..len];
        for (index, slot) in values.iter_mut().enumerate() {
            *slot = element(&mut carve, index);
        }
        carve.place_inline_storage(
            new_slab(),
            elements::ElementInput(elements::SlabInit::Values(DenseInput::pending(values))),
        )
    } else {
        let slab = carve.place_inline_storage(
            new_slab(),
            elements::ElementInput(elements::SlabInit::Prefix(None)),
        );
        for start in (0..len).step_by(BATCH) {
            let values = &mut batch[..BATCH.min(len - start)];
            for (offset, slot) in values.iter_mut().enumerate() {
                *slot = element(&mut carve, start + offset);
            }
            crate::heap_read::install_group_words(
                &mut carve,
                slab,
                values,
                start,
                |body, words, values, start| {
                    elements::SlabMut::new(body, words).splice(
                        start,
                        0,
                        values,
                        DenseElementKind::Tagged,
                    );
                },
            );
        }
        slab
    };
    let body = ArrayBody::fresh_dense_tagged(slab, len, expando);
    #[cfg(debug_assertions)]
    debug_assert!(body.element_cache_is_current(carve.heap()));
    let array = carve.place(body, 0, |_| {});
    debug_assert_eq!(carve.remaining(), 0);
    let heap = carve.finish();
    if heap.marking().is_marking() && !expando.is_null() {
        heap.record_write(array, &expando);
    }
    array
}

/// Allocate over the old boilerplate. Frequently written short numeric
/// literals can take a private young slab while the nursery has room.
///
/// # Errors
///
/// Returns [`OutOfMemory`] when the shell cannot be allocated.
pub(crate) fn from_shared_slab(
    heap: &mut otter_gc::GcHeap,
    slab: elements::ElementSlabHandle,
    placement: SitePlacement,
    external_visit: &mut PendingRoots<'_>,
) -> Result<JsArray, OutOfMemory> {
    let body = dense_body(heap, slab);
    debug_assert!(body.shared_slab());
    let array = alloc_shell(heap, body, placement, external_visit)?;
    if heap.marking().is_marking() {
        heap.record_write(array, &slab);
    }
    // Copying is speculative. A failed nursery reservation leaves the
    // shared owner intact for the required copy on its first mutation.
    if heap.read_payload(slab, elements::ElementSlabBody::sample_shell)
        && matches!(placement, SitePlacement::Young(_))
        && let Ok(Some(copy)) = elements::copy_private_no_collect(heap, slab, false)
    {
        replace_slab(heap, array, copy);
    }
    Ok(array)
}
