//! Materialize a rope range directly into its final sequential body.
//!
//! # Contents
//! - Width selection and a single initialized allocation.
//! - Bounded concatenation of live string parts into a fresh body.
//! - Range traversal with explicit destination offsets.
//! - Widening a bounded range into a caller's UTF-16 buffer.
//!
//! # Invariants
//! Recursion always takes the shorter output range. A u32 length bounds
//! the stack to 32 levels even on an unbalanced append spine. The source
//! root is rewritten if allocation collects. The initializer borrows its
//! new location and never retains a payload address across collection.
//!
//! # See also
//! - `super::flatten_in_place` publishes the result to existing aliases.

#![forbid(unsafe_code)]

use crate::heap_read::children;
use otter_gc::InitRead;

use super::{
    CodeUnits, GcHeap, JsStringBody, JsStringBodyRepr, JsStringHandle, flat_content_range,
};

#[derive(Clone, Copy)]
struct Range<'h> {
    root: otter_gc::GcRef<'h, JsStringBody>,
    start: u32,
    len: u32,
    at: u32,
}

/// Visit leaf ranges in any order, stopping when the visitor returns false.
fn visit_ranges(mut range: Range<'_>, visit: &mut impl FnMut(u32, CodeUnits<'_>) -> bool) -> bool {
    loop {
        if range.len == 0 {
            return true;
        }
        let (start, [first, second]) = children(range.root, (), |body, ()| {
            let null = JsStringHandle::null();
            match JsStringBody::repr(body) {
                JsStringBodyRepr::SeqFlat | JsStringBodyRepr::SeqLatin1 => (0, [null, null]),
                JsStringBodyRepr::Sliced { parent, start } => (start, [parent, null]),
                JsStringBodyRepr::Cons { left, right, .. } => (0, [left, right]),
            }
        });
        match (first, second) {
            (None, None) => {
                return range.root.read_resident(|body| {
                    let units = flat_content_range(body, range.start, range.len)
                        .expect("bounded sequential string range");
                    visit(range.at, units)
                });
            }
            (Some(parent), None) => {
                range.root = parent;
                range.start += start;
            }
            (None, Some(_)) => unreachable!("rope without a left child"),
            (Some(left), Some(right)) => {
                let left_len = left.read(JsStringBody::len);
                let split = left_len.saturating_sub(range.start).min(range.len);
                let a = Range {
                    root: left,
                    len: split,
                    ..range
                };
                let b = Range {
                    root: right,
                    start: range.start.saturating_sub(left_len),
                    len: range.len - split,
                    at: range.at + split,
                };
                let (small, large) = if a.len <= b.len { (a, b) } else { (b, a) };
                if small.len != 0 && !visit_ranges(small, visit) {
                    return false;
                }
                range = large;
            }
        }
    }
}

/// Fill the final cell from a scoped source reloaded after allocation. Range coordinates are already clamped by the caller.
pub(super) fn materialize(
    heap: &mut GcHeap,
    source: &otter_gc::Local<'_, JsStringBody>,
    start: u32,
    len: u32,
) -> Result<JsStringHandle, otter_gc::OutOfMemory> {
    // Capture only the coordinates and a root. Each pass resolves its
    // own current range, so no pre-allocation handle reaches the initializer.
    let latin1 = fits_latin1_range(Range {
        root: source.borrow(heap),
        start,
        len,
        at: 0,
    });
    allocate_seq(
        heap,
        latin1,
        len,
        otter_gc::SitePlacement::Young(0),
        &mut |_| {},
        |mut destination, heap| {
            let range = Range {
                root: heap.borrow_local(source),
                start,
                len,
                at: 0,
            };
            copy_range(range, &mut destination);
        },
    )
}

fn fits_latin1_range(range: Range<'_>) -> bool {
    visit_ranges(range, &mut |_, units| match units {
        CodeUnits::Latin1(_) => true,
        CodeUnits::Utf16(units) => units.iter().all(|&unit| unit <= 0xff),
    })
}

/// Read an already bounded range without flattening its source.
pub(crate) fn copy_to_utf16(root: otter_gc::GcRef<JsStringBody>, start: u32, output: &mut [u16]) {
    let range = Range {
        root,
        start,
        len: u32::try_from(output.len()).expect("string range length"),
        at: 0,
    };
    copy_range(range, &mut Destination::Wide(output));
}

/// Whether every unit in a complete source string fits in a byte.
pub(crate) fn fits_latin1(root: otter_gc::GcRef<JsStringBody>, len: u32) -> bool {
    fits_latin1_range(Range {
        root,
        start: 0,
        len,
        at: 0,
    })
}

/// A cursor into a fresh sequential allocation. Only the allocating
/// initializer can create one; callers cannot select an output address.
pub(crate) struct StringParts<'a> {
    destination: Destination<'a>,
    at: u32,
}

impl StringParts<'_> {
    /// Append the entire live source, checking the reservation before writing.
    pub(crate) fn append(&mut self, root: otter_gc::GcRef<'_, JsStringBody>) {
        let len = root.read(JsStringBody::len);
        assert!(
            len as usize <= self.destination.len() - self.at as usize,
            "string parts exceed reservation"
        );
        let range = Range {
            root,
            start: 0,
            len,
            at: self.at,
        };
        copy_range(range, &mut self.destination);
        self.at += len;
    }
}

/// Fill a sequential string without exposing its trailing storage.
/// The caller selects Latin-1 only when all source units fit in a byte.
pub(crate) fn alloc_string_parts(
    heap: &mut GcHeap,
    latin1: bool,
    len: u32,
    fill: impl FnOnce(&mut StringParts<'_>, InitRead<'_>),
) -> Result<JsStringHandle, otter_gc::OutOfMemory> {
    allocate_seq(
        heap,
        latin1,
        len,
        otter_gc::SitePlacement::Young(0),
        &mut |_| {},
        |destination, heap| {
            let mut output = StringParts { destination, at: 0 };
            fill(&mut output, heap);
            assert_eq!(output.at, len, "incomplete sequential string");
        },
    )
}

fn copy_range(range: Range<'_>, destination: &mut Destination<'_>) {
    visit_ranges(range, &mut |at, units| {
        destination.write(at as usize, units);
        true
    });
}

pub(super) enum Destination<'a> {
    Latin1(&'a mut [u8]),
    Wide(&'a mut [u16]),
}

impl Destination<'_> {
    fn len(&self) -> usize {
        match self {
            Self::Latin1(s) => s.len(),
            Self::Wide(s) => s.len(),
        }
    }

    #[inline]
    pub(super) fn write(&mut self, at: usize, units: CodeUnits<'_>) {
        match (self, units) {
            (Self::Latin1(out), CodeUnits::Latin1(src)) => {
                out[at..][..src.len()].copy_from_slice(src)
            }
            (Self::Wide(out), CodeUnits::Utf16(src)) => out[at..][..src.len()].copy_from_slice(src),
            (Self::Latin1(out), CodeUnits::Utf16(src)) => {
                for (slot, &unit) in out[at..][..src.len()].iter_mut().zip(src) {
                    debug_assert!(unit <= 0xff);
                    *slot = unit as u8;
                }
            }
            (Self::Wide(out), CodeUnits::Latin1(src)) => {
                for (slot, &unit) in out[at..][..src.len()].iter_mut().zip(src) {
                    *slot = u16::from(unit);
                }
            }
        }
    }
}

pub(super) fn allocate_seq(
    heap: &mut GcHeap,
    latin1: bool,
    len: u32,
    placement: otter_gc::SitePlacement,
    roots: &mut otter_gc::heap::PendingRoots<'_>,
    fill: impl FnOnce(Destination<'_>, InitRead<'_>),
) -> Result<JsStringHandle, otter_gc::OutOfMemory> {
    let body = JsStringBody::seq(latin1, len);
    if latin1 {
        heap.alloc_inline_units(body, len as usize, placement, roots, |tail, read| {
            fill(Destination::Latin1(tail), read)
        })
    } else {
        heap.alloc_inline_units(body, len as usize, placement, roots, |tail, read| {
            fill(Destination::Wide(tail), read)
        })
    }
}
