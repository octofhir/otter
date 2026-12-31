//! Cached decimal text of Numbers, laid out for generated code.
//!
//! # Contents
//! - [`NumberStrings`] — the decimal strings of the small non-negative
//!   integers by value, and those of other recently converted Numbers in a
//!   direct-mapped table keyed by their bits.
//! - [`NumberStringEntry`] — one table entry: the bits and their string.
//! - [DecimalCache] stores decimal bytes without materializing any JS cells.
//! - [Occupied] tracks groups with a live string. Only the VM populates slots.
//! - Layout constants generated code reads both tables through.
//!
//! # Invariants
//! - An empty small slot or entry holds `undefined`; a filled one holds the
//!   string `ToString` gives its Number, which never changes.
//! - An entry's index is [`number_string_index`] of its bits; generated code
//!   computes the same index.
//! - The heap lazily owns one boxed table whose address never changes while the
//!   isolate does. Every string is traced as a root, so a collection rewrites
//!   its transparent root cell in place without changing the table stride.
//! - Decimal bytes are the same canonical Number text as the boxed cache.
//!   They contain no heap references and can be borrowed without allocating.
//!
//! # See also
//! - `super::concat` fills the tables on conversion.

#![forbid(unsafe_code)]

use crate::number::ecma::{ECMA_BUF_LEN, f64_to_ecma_string_buf};
use crate::{Value, gc_trace::RootCell};
use std::cell::Cell;

/// Upper bound (exclusive) of the small integers cached by value.
pub const NUMBER_STRINGS_SMALL: usize = 1024;
/// Entries of the direct-mapped table; a power of two.
pub const NUMBER_STRINGS_ENTRIES: usize = 1024;
/// Byte offset of the first entry from the start of [`NumberStrings`].
pub const NUMBER_STRINGS_ENTRIES_BYTE: usize = std::mem::offset_of!(NumberStrings, entries);
/// Byte offset of an entry's string from the start of the entry.
pub const NUMBER_STRING_ENTRY_STRING_BYTE: usize = std::mem::offset_of!(NumberStringEntry, string);
/// Log2 of an entry's size.
pub const NUMBER_STRING_ENTRY_SHIFT: u32 = 4;

const DECIMAL_TEXT_BITS: u32 = 6;

#[derive(Debug, Clone, Copy)]
struct DecimalText {
    bits: u64,
    bytes: [u8; ECMA_BUF_LEN],
    len: u8,
}

impl DecimalText {
    const EMPTY: Self = Self {
        bits: 0,
        bytes: [0; ECMA_BUF_LEN],
        len: 0,
    };
}

/// One direct-mapped entry.
#[repr(C)]
#[derive(Debug)]
struct NumberStringEntry {
    /// The Number's IEEE bits.
    bits: Cell<u64>,
    /// Its decimal string, or `undefined` while the entry is empty.
    string: RootCell<Value>,
}

/// One bit per group of 16. Slots never become empty after the first
/// store. Replacing a direct-mapped entry keeps its bit set.
#[derive(Debug, Default)]
struct Occupied(Cell<u64>);

impl Occupied {
    const GROUP: usize = 16;

    fn insert(&self, index: usize) {
        self.0.set(self.0.get() | (1 << (index / Self::GROUP)));
    }

    fn groups<'a, T>(&self, slots: &'a [T; 64 * Self::GROUP]) -> impl Iterator<Item = &'a T> {
        let mut bits = self.0.get();
        std::iter::from_fn(move || {
            if bits == 0 {
                return None;
            }
            let start = bits.trailing_zeros() as usize * Self::GROUP;
            bits &= bits - 1;
            Some(&slots[start..start + Self::GROUP])
        })
        .flatten()
    }
}

/// Boxed Number strings. Generated code reads only the two array prefixes.
#[repr(C)]
#[derive(Debug)]
pub struct NumberStrings {
    /// The decimal string of each small integer, or `undefined`.
    small: [RootCell<Value>; NUMBER_STRINGS_SMALL],
    /// Other Numbers' strings, by [`number_string_index`] of their bits.
    entries: [NumberStringEntry; NUMBER_STRINGS_ENTRIES],
    used_small: Occupied,
    used_entries: Occupied,
}

const _: () = assert!(std::mem::size_of::<NumberStringEntry>() == 1 << NUMBER_STRING_ENTRY_SHIFT);
const _: () = assert!(std::mem::offset_of!(NumberStrings, small) == 0);

impl NumberStrings {
    /// Empty tables.
    #[must_use]
    pub(crate) fn empty() -> Box<Self> {
        Box::new(Self {
            small: [const { RootCell::new(Value::undefined()) }; NUMBER_STRINGS_SMALL],
            entries: [const {
                NumberStringEntry {
                    bits: Cell::new(0),
                    string: RootCell::new(Value::undefined()),
                }
            }; NUMBER_STRINGS_ENTRIES],
            used_small: Occupied::default(),
            used_entries: Occupied::default(),
        })
    }

    pub(crate) fn small(&self, index: usize) -> Value {
        self.small[index].get()
    }

    pub(crate) fn put_small(&self, index: usize, string: crate::JsString) {
        self.small[index].set(Value::string(string));
        self.used_small.insert(index);
    }

    pub(crate) fn lookup(&self, bits: u64) -> Value {
        let entry = &self.entries[number_string_index(bits)];
        if entry.bits.get() == bits {
            entry.string.get()
        } else {
            Value::undefined()
        }
    }

    pub(crate) fn put(&self, bits: u64, string: crate::JsString) {
        let index = number_string_index(bits);
        let entry = &self.entries[index];
        entry.bits.set(bits);
        entry.string.set(Value::string(string));
        self.used_entries.insert(index);
    }

    pub(crate) fn strings(&self) -> impl Iterator<Item = &RootCell<Value>> {
        self.used_small
            .groups(&self.small)
            .chain(
                self.used_entries
                    .groups(&self.entries)
                    .map(|entry| &entry.string),
            )
            .filter(|value| !value.get().is_undefined())
    }
}

/// Host-only text stays separate so a join can borrow the heap throughout
/// a dense run. Common literal conversions need no allocation.
#[derive(Default)]
pub(crate) struct DecimalCache(Option<Box<[DecimalText; 1 << DECIMAL_TEXT_BITS]>>);

impl DecimalCache {
    /// Canonical ASCII for a Number, usable in a pure text-building loop.
    #[inline]
    pub(crate) fn decimal_text(&mut self, number: f64) -> &[u8] {
        if number == 0.0 {
            return b"0";
        }
        if number == 1.0 {
            return b"1";
        }
        if number == -1.0 {
            return b"-1";
        }
        let bits = number.to_bits();
        let folded = (bits ^ (bits >> 32)) as u32;
        let index = (folded.wrapping_mul(0x85eb_ca6b) >> (32 - DECIMAL_TEXT_BITS)) as usize;
        let cache = self
            .0
            .get_or_insert_with(|| Box::new([DecimalText::EMPTY; 1 << DECIMAL_TEXT_BITS]));
        let entry = &mut cache[index];
        // Zero uses the static path above, so the empty key never hits here.
        if entry.bits != bits {
            entry.bits = bits;
            entry.len = f64_to_ecma_string_buf(number, &mut entry.bytes) as u8;
        }
        &entry.bytes[..usize::from(entry.len)]
    }
}

/// The entry index of a Number with `bits`.
#[must_use]
pub const fn number_string_index(bits: u64) -> usize {
    ((bits ^ (bits >> 32)) as usize) & (NUMBER_STRINGS_ENTRIES - 1)
}
