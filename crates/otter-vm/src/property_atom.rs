//! Isolate-global property-name atoms for executable VM code.
//!
//! A property name has exactly one identity per isolate: the index it was
//! assigned by that isolate's [`NameInterner`]. That turns every name
//! comparison on a hot path — shape-chain walks, IC guards, transition
//! replay — into a `u32` compare instead of a string content compare.
//!
//! The bytecode constant pool remains the public/debug source of truth. Each
//! linked chunk carries an [`AtomTable`] that maps its name constant indexes
//! to the owning isolate's global atom ids, resolved once when the chunk is
//! linked into an interpreter. A value-only string keeps its original WTF-16
//! payload and acquires an atom only when runtime key operations need one.
//!
//! # Contents
//! - [`AtomId`] — isolate-global property-key id: a string spelling's, or
//!   from [`SYMBOL_ATOM_BASE`] on, a symbol's.
//! - [`NameInterner`] — append-only name → id map owned by one isolate.
//! - [`PropertyAtom`] — compact identity for one property name.
//! - [`AtomizedPropertyKey`] — borrowed runtime view: atom id plus text.
//! - [`AtomTableLayout`] and [`AtomTable`] — admitted spelling geometry and
//!   frozen execution table for decoded strings and named-property atoms.
//!
//! # Invariants
//! - Atom ids are global within one isolate: two chunks that spell the same
//!   property name resolve to the same id, and different names never share one.
//! - The interner is append-only and never evicts. Ids are permanent for the
//!   isolate's life, which is what lets shapes and caches store bare ids.
//! - The interner is keyed by a hash of UTF-16 code units, so a runtime
//!   string's atom is found from its Latin-1 or wide units in place. Its one
//!   owner is the isolate's heap ([`crate::isolate_names`]); no lock guards
//!   it.
//! - Each interned spelling has one backing allocation shared by the name-to-id
//!   map and the id-to-name table.
//! - A chunk's atom table starts unresolved and is resolved by the interpreter
//!   that links or adopts it. Resolution is idempotent, so a code space adopted
//!   by a different interpreter re-keys to that interpreter's interner instead
//!   of carrying foreign ids into its shapes.
//! - Each slot stores the end of its spelling in the chunk’s single UTF-8
//!   buffer. Slot order is constant order, including non-string constants.
//!   Every endpoint is a character boundary.
//! - A symbol mints its atom the first time it keys a hidden-class slot and
//!   keeps it in its body; symbol atoms have no spelling.
//! - Decoded atom arrays and spellings are prepared fallibly after the owning
//!   payload admits their physical geometry; allocator refusal publishes no IDs.
//!
//! # See also
//! - [`crate::execution_context`]
//! - [`crate::property_dispatch`]

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use otter_bytecode::Constant;

/// Isolate-global atom id for a string property key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(transparent)]
pub(crate) struct AtomId(u32);

impl AtomId {
    /// Reserved id an unresolved atom-table slot holds. Never handed out by
    /// [`NameInterner::intern`].
    const UNRESOLVED: u32 = u32::MAX;

    /// The atom of a shape node that adds no key — the hidden-class root.
    /// Shares the reserved id, so it equals no interned name and a chain walk
    /// needs no separate root test.
    pub(crate) const NONE: Self = Self(Self::UNRESOLVED);

    /// Wrap a global id minted by an isolate's [`NameInterner`].
    #[must_use]
    pub(crate) const fn from_global(id: u32) -> Self {
        Self(id)
    }

    /// Raw global id, for keying isolate-owned side tables.
    #[must_use]
    pub(crate) const fn raw(self) -> u32 {
        self.0
    }
}

/// First id of the symbol atoms: a symbol used as a property key gets the
/// next id of this range, which no string spelling ever reaches.
pub(crate) const SYMBOL_ATOM_BASE: u32 = 1 << 31;

/// Append-only property-name interner owned by one isolate.
///
/// Interning happens off the hot path: at chunk link time for bytecode string
/// constants, and on a first-ever shape transition for a runtime-built name.
/// Every hot comparison then reads a pre-resolved [`AtomId`].
///
/// The table is keyed by a hash of the UTF-16 code units, so a runtime
/// string looks its atom up from its own Latin-1 or wide units with no
/// decoded copy. The isolate's single mutator owns it through its heap
/// ([`crate::isolate_names::IsolateNames`]): no lock guards any read or mint.
#[derive(Debug, Default)]
pub(crate) struct NameInterner {
    /// Atom ids by content hash; equality reads the id's spelling.
    table: hashbrown::HashTable<u32>,
    /// Id → spelling. Append-only: index equals the atom's id.
    names: Vec<Arc<str>>,
    /// Id → content hash, so growing the table rehashes no spelling.
    hashes: Vec<u64>,
    /// Symbol atoms minted so far; the next is `SYMBOL_ATOM_BASE` plus this.
    /// A symbol keeps its atom in its own body.
    symbols: u32,
}

/// One code-unit view of a candidate spelling.
#[derive(Clone, Copy)]
pub(crate) enum NameUnits<'a> {
    Latin1(&'a [u8]),
    Utf16(&'a [u16]),
}

const NAME_HASH_SEED: u64 = 0x9e37_79b9_7f4a_7c15;
const NAME_HASH_MULTIPLIER: u64 = 0x51_7c_c1_b7_27_22_0a_95;

/// Hash of a sequence of UTF-16 code units: equal for every representation
/// of the same content.
fn hash_units(units: impl Iterator<Item = u16>) -> u64 {
    let mut hash = NAME_HASH_SEED;
    for unit in units {
        hash = (hash.rotate_left(5) ^ u64::from(unit)).wrapping_mul(NAME_HASH_MULTIPLIER);
    }
    hash
}

/// The interner's hash of the code units `name` stands for: what a string of
/// that content hashes to through [`NameUnits`].
#[must_use]
pub(crate) fn spelling_hash(name: &str) -> u64 {
    NameInterner::hash_str(name)
}

impl NameUnits<'_> {
    pub(crate) fn hash(self) -> u64 {
        match self {
            Self::Latin1(bytes) => hash_units(bytes.iter().map(|&byte| u16::from(byte))),
            Self::Utf16(units) => hash_units(units.iter().copied()),
        }
    }

    /// `true` when `spelling` stands for exactly these code units: an
    /// unpaired surrogate matches its escape (see [`crate::wtf16_escape`]).
    fn spells(self, spelling: &str) -> bool {
        match self {
            Self::Latin1(bytes) if spelling.is_ascii() => spelling.as_bytes() == bytes,
            Self::Latin1(bytes) => {
                crate::wtf16_escape::units(spelling).eq(bytes.iter().map(|&byte| u16::from(byte)))
            }
            Self::Utf16(units) => crate::wtf16_escape::units(spelling).eq(units.iter().copied()),
        }
    }
}

impl NameInterner {
    /// Hash of the code units spelling `name` stands for, so a string's
    /// own units find an escaped spelling.
    fn hash_str(name: &str) -> u64 {
        if name.is_ascii() {
            NameUnits::Latin1(name.as_bytes()).hash()
        } else {
            hash_units(crate::wtf16_escape::units(name))
        }
    }

    /// Return `name`'s isolate-global atom id, minting one on first sight.
    #[must_use]
    pub(crate) fn intern(&mut self, name: &str) -> AtomId {
        let hash = Self::hash_str(name);
        let names = &self.names;
        if let Some(&id) = self.table.find(hash, |&id| *names[id as usize] == *name) {
            return AtomId(id);
        }
        let id = u32::try_from(self.names.len()).expect("isolate exhausted the atom id range");
        assert_ne!(
            id,
            AtomId::UNRESOLVED,
            "isolate exhausted the atom id range"
        );
        self.names.push(Arc::from(name));
        self.hashes.push(hash);
        let hashes = &self.hashes;
        self.table
            .insert_unique(hash, id, |&id| hashes[id as usize]);
        AtomId(id)
    }

    /// A fresh symbol atom.
    #[must_use]
    pub(crate) fn mint_symbol(&mut self) -> AtomId {
        let id = SYMBOL_ATOM_BASE + self.symbols;
        assert!(
            id < AtomId::UNRESOLVED,
            "isolate exhausted the symbol atom range"
        );
        self.symbols += 1;
        AtomId(id)
    }

    /// How many symbol atoms were minted, for an image to replay.
    #[must_use]
    pub(crate) fn symbol_atom_count(&self) -> u32 {
        self.symbols
    }

    /// Rebuild the lookup index for the snapshot's unique spellings. Their
    /// position already is their atom id; each isolate owns its mutable index.
    pub(crate) fn from_snapshot(names: &[Arc<str>], symbols: u32) -> Self {
        let hashes: Vec<_> = names.iter().map(|name| Self::hash_str(name)).collect();
        let mut table = hashbrown::HashTable::with_capacity(names.len());
        for (id, &hash) in hashes.iter().enumerate() {
            table.insert_unique(hash, id as u32, |&id| hashes[id as usize]);
        }
        Self {
            table,
            names: names.to_vec(),
            hashes,
            symbols,
        }
    }

    /// The spelling `atom` was minted for.
    #[must_use]
    pub(crate) fn spelling(&self, atom: AtomId) -> Option<&Arc<str>> {
        self.names.get(atom.raw() as usize)
    }

    /// `name`'s atom id when some shape, chunk or cache has interned it, or
    /// [`AtomId::NONE`] for a spelling never interned. Nothing is minted:
    /// every shape and dictionary key is interned when it is added, so a
    /// never-interned spelling names no own string-keyed property.
    #[must_use]
    pub(crate) fn lookup(&self, name: &str) -> AtomId {
        let names = &self.names;
        self.table
            .find(Self::hash_str(name), |&id| *names[id as usize] == *name)
            .map_or(AtomId::NONE, |&id| AtomId(id))
    }

    /// [`Self::lookup`] of a string's code units, read in place.
    #[must_use]
    pub(crate) fn lookup_units(&self, units: NameUnits<'_>) -> AtomId {
        let names = &self.names;
        self.table
            .find(units.hash(), |&id| units.spells(&names[id as usize]))
            .map_or(AtomId::NONE, |&id| AtomId(id))
    }

    /// Immutable spelling owners, in permanent atom-id order.
    pub(crate) fn names(&self) -> &[Arc<str>] {
        &self.names
    }

    /// Number of distinct property names this isolate has interned.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn len(&self) -> usize {
        self.names.len()
    }
}

/// Compact identity for one property name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct PropertyAtom {
    id: AtomId,
}

impl PropertyAtom {
    /// Create an atom identity.
    #[must_use]
    pub(crate) const fn new(id: AtomId) -> Self {
        Self { id }
    }

    /// Isolate-global id.
    #[must_use]
    pub(crate) const fn id(self) -> AtomId {
        self.id
    }
}

/// Borrowed view of an atomized property key for one dispatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AtomizedPropertyKey<'a> {
    atom: PropertyAtom,
    text: &'a str,
    /// The symbol a symbol atom names; null for a string key.
    symbol: crate::symbol::SymbolHandle,
}

impl<'a> From<&'a str> for AtomizedPropertyKey<'a> {
    fn from(name: &'a str) -> Self {
        Self::new(PropertyAtom::new(AtomId::NONE), name)
    }
}

impl<'a> AtomizedPropertyKey<'a> {
    /// Create a borrowed atomized key view.
    #[must_use]
    pub(crate) const fn new(atom: PropertyAtom, text: &'a str) -> Self {
        Self {
            atom,
            text,
            symbol: crate::symbol::SymbolHandle::null(),
        }
    }

    /// A symbol key by the atom its hidden-class slots use. It has no
    /// spelling: dictionary storage never holds it under a name.
    #[must_use]
    pub(crate) const fn symbol(atom: AtomId, symbol: crate::symbol::SymbolHandle) -> Self {
        Self {
            atom: PropertyAtom::new(atom),
            text: "",
            symbol,
        }
    }

    /// The symbol this key names, when it is a symbol key.
    #[must_use]
    pub(crate) fn symbol_handle(self) -> Option<crate::symbol::SymbolHandle> {
        (!self.symbol.is_null()).then_some(self.symbol)
    }

    /// Isolate-global atom identity.
    #[must_use]
    pub(crate) const fn atom(self) -> PropertyAtom {
        self.atom
    }

    /// String spelling used for dictionary-mode and non-atomized lookups;
    /// empty for a symbol key.
    #[must_use]
    pub(crate) const fn name(self) -> &'a str {
        self.text
    }
}

/// One constant-pool slot as dispatch reads it: the decoded spelling of a
/// string constant and its global atom id, side by side so resolving a named
/// property touches one entry rather than two parallel arrays.
#[derive(Debug)]
struct AtomSlot {
    /// End of this spelling in the blob, or the preceding end for a
    /// non-string constant. Empty strings still carry a string slot.
    end: usize,
    is_string: bool,
    id: AtomicU32,
}

/// Exact initial allocation requested before any spelling is decoded.
#[derive(Debug, Clone, Copy)]
pub(crate) struct AtomTableLayout {
    slots: usize,
    text_bytes: usize,
}

impl AtomTableLayout {
    pub(crate) fn for_constants(constants: &[Constant]) -> Self {
        let text_bytes = constants.iter().fold(0usize, |total, constant| {
            total.saturating_add(match constant {
                Constant::String { utf16 } => crate::wtf16_escape::encoded_len(utf16),
                _ => 0,
            })
        });
        Self {
            slots: constants.len(),
            text_bytes,
        }
    }

    pub(crate) fn bytes(self) -> u64 {
        crate::executable::allocation::array_bytes::<AtomSlot>(self.slots)
            .saturating_add(self.text_bytes as u64)
    }
}

/// Frozen string spellings and isolate-resolved names, in constant order.
#[derive(Debug)]
pub(crate) struct AtomTable {
    slots: Box<[AtomSlot]>,
    text: String,
}

impl AtomTable {
    /// Prepare the spelling buffer once; every slot borrows a range of it.
    pub(crate) fn from_constants(
        constants: &[Constant],
        layout: AtomTableLayout,
        lease: &mut otter_resource::ResourceLease,
    ) -> Result<Self, otter_resource::ResourceError> {
        use crate::executable::allocation::{try_string_buffer, try_vec};
        let mut slots = try_vec(layout.slots, lease)?;
        let mut text = try_string_buffer(layout.text_bytes, lease)?;
        for constant in constants {
            let is_string = if let Constant::String { utf16 } = constant {
                text.extend(crate::wtf16_escape::escaped_chars(utf16));
                true
            } else {
                false
            };
            slots.push(AtomSlot {
                end: text.len(),
                is_string,
                id: AtomicU32::new(AtomId::UNRESOLVED),
            });
        }
        debug_assert_eq!(text.len(), layout.text_bytes);
        Ok(Self {
            slots: slots.into_boxed_slice(),
            text,
        })
    }

    /// Heap bytes retained by the slot and spelling buffers.
    #[must_use]
    pub(crate) fn retained_bytes(&self) -> u64 {
        (std::mem::size_of_val(&*self.slots) as u64).saturating_add(self.text.capacity() as u64)
    }

    /// The atom id of every slot, in constant order.
    pub(crate) fn ids(&self) -> impl ExactSizeIterator<Item = u32> + '_ {
        self.slots
            .iter()
            .map(|slot| slot.id.load(Ordering::Relaxed))
    }

    /// Install the captured slot ids of a startup-image chunk. The restored
    /// isolate's name interner already uses the same spelling order.
    pub(crate) fn adopt_ids(&self, ids: &[u32]) {
        for (slot, &id) in self.slots.iter().zip(ids) {
            slot.id.store(id, Ordering::Relaxed);
        }
    }

    /// Resolve names in constant order against the linking or adopting
    /// isolate's interner.
    pub(crate) fn resolve(&self, names: &mut NameInterner) {
        let mut start = 0;
        for slot in &self.slots {
            if slot.is_string {
                let text = &self.text[start..slot.end];
                slot.id.store(names.intern(text).raw(), Ordering::Relaxed);
            }
            start = slot.end;
        }
    }

    fn spelling(&self, index: usize, slot: &AtomSlot) -> Option<&str> {
        if !slot.is_string {
            return None;
        }
        let start = self.slots[..index]
            .last()
            .map_or(0, |previous| previous.end);
        Some(&self.text[start..slot.end])
    }

    /// Borrow the spelling of a constant used as a name.
    #[must_use]
    pub(crate) fn string_constant_str(&self, idx: u32) -> Option<&str> {
        let index = idx as usize;
        self.spelling(index, self.slots.get(index)?)
    }

    /// Resolve a string constant as an atomized property key.
    #[must_use]
    pub(crate) fn property_atom(&self, idx: u32) -> Option<AtomizedPropertyKey<'_>> {
        let index = idx as usize;
        let slot = self.slots.get(index)?;
        let text = self.spelling(index, slot)?;
        let id = slot.id.load(Ordering::Relaxed);
        // Every named-property dispatch passes here, so the check that the
        // chunk was linked or adopted is a debug-build invariant. In release
        // an unresolved id simply matches no shape and no cache entry, which
        // degrades to the slow path rather than answering wrongly.
        debug_assert_ne!(
            id,
            AtomId::UNRESOLVED,
            "named-property dispatch reached an atom table no interpreter has linked or adopted",
        );
        Some(AtomizedPropertyKey::new(
            PropertyAtom::new(AtomId::from_global(id)),
            text,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn atom_table(constants: &[Constant]) -> AtomTable {
        let layout = AtomTableLayout::for_constants(constants);
        let mut lease = otter_resource::ResourceAccount::default()
            .reserve_exact(
                otter_resource::ResourceClass::SourceModuleBytes,
                layout.bytes(),
            )
            .expect("admit atom fixture metadata");
        AtomTable::from_constants(constants, layout, &mut lease).expect("prepare atom fixture")
    }

    static_assertions::assert_impl_all!(NameInterner: Send, Sync);

    fn utf16(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    #[test]
    fn builder_freezes_decoded_strings_and_atoms() {
        let constants = vec![
            Constant::Number {
                bits: 1.0f64.to_bits(),
            },
            Constant::String {
                utf16: utf16("name"),
            },
            Constant::String {
                utf16: utf16("other"),
            },
        ];

        let mut names = NameInterner::default();
        let table = atom_table(&constants);
        table.resolve(&mut names);

        assert_eq!(table.string_constant_str(0), None);
        assert_eq!(table.string_constant_str(1), Some("name"));
        assert_eq!(table.string_constant_str(2), Some("other"));

        let key = table.property_atom(1).expect("string atom");
        assert_eq!(key.name(), "name");
        assert_eq!(key.atom().id(), names.intern("name"));
        assert!(table.property_atom(0).is_none());
    }

    #[test]
    fn one_name_has_one_id_across_chunks() {
        let mut names = NameInterner::default();
        let first = atom_table(&[
            Constant::String { utf16: utf16("y") },
            Constant::String { utf16: utf16("x") },
        ]);
        let second = atom_table(&[Constant::String { utf16: utf16("x") }]);
        first.resolve(&mut names);
        second.resolve(&mut names);

        assert_eq!(
            first.property_atom(1).unwrap().atom().id(),
            second.property_atom(0).unwrap().atom().id(),
            "the same spelling in two chunks is one atom",
        );
        assert_ne!(
            first.property_atom(0).unwrap().atom().id(),
            first.property_atom(1).unwrap().atom().id(),
        );
        assert_eq!(names.len(), 2);
    }

    #[test]
    fn duplicate_constants_share_one_atom() {
        let mut names = NameInterner::default();
        let table = atom_table(&[
            Constant::String { utf16: utf16("x") },
            Constant::String { utf16: utf16("x") },
        ]);
        table.resolve(&mut names);

        assert_eq!(
            table.property_atom(0).unwrap().atom().id(),
            table.property_atom(1).unwrap().atom().id(),
        );
        assert_eq!(names.len(), 1);
    }

    #[test]
    fn resolution_rekeys_to_the_adopting_interner() {
        let table = atom_table(&[Constant::String { utf16: utf16("x") }]);
        let mut first = NameInterner::default();
        let mut second = NameInterner::default();
        // Give the second interner a different id for the same spelling.
        let _ = second.intern("unrelated");

        table.resolve(&mut first);
        let before = table.property_atom(0).unwrap().atom().id();
        table.resolve(&mut second);
        let after = table.property_atom(0).unwrap().atom().id();

        assert_eq!(before, first.intern("x"));
        assert_eq!(after, second.intern("x"));
        assert_ne!(before, after);
    }

    // The check is a debug-build invariant of the dispatch hot path.
    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "no interpreter has linked or adopted")]
    fn unresolved_table_refuses_to_hand_out_an_atom() {
        let table = atom_table(&[Constant::String { utf16: utf16("x") }]);
        let _ = table.property_atom(0);
    }

    #[test]
    fn interner_reverse_lookup_names_its_atoms() {
        let mut names = NameInterner::default();
        let atom = names.intern("length");
        assert_eq!(names.spelling(atom).map(|name| &**name), Some("length"));
        assert_eq!(names.spelling(AtomId::from_global(99)), None);
    }

    #[test]
    fn code_unit_lookup_matches_every_representation() {
        let mut names = NameInterner::default();
        let ascii = names.intern("length");
        let latin1 = names.intern("caf\u{e9}");
        let wide = names.intern("\u{3b1}\u{1f600}");
        assert_eq!(names.lookup_units(NameUnits::Latin1(b"length")), ascii);
        assert_eq!(
            names.lookup_units(NameUnits::Utf16(&utf16("length"))),
            ascii
        );
        assert_eq!(names.lookup_units(NameUnits::Latin1(b"caf\xe9")), latin1);
        assert_eq!(
            names.lookup_units(NameUnits::Utf16(&utf16("caf\u{e9}"))),
            latin1
        );
        assert_eq!(
            names.lookup_units(NameUnits::Utf16(&utf16("\u{3b1}\u{1f600}"))),
            wide
        );
        assert_eq!(names.lookup("\u{3b1}\u{1f600}"), wide);
        assert_eq!(
            names.lookup_units(NameUnits::Latin1(b"lengths")),
            AtomId::NONE
        );
        // A lone surrogate spells nothing a Rust string can.
        assert_eq!(
            names.lookup_units(NameUnits::Utf16(&[0xd83d])),
            AtomId::NONE
        );
        assert_eq!(names.len(), 3);
    }
}
