//! Build one sequential string from ordered runs of contiguous inputs.
//!
//! # Contents
//! - A run names an input and a range relative to its visible span.
//! - Compact edit plans expand into repeatable runs over the subject and
//!   its constant replacement.
//! - The builder determines the narrowest lossless output width, reserves
//!   one destination and copies the runs directly into their final ranges.
//!
//! # Invariants
//! - Only the inputs' parent handles and scalar ranges span the allocation.
//!   Their parent slots are collector roots and get rewritten in place.
//! - Each pass borrows both sequential parents for the duration of its runs.
//! - The loop that writes the distinct destination cannot allocate.
//!
//! # See also
//! - The parent module owns contiguous span proofs and string layout.

#![forbid(unsafe_code)]

use crate::heap_read::{CurrentPayload as _, RootCurrent as _};
use std::ops::Range;

use otter_gc::raw::LocalTransfer as _;
use otter_gc::{GcHeap, OutOfMemory, heap::PendingRoots};

use super::{ContiguousString, JsStringHandle, flat_content_range, rope_materialize};
use crate::string::JsString;

/// A span of one input, relative to the start of that input's view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SpliceRun {
    pub(crate) source: u8,
    pub(crate) start: u32,
    pub(crate) len: u32,
}

/// Explicit source spans, or matched ranges to replace with the entire
/// second source. The first source holds the subject in both cases.
pub(crate) enum SpliceRuns<'a> {
    Explicit(&'a [SpliceRun]),
    Repeat(&'a [Range<u32>]),
}

/// Allocate the smallest lossless sequential string of the given runs.
pub(crate) fn splice_string_body(
    heap: &mut GcHeap,
    sources: &mut [ContiguousString; 2],
    runs: SpliceRuns<'_>,
    external_visit: &mut PendingRoots<'_>,
) -> Result<JsStringHandle, OutOfMemory> {
    match runs {
        SpliceRuns::Explicit(runs) => assemble(heap, sources, runs.iter().copied(), external_visit),
        SpliceRuns::Repeat(edits) if sources[1].len == 0 => {
            let runs = deletion_runs(edits, sources[0].len);
            assemble(heap, sources, runs, external_visit)
        }
        SpliceRuns::Repeat(edits) => {
            let runs = repeated_runs(edits, sources[0].len, sources[1].len);
            assemble(heap, sources, runs, external_visit)
        }
    }
}

fn deletion_runs(
    edits: &[Range<u32>],
    subject_len: u32,
) -> impl Iterator<Item = SpliceRun> + Clone + '_ {
    let mut edits = edits.iter();
    let mut next = 0;
    std::iter::from_fn(move || {
        for range in edits.by_ref() {
            let start = next;
            next = range.end;
            if start < range.start {
                return Some(SpliceRun {
                    source: 0,
                    start,
                    len: range.start - start,
                });
            }
        }
        let start = next;
        next = subject_len;
        (start < subject_len).then(|| SpliceRun {
            source: 0,
            start,
            len: subject_len - start,
        })
    })
}

fn repeated_runs(
    edits: &[Range<u32>],
    subject_len: u32,
    replacement_len: u32,
) -> impl Iterator<Item = SpliceRun> + Clone + '_ {
    let subject = |start, end| SpliceRun {
        source: 0,
        start,
        len: end - start,
    };
    let replacement = SpliceRun {
        source: 1,
        start: 0,
        len: replacement_len,
    };
    let tail = edits.last().map_or(0, |range| range.end);
    edits
        .iter()
        .scan(0, move |next, range| {
            let prefix = subject(*next, range.start);
            *next = range.end;
            Some([prefix, replacement])
        })
        .flatten()
        .chain(std::iter::once(subject(tail, subject_len)))
        .filter(|run| run.len != 0)
}

/// Both admitted iterators replay their immutable spans identically after
/// allocation. The first pass bounds all runs before the destination is reserved.
fn assemble(
    heap: &mut GcHeap,
    sources: &mut [ContiguousString; 2],
    runs: impl Iterator<Item = SpliceRun> + Clone,
    external_visit: &mut PendingRoots<'_>,
) -> Result<JsStringHandle, OutOfMemory> {
    let mut total = 0usize;
    let mut latin1 = true;
    heap.read_resident(sources[0].parent, |first| {
        heap.read_resident(sources[1].parent, |second| {
            let parents = [first, second];
            for run in runs.clone() {
                let index = usize::from(run.source);
                let source = &sources[index];
                assert!(run.start <= source.len && run.len <= source.len - run.start);
                total = total
                    .checked_add(run.len as usize)
                    .expect("splice length overflow");
                if latin1 && !source.latin1 {
                    let start = (source.base + run.start) as usize;
                    let units = &crate::heap_read::string_tail::wide(parents[index])[start..]
                        [..run.len as usize];
                    latin1 = units.iter().all(|&unit| unit <= 0xff);
                }
            }
        })
    });
    if total == 0
        && let Some(empty) = JsString::shared_unit_string(0, None, heap)
    {
        return Ok(empty.handle());
    }
    let length = u32::try_from(total).expect("splice length fits a string");
    let scope = otter_gc::HandleScope::new(heap.handle_stack());
    let parents = sources.each_ref().map(|s| scope.local(s.parent, heap));
    let result = rope_materialize::allocate_seq(
        heap,
        latin1,
        length,
        otter_gc::SitePlacement::Young(0),
        external_visit,
        |mut destination, read| {
            read.borrow_local(&parents[0]).read_resident(|first| {
                read.borrow_local(&parents[1]).read_resident(|second| {
                    let bodies = [first, second];
                    let mut at = 0;
                    for run in runs {
                        let index = usize::from(run.source);
                        let start = sources[index].base + run.start;
                        let units = flat_content_range(bodies[index], start, run.len)
                            .expect("bounded splice range");
                        destination.write(at, units);
                        at += run.len as usize;
                    }
                    debug_assert_eq!(at, total);
                })
            })
        },
    );
    for (source, parent) in sources.iter_mut().zip(parents) {
        parent.store_into(heap, &mut source.parent);
    }
    result
}
