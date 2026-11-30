//! Build one sequential string from ordered runs of contiguous inputs.
//!
//! # Contents
//! - A run names an input and a range relative to its visible span.
//! - The builder determines the narrowest lossless output width, reserves
//!   one destination and copies the runs directly into their final ranges.
//!
//! # Invariants
//! - Only the inputs' parent handles and scalar ranges span the allocation.
//!   Their parent slots are collector roots and get rewritten in place.
//! - Each run lies in its input's visible span. No raw address is used
//!   after allocation until the current sequential parents are resolved.
//! - The loop that writes the distinct destination cannot allocate.
//!
//! # See also
//! - The parent module owns contiguous span proofs and string layout.

use otter_gc::{GcHeap, OutOfMemory, heap::RootSlotVisitor, raw::RawGc};

use super::{ContiguousString, JsStringBody, JsStringHandle};
use crate::string::JsString;

/// A span of one input, relative to the start of that input's view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SpliceRun {
    pub(crate) source: u8,
    pub(crate) start: u32,
    pub(crate) len: u32,
}

/// Allocate the smallest lossless sequential string of the given runs.
pub(crate) fn splice_string_body<const N: usize>(
    heap: &mut GcHeap,
    sources: &mut [ContiguousString; N],
    runs: &[SpliceRun],
    external_visit: &mut RootSlotVisitor<'_>,
) -> Result<JsStringHandle, OutOfMemory> {
    let mut total = 0usize;
    let mut latin1 = true;
    {
        let data = sources.each_ref().map(|source| {
            if source.latin1 {
                std::ptr::null()
            } else {
                source.payload(heap)
            }
        });
        for &run in runs {
            let index = usize::from(run.source);
            let source = &sources[index];
            assert!(run.start <= source.len && run.len <= source.len - run.start);
            total += run.len as usize;
            if latin1 && !source.latin1 {
                let start = (source.base + run.start) as usize;
                // SAFETY: the checked run lies in this UTF-16 parent and
                // this block performs no allocation or other collection.
                let units = unsafe {
                    std::slice::from_raw_parts(
                        data[index].cast::<u16>().add(start),
                        run.len as usize,
                    )
                };
                latin1 = units.iter().all(|&unit| unit <= 0xff);
            }
        }
    }
    if total == 0
        && let Some(empty) = JsString::shared_unit_string(0, None, heap)
    {
        return Ok(empty.handle());
    }
    let length = u32::try_from(total).expect("splice length fits a string");
    let slots = sources.as_mut_ptr();
    let mut visit = |visitor: &mut dyn FnMut(*mut RawGc)| {
        for index in 0..N {
            // SAFETY: the source array outlives the allocation. Only the
            // live parent handle is rewritten by the collector.
            visitor(unsafe { &raw mut (*slots.add(index)).parent }.cast());
        }
        external_visit(visitor);
    };
    let handle = heap.alloc_trailing_with_roots(
        JsStringBody::seq(latin1, length),
        JsStringBody::trailing_bytes(latin1, total),
        &mut visit,
    )?;
    let data = sources.each_ref().map(|source| source.payload(heap));
    heap.with_payload(handle, |body| {
        let mut at = 0usize;
        for &run in runs {
            let index = usize::from(run.source);
            let source = &sources[index];
            let wide = !source.latin1;
            let byte = ((source.base + run.start) as usize) << usize::from(wide);
            // SAFETY: the run was bounded before the allocation, sources
            // are resolved after it, and the fresh destination has room.
            unsafe { body.write_units_at(at, data[index].add(byte), wide, run.len as usize) };
            at += run.len as usize;
        }
    });
    Ok(handle)
}
