//! Bounded rope-spine compaction with one direct allocation of its fringe.
//!
//! # Contents
//! - Selection of a shallow retained prefix or suffix.
//! - One-pass Latin-1 copying for short append and prepend chunks.
//! - Scalar units and rooted sequential source ranges for other fringes.
//! - Direct initialization of the exact Latin-1 or WTF-16 result body.
//!
//! # Invariants
//! - Earlier string aliases remain immutable; only fresh cells are written.
//! - Every source range and retained anchor is traced across allocation. No
//!   source address is retained before a collection can move its owner.
//! - The initializer reads the rewritten handles and cannot collect or reenter.
//! - The copied fringe preserves code-unit order, including lone surrogates.
//!
//! # See also
//! - `super::concat_string_bodies` owns rope depth admission and placement.
//! - `super::visit_leaf_chunks` owns iterative traversal of source ranges.

use super::{
    CodeUnits, FlatContent, GcHeap, JsStringBody, JsStringBodyRepr, JsStringHandle, MAX_ROPE_DEPTH,
    PairSecond, STRING_REPR_CONS, alloc_latin1_string_body_at, alloc_pair_body, flat_content,
    flat_content_range, visit_leaf_chunks,
};

enum Piece {
    Unit(u16),
    Body(JsStringHandle, u32),
    /// Prepared body length; its sequential leaves live in the run plan.
    Runs(u32),
}

struct Run<'s> {
    source: otter_gc::Local<'s, JsStringBody>,
    start: u32,
    len: u32,
}

/// On a saturating append or prepend, include the extra chunk in the fringe
/// so the caller needs no intermediate cons.
pub(super) fn extend_saturated_rope(
    heap: &mut GcHeap,
    root: JsStringHandle,
    extra: JsStringHandle,
    prefix: bool,
    placement: otter_gc::SitePlacement,
) -> Result<Option<JsStringHandle>, otter_gc::OutOfMemory> {
    if keeps_prefix(heap, root) != prefix {
        return Ok(None);
    }
    if let Some(result) = extend_latin1_fringe(heap, root, extra, prefix, placement) {
        return result.map(Some);
    }
    compact_fringe(heap, root, prefix, Some(extra), placement).map(|(result, _)| Some(result))
}

/// Collect a sequential Latin-1 fringe into one temporary byte buffer. The
/// retained anchor is the only managed input to the completed byte copy.
fn extend_latin1_fringe(
    heap: &mut GcHeap,
    root: JsStringHandle,
    extra: JsStringHandle,
    prefix: bool,
    placement: otter_gc::SitePlacement,
) -> Option<Result<JsStringHandle, otter_gc::OutOfMemory>> {
    let mut storage = [0u8; 1024];
    let mut len = 0;
    let mut copy = |source: JsStringHandle, visible: u8, len: &mut usize| {
        otter_gc::read_payload(source, |body| {
            let Some(FlatContent::Latin1(bytes)) = flat_content(body) else {
                return None;
            };
            let bytes = if visible == 0 {
                bytes
            } else {
                &bytes[..usize::from(visible)]
            };
            let end = *len + bytes.len();
            if end > storage.len() {
                return None;
            }
            let start = if prefix { storage.len() - end } else { *len };
            storage[start..start + bytes.len()].copy_from_slice(bytes);
            *len = end;
            Some(())
        })
    };
    copy(extra, 0, &mut len)?;
    let extra_len = len;
    let root_len = heap.read_payload(root, |body| body.len);
    let mut anchor = root;
    let keep_depth = loop {
        let (repr, depth) = heap.read_payload(anchor, |body| (body.repr(), body.depth()));
        let JsStringBodyRepr::Cons {
            left,
            right,
            right_prefix,
            ..
        } = repr
        else {
            break depth;
        };
        if right_prefix != 0 && !prefix {
            return None;
        }
        let (next, outer) = if prefix { (left, right) } else { (right, left) };
        let outer_len = if right_prefix == 0 {
            heap.read_payload(outer, |body| body.len)
        } else {
            u32::from(right_prefix)
        };
        if depth < MAX_ROPE_DEPTH / 2 && outer_len as usize >= len - extra_len {
            break depth;
        }
        copy(outer, right_prefix, &mut len)?;
        anchor = next;
    };
    let start = if prefix { storage.len() - len } else { 0 };
    let scope = otter_gc::HandleScope::new(heap.handle_stack());
    let retained = scope.local(anchor);
    let chunk =
        alloc_latin1_string_body_at(heap, &storage[start..start + len], placement, &mut |_| {});
    let anchor = retained.get();
    let total = root_len + extra_len as u32;
    Some(chunk.and_then(|chunk| {
        let (left, right) = if prefix {
            (anchor, chunk)
        } else {
            (chunk, anchor)
        };
        alloc_pair_body(
            heap,
            JsStringBody::pair(STRING_REPR_CONS, total, keep_depth + 1),
            left,
            PairSecond::Handle(right),
            placement,
        )
    }))
}

pub(super) fn compact_deep_rope(
    heap: &mut GcHeap,
    root: JsStringHandle,
    placement: otter_gc::SitePlacement,
) -> Result<(JsStringHandle, u8), otter_gc::OutOfMemory> {
    compact_fringe(heap, root, keeps_prefix(heap, root), None, placement)
}

fn keeps_prefix(heap: &GcHeap, root: JsStringHandle) -> bool {
    let JsStringBodyRepr::Cons {
        left,
        right,
        right_prefix,
        ..
    } = heap.read_payload(root, JsStringBody::repr)
    else {
        unreachable!("only a cons has nonzero depth");
    };
    right_prefix != 0 || heap.read_payload(left, |b| b.len) >= heap.read_payload(right, |b| b.len)
}

/// Retain a shallow subtree when its outer chunk is at least as long as
/// the fringe already selected for copying. Smaller adjoining chunks coalesce.
fn compact_fringe(
    heap: &mut GcHeap,
    root: JsStringHandle,
    keep_prefix: bool,
    extra: Option<JsStringHandle>,
    placement: otter_gc::SitePlacement,
) -> Result<(JsStringHandle, u8), otter_gc::OutOfMemory> {
    let piece = |handle: JsStringHandle, visible: u8| {
        heap.read_payload(handle, |body| {
            let length = if visible == 0 {
                body.len
            } else {
                u32::from(visible)
            };
            let part = if length == 1 {
                match flat_content(body) {
                    Some(FlatContent::Latin1(b)) => Piece::Unit(u16::from(b[0])),
                    Some(FlatContent::Wide(w)) => Piece::Unit(w[0]),
                    None => Piece::Body(handle, length),
                }
            } else {
                Piece::Body(handle, length)
            };
            (length, part)
        })
    };
    let mut parts = smallvec::SmallVec::<[_; MAX_ROPE_DEPTH as usize + 1]>::new();
    let root_len = heap.read_payload(root, |body| body.len);
    let total = if let Some(extra) = extra {
        let (len, extra) = piece(extra, 0);
        parts.push(extra);
        root_len + len
    } else {
        root_len
    };
    let mut anchor = root;
    let (anchor_len, depth) = loop {
        let (len, depth, repr) = heap.read_payload(anchor, |b| (b.len, b.depth(), b.repr()));
        let JsStringBodyRepr::Cons {
            left,
            right,
            right_prefix,
            ..
        } = repr
        else {
            break (len, depth);
        };
        if right_prefix != 0 && !keep_prefix {
            break (len, depth);
        }
        let (next, outer) = if keep_prefix {
            (left, right)
        } else {
            (right, left)
        };
        let (outer_len, part) = piece(outer, right_prefix);
        if depth < MAX_ROPE_DEPTH / 2 && outer_len >= root_len - len {
            break (len, depth);
        }
        parts.push(part);
        anchor = next;
    };
    let fringe = total - anchor_len;
    let keep_anchor = anchor_len >= fringe && depth < MAX_ROPE_DEPTH / 2;
    if !keep_anchor {
        parts.push(Piece::Body(anchor, anchor_len));
    }
    if keep_prefix {
        parts.reverse();
    }
    let len = if keep_anchor { fringe } else { total };

    let scope = otter_gc::HandleScope::new(heap.handle_stack());
    let retained = keep_anchor.then(|| scope.local(anchor));
    let mut runs = smallvec::SmallVec::<[Run; 8]>::new();
    let mut latin1 = true;
    for part in &mut parts {
        match *part {
            Piece::Unit(unit) => latin1 &= unit <= 0xff,
            Piece::Body(handle, length) => {
                visit_leaf_chunks(heap, handle, 0, length, |source, start, chunk| {
                    if chunk.is_empty() {
                        return;
                    }
                    if let CodeUnits::Utf16(units) = chunk {
                        latin1 &= units.iter().all(|&unit| unit <= 0xff);
                    }
                    runs.push(Run {
                        source: scope.local(source),
                        start,
                        len: chunk.len() as u32,
                    });
                });
                *part = Piece::Runs(length);
            }
            Piece::Runs(_) => unreachable!("a fringe is prepared once"),
        }
    }
    // Runs hold indices, so the plan can move or spill without invalidating roots.
    let chunk = heap.alloc_trailing_at_site_with_roots_initialized(
        JsStringBody::seq(latin1, len),
        JsStringBody::trailing_bytes(latin1, len as usize),
        placement,
        &mut |_| {},
        |body| {
            let mut at = 0usize;
            let mut pending = runs.iter();
            for part in &parts {
                match *part {
                    Piece::Unit(unit) => {
                        // SAFETY: this scalar supplies one readable unit and
                        // the exact destination width was proved above.
                        unsafe {
                            body.write_units_at(at, std::ptr::from_ref(&unit).cast(), true, 1)
                        };
                        at += 1;
                    }
                    Piece::Runs(length) => {
                        let end = at + length as usize;
                        while at < end {
                            let run = pending.next().expect("planned leaf range");
                            otter_gc::read_payload(run.source.get(), |source| {
                                let (data, wide) =
                                    match flat_content_range(source, run.start, run.len)
                                        .expect("planned sequential range")
                                    {
                                        FlatContent::Latin1(bytes) => (bytes.as_ptr(), false),
                                        FlatContent::Wide(units) => (units.as_ptr().cast(), true),
                                    };
                                // SAFETY: the source is a distinct rooted leaf
                                // and the destination reserved all fringe units.
                                unsafe { body.write_units_at(at, data, wide, run.len as usize) };
                            });
                            at += run.len as usize;
                        }
                        debug_assert_eq!(at, end);
                    }
                    Piece::Body(..) => unreachable!("all body ranges were prepared"),
                }
            }
            debug_assert_eq!(at, len as usize);
            debug_assert!(pending.next().is_none());
        },
    )?;
    let Some(anchor) = retained else {
        return Ok((chunk, 0));
    };
    let anchor = anchor.get();
    let (left, right) = if keep_prefix {
        (anchor, chunk)
    } else {
        (chunk, anchor)
    };
    let depth = depth + 1;
    let result = alloc_pair_body(
        heap,
        JsStringBody::pair(STRING_REPR_CONS, total, depth),
        left,
        PairSecond::Handle(right),
        placement,
    )?;
    Ok((result, depth))
}
