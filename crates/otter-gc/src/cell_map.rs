//! Cell map word: the first `u32` of a value cell's body.
//!
//! Every cell a JavaScript program can hold as a value carries, at the fixed
//! byte offset [`MAP_WORD_OFFSET`] from the cell start, one word that
//! identifies its layout. For an ordinary object the word is its hidden class
//! (the compressed offset of its shape cell); for every other value cell it is
//! derived from the type tag and optionally an immutable layout variant.
//! A shape check on a value of unknown type is therefore one load and one
//! compare: no other cell's map word can equal a shape.
//!
//! # Contents
//!
//! - [`MAP_WORD_OFFSET`] — byte offset of the map word from the cell start.
//! - [`CellMap`] — the constant map word of a value cell without a shape.
//! - [`TypeMap`] — the first field of such a body, correct by construction.
//! - [`MapWord`] — what a body type promises about its first word.
//!
//! # Invariants
//!
//! - A shape word is a nonzero cage offset of a live cell, so it is a
//!   multiple of the cell alignment (8). A type map word has its low three
//!   bits set, so it never equals a shape word or zero.
//! - A body with a declared value map keeps that word
//!   at body offset 0 for its whole life; allocation checks it in debug
//!   builds.
//! - An unqualified type map fits a 12-bit compare immediate. Variant maps
//!   encode their ordinal above the tag and alignment bits.
//! - Evacuation preserves the map word byte for byte. Forwarding lives
//!   entirely in the source header, which outlives payload ownership.
//!
//! # See also
//!
//! - [`crate::header`] — the 8-byte header the map word follows.
//! - [`crate::trace::SafeTraceable::MAP`] — the per-type declaration.

#![forbid(unsafe_code)]

use crate::header::HEADER_SIZE;

/// Byte offset of the map word from the start of a cell (header included).
pub const MAP_WORD_OFFSET: usize = HEADER_SIZE;

/// Low bits every type map word carries; no cell offset has them.
pub const TYPE_MAP_LOW_BITS: u32 = 0b111;

/// The map word of a value cell whose type alone fixes its layout.
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CellMap(u32);

impl CellMap {
    /// Shift of an immutable variant in a map word.
    pub const VARIANT_SHIFT: u32 = u8::BITS + 3;

    /// The map word of the default layout of type `tag`.
    #[inline]
    #[must_use]
    pub const fn of_type(tag: u8) -> Self {
        Self(((tag as u32) << 3) | TYPE_MAP_LOW_BITS)
    }

    /// The map word of one immutable layout within a cell type.
    #[must_use]
    pub const fn of_variant(tag: u8, variant: u8) -> Self {
        Self(Self::of_type(tag).0 | ((variant as u32) << Self::VARIANT_SHIFT))
    }

    /// The immutable layout ordinal.
    #[must_use]
    pub const fn variant(self) -> u32 {
        self.0 >> Self::VARIANT_SHIFT
    }

    /// The raw word as stored at [`MAP_WORD_OFFSET`].
    #[inline]
    #[must_use]
    pub const fn word(self) -> u32 {
        self.0
    }
}

const _: () = assert!(CellMap::of_type(u8::MAX).word() < 1 << 12);

/// The `map` field of a value cell body with type tag `TAG`: the body's
/// first field, holding [`CellMap::of_type`]`(TAG)` by construction.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct TypeMap<const TAG: u8>(u32);

impl<const TAG: u8> TypeMap<TAG> {
    /// The encoded value stored in the cell.
    #[must_use]
    pub const fn word(self) -> u32 {
        self.0
    }

    /// The one value of this field.
    pub const NEW: Self = Self(CellMap::of_type(TAG).word());
}

impl<const TAG: u8> Default for TypeMap<TAG> {
    #[inline]
    fn default() -> Self {
        Self::NEW
    }
}

impl<const TAG: u8> std::fmt::Debug for TypeMap<TAG> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "TypeMap({:#x})", self.0)
    }
}

/// What a body type stores in its first word.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MapWord {
    /// An internal cell no program value refers to; no promise.
    Internal,
    /// A value cell whose first word is the offset of its shape cell.
    Shape,
    /// A value cell whose first word is this constant.
    Type(CellMap),
    /// A value cell chooses one of `count` immutable layouts of this type.
    Variants {
        /// Cell type that owns the maps.
        tag: u8,
        /// Number of consecutive variants, starting at zero.
        count: u8,
    },
}

impl MapWord {
    /// The declaration for a value cell of type tag `tag` without a shape.
    #[inline]
    #[must_use]
    pub const fn of_type(tag: u8) -> Self {
        Self::Type(CellMap::of_type(tag))
    }

    /// Whether `word`, read at body offset 0, keeps this declaration.
    #[inline]
    #[must_use]
    pub const fn holds(self, word: u32) -> bool {
        match self {
            Self::Internal => true,
            Self::Shape => word != 0 && word & TYPE_MAP_LOW_BITS == 0,
            Self::Type(map) => word == map.word(),
            Self::Variants { tag, count } => {
                word & ((1 << CellMap::VARIANT_SHIFT) - 1) == CellMap::of_type(tag).word()
                    && CellMap(word).variant() < count as u32
            }
        }
    }
}

/// A map declaration and its typed projection. Only the declaration is
/// stored in the trace table. Debug builds validate the initialized field
/// without interpreting arbitrary body bytes or padding as an integer.
pub struct MapLayout<T: ?Sized> {
    /// The contract for generated code.
    pub declaration: MapWord,
    read: fn(&T) -> u32,
}

impl<T: ?Sized> MapLayout<T> {
    /// Internal cells have no map field.
    pub const INTERNAL: Self = Self {
        declaration: MapWord::Internal,
        read: |_| 0,
    };

    /// Bind the declaration to the first field of the concrete body.
    pub const fn new(declaration: MapWord, offset: usize, read: fn(&T) -> u32) -> Self {
        assert!(offset == 0);
        Self { declaration, read }
    }

    #[inline(always)]
    pub(crate) fn check(&self, payload: &T)
    where
        T: crate::SafeTraceable,
    {
        if cfg!(debug_assertions) && !matches!(self.declaration, MapWord::Internal) {
            let word = (self.read)(payload);
            assert!(
                self.declaration.holds(word),
                "type tag {:#x} allocated with map word {word:#x}, declared {:?}",
                T::TYPE_TAG,
                self.declaration
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn type_maps_never_look_like_cell_offsets() {
        for tag in 0..=u8::MAX {
            let word = CellMap::of_type(tag).word();
            assert_ne!(word % 8, 0);
            assert!(!MapWord::Shape.holds(word));
            assert!(MapWord::of_type(tag).holds(word));
        }
        assert!(MapWord::Shape.holds(0x4_0078));
        assert!(!MapWord::Shape.holds(0));
    }
}
