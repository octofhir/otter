//! Direct field selection for rooted writes and scalar edits.
//!
//! # Contents
//! [GcField] binds a direct or nested field to its owner and stored type. [Scalar]
//! limits mutable callbacks to primitive data. [EdgeSlot] admits inline
//! and boxed strong edges. Image repair uses the field offset without
//! borrowing the copied payload.
//!
//! # Invariants
//! A selector cannot run caller code with a mutable owner. The selected
//! field must be aligned and entirely inside the fixed body, even if the
//! cell has a trailing bank. Neither a compressed edge nor a user-defined
//! container is a scalar.
//!
//! # See also
//! [crate::Local::store_field], [crate::Observed::update].

#![forbid(unsafe_code)]

use crate::Gc;
use field_offset::FieldOffset;
use std::marker::PhantomData;

type Invariant<T> = PhantomData<fn(T) -> T>;

/// A single, invariant pointer-to-member produced by [crate::gc_field!].
/// Both live writes and placement into uninitialized image storage use
/// this same typed offset. No user projection runs during a heap edit.
#[repr(transparent)]
pub struct GcField<T, F> {
    member: FieldOffset<T, F>,
    invariant: Invariant<(T, F)>,
}

impl<T, F> Copy for GcField<T, F> {}
impl<T, F> Clone for GcField<T, F> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T, F> GcField<T, F> {
    #[doc(hidden)]
    #[inline]
    pub fn direct(member: FieldOffset<T, F>) -> Self {
        assert!(member.preserves_alignment(), "unaligned GC field");
        Self {
            member,
            invariant: PhantomData,
        }
    }

    /// Select a field inside an inline member. The intermediate owner must
    /// match exactly, so a path cannot implicitly follow a handle or box.
    #[must_use]
    #[inline]
    pub fn then<U>(self, inner: GcField<F, U>) -> GcField<T, U> {
        GcField::direct(self.member + inner.member)
    }

    pub(crate) const fn offset(self) -> usize {
        self.member.get_byte_offset()
    }

    #[inline(always)]
    pub(crate) fn select(self, body: &mut T) -> &mut F {
        self.member.apply_mut(body)
    }
}

/// Select a named or tuple field without lending the whole owner to an edit.
///
/// Automatic dereference cannot substitute another storage location.
/// ```compile_fail
/// use otter_gc::gc_field;
/// struct Owner { value: u32 }
/// let _ = gc_field!(Box<Owner>, value);
/// ```
///
/// The stored type cannot be coerced to its dereference target.
/// ```compile_fail,E0308
/// use otter_gc::{GcField, gc_field};
/// struct Owner { value: Box<u32> }
/// let _: GcField<Owner, u32> = gc_field!(Owner, value);
/// ```
///
/// ```compile_fail,E0277
/// use otter_gc::{GcMut, gc_field, test_support::OpaquePair};
/// fn overwrite(pin: GcMut<'_, OpaquePair>, saved: otter_gc::Gc<()>) {
///     pin.update(gc_field!(OpaquePair, first), |slot| *slot = saved);
/// }
/// ```
///
/// ```compile_fail,E0308
/// use otter_gc::{GcHeap, Local, test_support::OpaqueLeaf};
/// struct Pair { next: otter_gc::Gc<OpaqueLeaf>, other: otter_gc::Gc<OpaqueLeaf> }
/// impl otter_gc::SafeTraceable for Pair {
///     const TYPE_TAG: u8 = 33;
///     fn trace_slots_safe(&mut self, v: &mut otter_gc::BodyTracer<'_>) {
///         v.handle(&mut self.next);
///         v.handle(&mut self.other);
///     }
/// }
/// fn inject(heap: &mut GcHeap, parent: Local<'_, Pair>, live: Local<'_, OpaqueLeaf>,
///           stale: otter_gc::Gc<OpaqueLeaf>) {
///     parent.store_field(heap, &live, |body: &mut Pair| {
///         body.other = stale;
///         &mut body.next
///     });
/// }
/// ```
#[macro_export]
macro_rules! gc_field {
    ($owner:path, $field:tt) => {{
        let member = $crate::__typed_field_offset!($owner => $field);
        $crate::GcField::direct(member)
    }};
}

#[cfg(test)]
mod tests {
    #[test]
    fn field_uses_one_word_for_live_and_image_writes() {
        struct Pair(u8, u32);
        let field = crate::gc_field!(Pair, 1);
        assert_eq!(size_of_val(&field), size_of::<usize>());
        assert_eq!(field.offset(), std::mem::offset_of!(Pair, 1));
        let mut pair = Pair(7, 1);
        *field.select(&mut pair) = 12;
        assert_eq!((pair.0, pair.1), (7, 12));
    }
}

mod sealed {
    pub trait Scalar {}
    pub trait Slot {}
}

/// Primitive data that cannot contain a traced slot.
pub trait Scalar: sealed::Scalar {}

macro_rules! scalars {
    ($($t:ty),*) => {$(
        impl sealed::Scalar for $t {}
        impl Scalar for $t {}
    )*};
}
scalars!(
    (),
    bool,
    char,
    u8,
    u16,
    u32,
    u64,
    u128,
    usize,
    i8,
    i16,
    i32,
    i64,
    i128,
    isize,
    f32,
    f64
);

/// Supported destinations for a single rooted edge.
pub trait EdgeSlot<U>: sealed::Slot {
    #[doc(hidden)]
    fn slot(&mut self) -> &mut Gc<U>;
}

impl<U> sealed::Slot for Gc<U> {}
impl<U> EdgeSlot<U> for Gc<U> {
    fn slot(&mut self) -> &mut Gc<U> {
        self
    }
}
impl<U> sealed::Slot for Box<Gc<U>> {}
impl<U> EdgeSlot<U> for Box<Gc<U>> {
    fn slot(&mut self) -> &mut Gc<U> {
        self
    }
}
