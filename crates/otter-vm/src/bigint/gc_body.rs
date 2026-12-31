//! GC-managed body for [`crate::Value::BigInt`].
//!
//! The layout is a sign, a digit count, and the magnitude's
//! little-endian `u64` digits stored inline after the body. A body owns no
//! memory outside the heap, so it is born young, dies in a scavenge, and
//! moves with the collector like a string.
//!
//! # Contents
//!
//! - [`BigIntBody`] — sign, length, and the trailing digit array.
//! - [`BigIntHandle`] — 4-byte `Gc<BigIntBody>` handle, `Copy`.
//! - [`alloc_digits`] — fill and canonicalize a fresh cell before publication.
//! - [`read_digits`] lends only the significant prefix of a pinned word tail.
//! - [`BIG_INT_BODY_TYPE_TAG`] — reserved
//!   [`otter_gc::SafeTraceable::TYPE_TAG`].
//!
//! # Invariants
//!
//! - A published body is canonical: `len` counts significant digits only and
//!   zero is `len == 0` with a clear sign. The allocation may hold spare
//!   digits past `len`; they are never read.
//! - Only the operation that allocated a body writes it, before the handle
//!   escapes. Published bodies are immutable.
//! - The allocator traces the operands in fixed stack slots. The kernel
//!   receives only borrowed post-admission inputs.
//! - Trace impl is empty: a BigInt holds no GC references.
//!
//! # See also
//! - [`super::ops`] sizes results and supplies the digit kernels.
//!
//! # Spec
//!
//! - ECMA-262 §6.1.6.2 — The BigInt Type.

use otter_gc::BodyTracer;
use otter_gc::GcHeap;
use otter_gc::GcRef;
use otter_gc::OutOfMemory;
use otter_gc::heap::PendingRoots;

/// Reserved [`otter_gc::SafeTraceable::TYPE_TAG`] for [`BigIntBody`].
pub const BIG_INT_BODY_TYPE_TAG: u8 = 0x25;

/// GC-allocated payload backing every `Value::BigInt`; the digits follow it.
#[derive(Debug)]
#[repr(C)]
pub struct BigIntBody {
    /// Map word: this value cell's type, at body offset 0.
    map: otter_gc::cell_map::TypeMap<BIG_INT_BODY_TYPE_TAG>,
    /// Keeps the length and sign in one aligned word.
    reserved: u32,
    len: u32,
    negative: bool,
}

/// Byte offset of the length word inside the body; the sign byte follows it
/// at [`BIG_INT_NEGATIVE_OFFSET`] and the digits start after the body.
pub const BIG_INT_LEN_OFFSET: usize = std::mem::offset_of!(BigIntBody, len);
/// Byte offset of the sign byte inside the body.
pub const BIG_INT_NEGATIVE_OFFSET: usize = std::mem::offset_of!(BigIntBody, negative);

/// 4-byte compressed handle to a [`BigIntBody`]. `Copy`.
pub type BigIntHandle = otter_gc::Gc<BigIntBody>;

const _: () = {
    assert!(std::mem::offset_of!(BigIntBody, map) == 0);
    assert!(size_of::<BigIntBody>().is_multiple_of(align_of::<u64>()));
    assert!(otter_gc::OBJECT_ALIGNMENT >= align_of::<u64>());
};

impl otter_gc::SafeTraceable for BigIntBody {
    otter_gc::image_scalars!(map, reserved, len, negative; words);
    const TYPE_TAG: u8 = BIG_INT_BODY_TYPE_TAG;
    const MAP: otter_gc::cell_map::MapLayout<Self> = otter_gc::cell_map::MapLayout::new(
        otter_gc::cell_map::MapWord::of_type(BIG_INT_BODY_TYPE_TAG),
        std::mem::offset_of!(Self, map),
        |body: &Self| body.map.word(),
    );

    fn trace_slots_safe(&mut self, _visitor: &mut BodyTracer<'_>) {}
}

impl otter_gc::heap::WordPayload for BigIntBody {
    type Word = u64;
}

impl BigIntBody {
    /// Read the sign and logical size without projecting the trailing digits.
    #[inline]
    pub(super) fn sign_len(&self) -> (bool, usize) {
        (self.negative, self.len as usize)
    }
}

/// The arithmetic kernels see a signed magnitude only inside the read pin.
pub(super) struct Operand<'a> {
    pub(super) negative: bool,
    pub(super) digits: &'a [u64],
}

#[inline(always)]
pub(super) fn read_digits<R>(
    pin: GcRef<'_, BigIntBody>,
    visit: impl FnOnce(Operand<'_>) -> R,
) -> R {
    pin.read_words(|body, capacity| {
        let (negative, len) = body.sign_len();
        visit(Operand {
            negative,
            digits: &capacity[..len],
        })
    })
}

/// A root visitor with nothing to add.
pub(crate) fn no_roots(_visitor: &mut otter_gc::BodyTracer<'_>) {}

/// Fill the zeroed trailing digits at their final address. The callback
/// returns the sign and cannot keep the slice or borrow the allocating heap.
pub(super) fn alloc_digits<const N: usize>(
    heap: &mut GcHeap,
    capacity: usize,
    inputs: [BigIntHandle; N],
    roots: &mut PendingRoots<'_>,
    fill: impl FnOnce([GcRef<'_, BigIntBody>; N], &mut [u64]) -> bool,
) -> Result<BigIntHandle, OutOfMemory> {
    let empty = BigIntBody {
        map: otter_gc::cell_map::TypeMap::NEW,
        reserved: 0,
        len: 0,
        negative: false,
    };
    crate::heap_read::words_from(
        heap,
        inputs,
        empty,
        capacity,
        roots,
        |body, operands, digits| {
            let negative = fill(operands, digits);
            let len = super::digits::significant_len(digits);
            body.len = len as u32;
            body.negative = negative && len != 0;
        },
    )
}

#[cfg(test)]
mod tests {
    #![forbid(unsafe_code)]
    use super::*;
    use crate::heap_read::inspect;

    #[test]
    fn digits_round_trip_through_gc_heap() {
        let mut heap = GcHeap::new().expect("heap");
        let handle = alloc_digits(&mut heap, 3, [], &mut no_roots, |[], digits| {
            digits.copy_from_slice(&[7, 9, 0]);
            true
        })
        .expect("alloc");
        inspect(&heap, handle, |pin| {
            pin.read_words(|body, words| {
                assert_eq!(body.sign_len(), (true, 2));
                assert_eq!(words, &[7, 9, 0]);
            })
        });
        inspect(&heap, handle, |pin| {
            read_digits(pin, |n| assert_eq!(n.digits, &[7, 9]))
        });
    }

    #[test]
    fn result_kernel_runs_once_on_success_and_never_on_refusal() {
        let mut heap = GcHeap::new().unwrap();
        // Keep setup out of the measured cycles even under process-wide
        // full stress. Each iteration defines its own collection policy.
        heap.set_gc_stress(0, false);
        let calls = std::cell::Cell::new(0);
        let mut input = alloc_digits(&mut heap, 1, [], &mut no_roots, |[], digits| {
            digits[0] = 7;
            false
        })
        .unwrap();
        let increment = |[operand]: [GcRef<'_, BigIntBody>; 1], out: &mut [u64]| {
            calls.set(calls.get() + 1);
            out[0] = read_digits(operand, |n| n.digits[0]) + 1;
            false
        };
        for (stride, full) in [(0, false), (1, false), (1, true)] {
            heap.set_gc_stress(stride, full);
            let (major, minor, _) = heap.collection_counters();
            let expected_calls = calls.get() + 1;
            input = alloc_digits(&mut heap, 1, [input], &mut no_roots, increment).unwrap();
            assert_eq!(calls.get(), expected_calls);
            let (after_major, after_minor, _) = heap.collection_counters();
            let cycles = (after_major - major, after_minor - minor);
            if full {
                // A concurrent start scavenges once. If helpers finish before
                // the allocation resumes, the final pause scavenges again.
                // A synchronous full cycle only needs the initial scavenge.
                assert!(matches!(cycles, (0 | 1, 1) | (1, 2)), "{cycles:?}");
            } else {
                assert_eq!(cycles, (0, u64::from(stride)));
            }
        }
        assert_eq!(
            inspect(&heap, input, |pin| read_digits(pin, |n| n.digits[0])),
            10
        );
        assert!(matches!(
            alloc_digits(&mut heap, usize::MAX, [input], &mut no_roots, increment),
            Err(OutOfMemory::AllocationTooLarge { .. })
        ));
        assert_eq!(calls.get(), 3);
    }

    #[test]
    fn zero_publishes_without_sign() {
        let mut heap = GcHeap::new().expect("heap");
        let handle = alloc_digits(&mut heap, 2, [], &mut no_roots, |[], _| true).expect("alloc");
        inspect(&heap, handle, |pin| {
            read_digits(pin, |n| {
                assert!(n.digits.is_empty());
                assert!(!n.negative);
            })
        });
    }
}
