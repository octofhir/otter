//! Typed writers for stopped heap images.
//!
//! # Contents
//! - [ImageScalar] writes initialized fields in their native representation.
//! - [crate::image_record!] checks fixed records exhaustively.
//! - [crate::image_scalars!] binds a fixed prefix and optional live tail.
//!
//! # Invariants
//! Writers never read structural padding. A reset-only field is explicitly
//! named and remains zero until the restore hook initializes it.
//!
//! # See also
//! - [super::SafeTraceable::IMAGE_WRITER] registers the writer with the body.

#![forbid(unsafe_code)]

/// A field whose complete native representation can be written without
/// reading padding. The destination is the field's exact byte range.
pub trait ImageScalar {
    /// Store the field in native byte order.
    fn write_image_scalar(&self, dst: &mut [u8]);

    /// Write precisely this field, leaving surrounding bytes untouched.
    #[inline]
    fn write_image_at(&self, dst: &mut [u8], at: usize) {
        self.write_image_scalar(&mut dst[at..][..size_of_val(self)]);
    }
}

macro_rules! number {
    ($($ty:ty),*) => {$(
        impl ImageScalar for $ty {
            #[inline]
            fn write_image_scalar(&self, dst: &mut [u8]) {
                dst.copy_from_slice(&self.to_ne_bytes());
            }
        }
    )*};
}
number!(u8, u16, u32, u64, i8, i16, i32, i64, usize, isize, f32, f64);

impl<T: Copy + ImageScalar> ImageScalar for std::cell::Cell<T> {
    fn write_image_scalar(&self, dst: &mut [u8]) {
        self.get().write_image_scalar(dst);
    }
}

impl<T: ?Sized> ImageScalar for std::marker::PhantomData<T> {
    fn write_image_scalar(&self, dst: &mut [u8]) {
        assert!(dst.is_empty());
    }
}

impl ImageScalar for std::sync::atomic::AtomicU8 {
    fn write_image_scalar(&self, dst: &mut [u8]) {
        self.load(std::sync::atomic::Ordering::Relaxed)
            .write_image_scalar(dst);
    }
}

impl ImageScalar for std::sync::atomic::AtomicU64 {
    fn write_image_scalar(&self, dst: &mut [u8]) {
        self.load(std::sync::atomic::Ordering::Relaxed)
            .write_image_scalar(dst);
    }
}

impl<T: ImageScalar> ImageScalar for [T] {
    fn write_image_scalar(&self, dst: &mut [u8]) {
        assert_eq!(dst.len(), size_of_val(self));
        if size_of::<T>() != 0 {
            for (out, value) in dst.chunks_exact_mut(size_of::<T>()).zip(self) {
                value.write_image_scalar(out);
            }
        }
    }
}

impl<T: ImageScalar, const N: usize> ImageScalar for [T; N] {
    fn write_image_scalar(&self, dst: &mut [u8]) {
        self.as_slice().write_image_scalar(dst);
    }
}

impl ImageScalar for bool {
    fn write_image_scalar(&self, dst: &mut [u8]) {
        dst[0] = u8::from(*self);
    }
}

impl<T: ?Sized> ImageScalar for crate::Gc<T> {
    fn write_image_scalar(&self, dst: &mut [u8]) {
        self.offset().write_image_scalar(dst);
    }
}

impl ImageScalar for crate::cell_map::CellMap {
    fn write_image_scalar(&self, dst: &mut [u8]) {
        self.word().write_image_scalar(dst);
    }
}

impl<const TAG: u8> ImageScalar for crate::cell_map::TypeMap<TAG> {
    fn write_image_scalar(&self, dst: &mut [u8]) {
        self.word().write_image_scalar(dst);
    }
}

impl ImageScalar for crate::heap::SharedWord {
    fn write_image_scalar(&self, dst: &mut [u8]) {
        self.get().write_image_scalar(dst);
    }
}

/// Write an exhaustive, fixed-size record into zeroed memory. This also
/// supports stack templates for the same type used in the heap.
#[macro_export]
macro_rules! image_record {
    ($ty:ty, $($field:tt),+ $(,)?) => {
        impl $crate::trace::ImageScalar for $ty {
            fn write_image_scalar(&self, dst: &mut [u8]) {
                let Self { $($field: _),+ } = self;
                assert_eq!(dst.len(), ::core::mem::size_of::<Self>());
                $(
                    $crate::trace::ImageScalar::write_image_at(
                        &self.$field, dst, ::core::mem::offset_of!(Self, $field)
                    );
                )+
            }
        }
    };
}

/// Declare the complete scalar prefix and write the initialized tail of
/// a stopped cell. Structural padding and unused capacity start at zero.
/// Use `; words` only for fully initialized, padding-free native word banks.
/// A `skip` list accounts for reset-only fields. Their zero storage must be
/// valid or replaced by the restore hook before a payload reference is formed.
/// The fixed fields use the same offsets for in-process and executable images.
#[macro_export]
macro_rules! image_scalars {
    (record) => {
        const IMAGE_WRITER: Option<$crate::trace::ImagePayloadWriter<Self>> =
            Some(|body, dst| $crate::trace::ImageScalar::write_image_scalar(&**body, dst));
    };
    ($($field:tt),+ $(,)?; words) => {
        $crate::image_scalars!($($field),+; |body, tail| { body.write_image_words(tail); });
    };
    ($($field:tt),+ $(,)?; $(skip $($skip:tt),+ $(,)?;)? |$body:ident, $tail:ident| $write:block) => {
        const IMAGE_WRITER: Option<$crate::trace::ImagePayloadWriter<Self>> =
            Some(|$body, bytes| {
                let Self { $($field: _),+ $(, $($skip: _),+)? } = &**$body;
                let (fixed, $tail) = bytes.split_at_mut($body.image_tail_offset());
                $(
                    let at = ::core::mem::offset_of!(Self, $field);
                    $crate::trace::ImageScalar::write_image_at(&$body.$field, fixed, at);
                )+
                $write
            });
    };
}
