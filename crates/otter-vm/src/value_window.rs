//! Borrowed arguments and captures that can be read across collections.
//!
//! # Contents
//! - [`ValueWindow`] reads immutable inputs or collector-writable slots.
//! - Tenured captures reload their shared words without casting a slice.
//! - [`Values`] loads each element when the iterator reaches it.
//!
//! # Invariants
//! - A window never lends references to individual values. Moving roots
//!   live in cells; plain slices must remain immutable for the whole call.
//! - A copied value is not a root. Reload after allocation or keep a local.
//!
//! # See also
//! - [`crate::runtime_cx::NativeCallRoots`] owns writable call inputs.

#![forbid(unsafe_code)]

use crate::Value;
use otter_gc::heap::SharedWord;
use std::cell::Cell;

/// Copyable view of a live argument or capture range.
#[derive(Clone, Copy)]
pub struct ValueWindow<'a>(Slots<'a>);

#[derive(Clone, Copy)]
enum Slots<'a> {
    Fixed(&'a [Value]),
    Live(&'a [Cell<Value>]),
    Captures(&'a [SharedWord]),
}

impl<'a> ValueWindow<'a> {
    /// An empty argument list.
    pub const EMPTY: ValueWindow<'static> = ValueWindow(Slots::Fixed(&[]));

    /// Borrow immutable values. This does not register them as roots.
    pub const fn from_slice(values: &'a [Value]) -> Self {
        Self(Slots::Fixed(values))
    }

    pub(crate) fn from_cells(cells: &'a [Cell<Value>]) -> Self {
        Self(Slots::Live(cells))
    }

    pub(crate) fn captures(words: &'a [SharedWord]) -> Self {
        Self(Slots::Captures(words))
    }

    /// Number of initialized slots.
    pub fn len(self) -> usize {
        match self.0 {
            Slots::Fixed(v) => v.len(),
            Slots::Live(v) => v.len(),
            Slots::Captures(v) => v.len(),
        }
    }

    /// Whether there are no inputs.
    pub fn is_empty(self) -> bool {
        self.len() == 0
    }

    /// Read the current value without lending the slot.
    #[inline]
    pub fn get(self, index: usize) -> Option<Value> {
        match self.0 {
            Slots::Fixed(v) => v.get(index).copied(),
            Slots::Live(v) => v.get(index).map(Cell::get),
            Slots::Captures(v) => v.get(index).map(|word| Value::from_abi_bits(word.get())),
        }
    }

    /// Read a required slot. Panics if the caller did not establish its arity.
    #[inline]
    pub fn at(self, index: usize) -> Value {
        self.get(index).expect("missing required input slot")
    }

    /// Missing JavaScript arguments evaluate to undefined.
    #[inline]
    pub fn argument(self, index: usize) -> Value {
        self.get(index).unwrap_or(Value::UNDEFINED)
    }

    /// Read the first value, if present.
    pub fn first(self) -> Option<Value> {
        self.get(0)
    }

    /// The slots from start to the end, clamped to this window.
    #[must_use]
    pub fn tail(self, start: usize) -> Self {
        match self.0 {
            Slots::Fixed(v) => Self::from_slice(&v[start.min(v.len())..]),
            Slots::Live(v) => Self::from_cells(&v[start.min(v.len())..]),
            Slots::Captures(v) => Self::captures(&v[start.min(v.len())..]),
        }
    }

    /// The first len slots, clamped to this window.
    #[must_use]
    pub fn prefix(self, len: usize) -> Self {
        match self.0 {
            Slots::Fixed(v) => Self::from_slice(&v[..len.min(v.len())]),
            Slots::Live(v) => Self::from_cells(&v[..len.min(v.len())]),
            Slots::Captures(v) => Self::captures(&v[..len.min(v.len())]),
        }
    }

    /// Load each value on demand, not when the iterator is created.
    pub fn iter(self) -> Values<'a> {
        Values {
            slots: self,
            indices: 0..self.len(),
        }
    }
}

/// By-value iterator over a borrowed input range.
#[derive(Clone)]
pub struct Values<'a> {
    slots: ValueWindow<'a>,
    indices: std::ops::Range<usize>,
}

impl Iterator for Values<'_> {
    type Item = Value;
    fn next(&mut self) -> Option<Value> {
        self.slots.get(self.indices.next()?)
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.indices.size_hint()
    }
}

impl DoubleEndedIterator for Values<'_> {
    fn next_back(&mut self) -> Option<Value> {
        self.slots.get(self.indices.next_back()?)
    }
}

impl ExactSizeIterator for Values<'_> {}
impl std::iter::FusedIterator for Values<'_> {}

impl<'a> IntoIterator for ValueWindow<'a> {
    type Item = Value;
    type IntoIter = Values<'a>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl<'a> From<&'a [Value]> for ValueWindow<'a> {
    fn from(values: &'a [Value]) -> Self {
        Self::from_slice(values)
    }
}

impl<'a, const N: usize> From<&'a [Value; N]> for ValueWindow<'a> {
    fn from(values: &'a [Value; N]) -> Self {
        Self::from_slice(values)
    }
}

impl<'a> From<&'a Vec<Value>> for ValueWindow<'a> {
    fn from(values: &'a Vec<Value>) -> Self {
        Self::from_slice(values)
    }
}

impl<'a, A: smallvec::Array<Item = Value>> From<&'a smallvec::SmallVec<A>> for ValueWindow<'a> {
    fn from(values: &'a smallvec::SmallVec<A>) -> Self {
        Self::from_slice(values)
    }
}

impl std::fmt::Debug for ValueWindow<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}
