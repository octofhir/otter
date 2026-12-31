//! Shared append-only Latin-1 storage for ropes.
//!
//! # Contents
//! - Append into unused capacity, copy the visible bytes on a fork, or
//!   start the next tail when the existing one is full.
//!
//! # Invariants
//! A rope's visible prefix never changes. Only the latest version of a
//! tail can append in place, and it writes past every previous version.
//! The tail slab stays internal. Readers project exactly the containing
//! rope's length, including through hashing, slicing and compaction.
//! A new slab initializes its full capacity in place. No payload borrow
//! survives a collecting allocation.
//!
//! # See also
//! - `super::JsStringBody` owns the collector and JIT layout.

#![forbid(unsafe_code)]

use super::{
    GcHeap, JsStringBody, JsStringBodyRepr, JsStringHandle, LATIN1_TAIL_CAPACITY, MAX_ROPE_DEPTH,
    PairSecond, STRING_REPR_BUFFERED, alloc_pair_body,
};
use crate::heap_read::CurrentPayload as _;
use crate::heap_read::RootCurrent as _;

pub(super) fn append(
    heap: &mut GcHeap,
    source: JsStringHandle,
    depth: u8,
    length: u32,
    suffix: &[u8],
    placement: otter_gc::SitePlacement,
) -> Result<Option<JsStringHandle>, otter_gc::OutOfMemory> {
    let capacity = LATIN1_TAIL_CAPACITY;
    assert!((1..=usize::from(capacity)).contains(&suffix.len()));
    let count = suffix.len() as u8;
    let repr = heap.read_resident(source, JsStringBody::repr);
    let mut body = JsStringBody::pair(STRING_REPR_BUFFERED, length, depth);
    let mut bytes = [0; LATIN1_TAIL_CAPACITY as usize];
    let mut prefix = source;
    let mut written = 0;

    if let JsStringBodyRepr::Cons {
        left,
        right,
        right_prefix,
        ..
    } = repr
        && right_prefix > 0
        && right_prefix <= capacity - count
    {
        body.tail_len = right_prefix + count;
        if heap.read_payload(right, |body| body.tail_len) == right_prefix {
            let scope = otter_gc::HandleScope::new(heap.handle_stack());
            let tail = scope.local(right, heap);
            let result = alloc_pair_body(
                heap,
                body,
                scope.local(left, heap),
                PairSecond::Handle(tail),
                placement,
            )?;
            let [_, tail] = heap.read_resident(result, crate::heap_read::string_tail::children);
            crate::heap_read::extend_tail(
                heap,
                tail,
                otter_gc::raw::AppendBytes {
                    cursor: otter_gc::gc_field!(JsStringBody, tail_len),
                    capacity: otter_gc::gc_field!(JsStringBody, len),
                    expected: right_prefix,
                    suffix,
                },
            );
            return Ok(Some(result));
        }
        prefix = left;
        written = right_prefix;
        heap.read_resident(right, |body| {
            let end = usize::from(written);
            bytes[..end].copy_from_slice(&crate::heap_read::string_tail::latin1(body)[..end]);
        });
    } else {
        if depth == MAX_ROPE_DEPTH {
            return Ok(None);
        }
        body.depth += 1;
    }

    let start = usize::from(written);
    bytes[start..start + suffix.len()].copy_from_slice(suffix);
    written += count;
    body.tail_len = written;
    let mut slab = JsStringBody::seq(true, u32::from(capacity));
    slab.tail_len = written;
    let scope = otter_gc::HandleScope::new(heap.handle_stack());
    let prefix = scope.local(prefix, heap);
    let tail = heap.alloc_inline_words(
        slab,
        bytes.len(),
        placement,
        &mut |_| {},
        bytes.iter().copied(),
    )?;
    alloc_pair_body(
        heap,
        body,
        prefix,
        PairSecond::Handle(scope.local(tail, heap)),
        placement,
    )
    .map(Some)
}
