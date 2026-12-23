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
//! - Only a noncollecting allocation may use the original operands. The
//!   collecting path reloads them from scoped handles before filling digits.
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
use otter_gc::OutOfMemory;
use otter_gc::heap::RootSlotVisitor;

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
    const TYPE_TAG: u8 = BIG_INT_BODY_TYPE_TAG;
    const MAP_WORD: otter_gc::cell_map::MapWord =
        otter_gc::cell_map::MapWord::of_type(BIG_INT_BODY_TYPE_TAG);

    fn trace_slots_safe(&mut self, _visitor: &mut BodyTracer<'_>) {}
}

impl BigIntBody {
    /// Whether the value is negative.
    #[inline]
    #[must_use]
    pub fn is_negative(&self) -> bool {
        self.negative
    }

    /// The magnitude's significant digits, least significant first.
    #[inline]
    #[must_use]
    pub fn digits(&self) -> &[u64] {
        let start = std::ptr::from_ref(self).wrapping_add(1).cast();
        // SAFETY: the initializer published at most the reserved digit count.
        unsafe { std::slice::from_raw_parts(start, self.len as usize) }
    }
}

/// A root visitor with nothing to add.
pub(crate) fn no_roots(_visitor: &mut dyn FnMut(*mut otter_gc::raw::RawGc)) {}

/// Fill the zeroed trailing digits at their final address. The callback
/// returns the sign and cannot keep the slice or borrow the allocating heap.
pub(super) fn alloc_digits<const N: usize>(
    heap: &mut GcHeap,
    capacity: usize,
    inputs: [BigIntHandle; N],
    roots: &mut RootSlotVisitor<'_>,
    fill: impl Fn([BigIntHandle; N], &mut [u64]) -> bool,
) -> Result<BigIntHandle, OutOfMemory> {
    let empty = BigIntBody {
        map: otter_gc::cell_map::TypeMap::NEW,
        reserved: 0,
        len: 0,
        negative: false,
    };
    let bytes = capacity.saturating_mul(size_of::<u64>());
    let initialize = |body: &mut BigIntBody, operands| {
        let start = std::ptr::from_mut(body).wrapping_add(1).cast();
        // SAFETY: both allocators check the full aligned size and zero
        // this tail. Only this initializer can access the unpublished cell.
        let digits = unsafe { std::slice::from_raw_parts_mut(start, capacity) };
        let negative = fill(operands, digits);
        let len = super::digits::significant_len(digits);
        body.len = len as u32;
        body.negative = negative && len != 0;
    };
    if N == 0 {
        return heap.alloc_trailing_with_roots_initialized(empty, bytes, roots, |body| {
            initialize(body, inputs)
        });
    }
    // A noncollecting allocation cannot move the inputs. On refusal it
    // returns the untouched header and has not run the digit kernel.
    let empty = match heap
        .try_alloc_trailing_no_collect_or_return(empty, bytes, |body| initialize(body, inputs))
    {
        Ok(result) => return Ok(result),
        Err(empty) => empty,
    };
    let scope = otter_gc::HandleScope::new(heap.handle_stack());
    let rooted = inputs.map(|input| scope.local(input));
    heap.alloc_trailing_with_roots_initialized(empty, bytes, roots, |body| {
        initialize(body, rooted.map(|operand| operand.get()));
    })
}

#[cfg(test)]
mod tests {
    #![forbid(unsafe_code)]
    use super::*;

    #[test]
    fn digits_round_trip_through_gc_heap() {
        let mut heap = GcHeap::new().expect("heap");
        let handle = alloc_digits(&mut heap, 3, [], &mut no_roots, |[], digits| {
            digits.copy_from_slice(&[7, 9, 0]);
            true
        })
        .expect("alloc");
        heap.read_payload(handle, |body| {
            assert_eq!(body.digits(), &[7, 9]);
            assert!(body.is_negative());
        });
    }

    #[test]
    fn result_kernel_runs_once_on_success_and_never_on_refusal() {
        let mut heap = GcHeap::new().unwrap();
        let calls = std::cell::Cell::new(0);
        let mut input = alloc_digits(&mut heap, 1, [], &mut no_roots, |[], digits| {
            digits[0] = 7;
            false
        })
        .unwrap();
        let increment = |[operand]: [BigIntHandle; 1], out: &mut [u64]| {
            calls.set(calls.get() + 1);
            out[0] = otter_gc::heap::read_payload(operand, |body| body.digits()[0]) + 1;
            false
        };
        for stride in [0, 1] {
            heap.set_gc_stress(stride, false);
            let before = heap.collection_counters().1;
            input = alloc_digits(&mut heap, 1, [input], &mut no_roots, increment).unwrap();
            assert_eq!(heap.collection_counters().1 - before, u64::from(stride));
        }
        assert_eq!(heap.read_payload(input, |body| body.digits()[0]), 9);
        assert!(matches!(
            alloc_digits(&mut heap, usize::MAX, [input], &mut no_roots, increment),
            Err(OutOfMemory::AllocationTooLarge { .. })
        ));
        assert_eq!(calls.get(), 2);
    }

    #[test]
    fn zero_publishes_without_sign() {
        let mut heap = GcHeap::new().expect("heap");
        let handle = alloc_digits(&mut heap, 2, [], &mut no_roots, |[], _| true).expect("alloc");
        heap.read_payload(handle, |body| {
            assert!(body.digits().is_empty());
            assert!(!body.is_negative());
        });
    }
}
