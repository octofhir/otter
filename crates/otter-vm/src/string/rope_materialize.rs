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

use super::{
    FlatContent, GcHeap, JsStringBody, JsStringBodyRepr, JsStringHandle, flat_content_range,
};

#[derive(Clone, Copy)]
struct Range {
    root: JsStringHandle,
    start: u32,
    len: u32,
    at: u32,
}

/// Visit leaf ranges in any order, stopping when the visitor returns false.
fn visit_ranges(mut range: Range, visit: &mut impl FnMut(u32, FlatContent<'_>) -> bool) -> bool {
    loop {
        if range.len == 0 {
            return true;
        }
        let repr = otter_gc::read_payload(range.root, |body| {
            let repr = body.repr();
            if let Some(units) = flat_content_range(body, range.start, range.len) {
                Err(visit(range.at, units))
            } else {
                Ok(repr)
            }
        });
        let repr = match repr {
            Ok(repr) => repr,
            Err(result) => return result,
        };
        match repr {
            JsStringBodyRepr::SeqFlat | JsStringBodyRepr::SeqLatin1 => {
                unreachable!("bounded sequential string range");
            }
            JsStringBodyRepr::Sliced { parent, start } => {
                range.root = parent;
                range.start += start;
            }
            JsStringBodyRepr::Cons { left, right, .. } => {
                let left_len = otter_gc::read_payload(left, |body| body.len);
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
    let range = Range {
        root: source.get(),
        start,
        len,
        at: 0,
    };
    let latin1 = fits_latin1_range(range);
    heap.alloc_trailing_at_site_with_roots_initialized(
        JsStringBody::seq(latin1, len),
        JsStringBody::trailing_bytes(latin1, len as usize),
        otter_gc::SitePlacement::Young(0),
        &mut |_| {},
        |body| {
            // Reload the cell after any collecting allocation.
            let range = Range {
                root: source.get(),
                ..range
            };
            // SAFETY: the new body reserves this exact range and encoding.
            unsafe { copy_range(range, body) };
        },
    )
}

fn fits_latin1_range(range: Range) -> bool {
    visit_ranges(range, &mut |_, units| match units {
        FlatContent::Latin1(_) => true,
        FlatContent::Wide(units) => units.iter().all(|&unit| unit <= 0xff),
    })
}

/// Read an already bounded range without flattening its source.
pub(crate) fn copy_to_utf16(root: JsStringHandle, start: u32, output: &mut [u16]) {
    let range = Range {
        root,
        start,
        len: u32::try_from(output.len()).expect("string range length"),
        at: 0,
    };
    visit_ranges(range, &mut |at, units| {
        let tail = &mut output[at as usize..];
        match units {
            FlatContent::Latin1(bytes) => {
                for (unit, &byte) in tail.iter_mut().zip(bytes) {
                    *unit = u16::from(byte);
                }
            }
            FlatContent::Wide(units) => tail[..units.len()].copy_from_slice(units),
        }
        true
    });
}

/// Whether every unit in a complete source string fits in a byte.
pub(crate) fn fits_latin1(root: JsStringHandle, len: u32) -> bool {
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
    destination: &'a mut JsStringBody,
    at: u32,
}

impl StringParts<'_> {
    /// Append the entire live source, checking the reservation before writing.
    pub(crate) fn append(&mut self, root: JsStringHandle) {
        let len = otter_gc::read_payload(root, JsStringBody::len);
        assert!(
            len <= self.destination.len() - self.at,
            "string parts exceed reservation"
        );
        let range = Range {
            root,
            start: 0,
            len,
            at: self.at,
        };
        // SAFETY: this unpublished destination cannot alias a live source.
        // The entire range fits; the initializer selected the output width.
        unsafe { copy_range(range, self.destination) };
        self.at += len;
    }
}

/// Fill a sequential string without exposing its trailing storage.
/// The caller selects Latin-1 only when all source units fit in a byte.
pub(crate) fn alloc_string_parts(
    heap: &mut GcHeap,
    latin1: bool,
    len: u32,
    fill: impl FnOnce(&mut StringParts<'_>),
) -> Result<JsStringHandle, otter_gc::OutOfMemory> {
    heap.alloc_trailing_at_site_with_roots_initialized(
        JsStringBody::seq(latin1, len),
        JsStringBody::trailing_bytes(latin1, len as usize),
        otter_gc::SitePlacement::Young(0),
        &mut |_| {},
        |destination| {
            let mut output = StringParts { destination, at: 0 };
            fill(&mut output);
            assert_eq!(output.at, len, "incomplete sequential string");
        },
    )
}

/// # Safety
/// The source and destination ranges must be valid, disjoint and have
/// compatible encodings.
unsafe fn copy_range(range: Range, destination: &mut JsStringBody) {
    visit_ranges(range, &mut |at, units| {
        let (data, wide, count) = match units {
            FlatContent::Latin1(bytes) => (bytes.as_ptr(), false, bytes.len()),
            FlatContent::Wide(units) => (units.as_ptr().cast(), true, units.len()),
        };
        // SAFETY: each visit carries a disjoint part of the admitted span.
        unsafe { destination.write_units_at(at as usize, data, wide, count) };
        true
    });
}
