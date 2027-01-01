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
//! - [`NameIndex`] — spellings and their lookup table, frozen together on capture.
//! - [`NameInterner`] — an optional shared prefix and isolate-local additions.
//! - [`PropertyAtom`] — compact identity for one property name.
//! - [`AtomizedPropertyKey`] — borrowed runtime view: atom id plus text.
//! - [`AtomSpellings`] — immutable decoded constants shared by linked code.
//! - [`AtomTable`] — isolate-local IDs indexed by the same constant slots.
//!
//! # Invariants
//! - Atom ids are global within one isolate: two chunks that spell the same
//!   property name resolve to the same id, and different names never share one.
//! - The interner is append-only and never evicts. Ids are permanent for the
//!   isolate's life, which is what lets shapes and caches store bare ids.
//! - The interner is keyed by a hash of UTF-16 code units, so a runtime
//!   string's atom is found from its Latin-1 or wide units in place. Its one
//!   writer is the isolate's heap ([`crate::isolate_names`]). Restores share
//!   immutable names and hashes. No lock guards a lookup or insertion.
//! - Each interned spelling has one backing allocation shared by the name-to-id
//!   map and the id-to-name table.
//! - A chunk's atom table starts unresolved and is resolved by the interpreter
//!   that links or adopts it. Resolution is idempotent, so a code space adopted
//!   by a different interpreter re-keys to that interpreter's interner instead
//!   of carrying foreign ids into its shapes.
//! - Each shared slot stores the end of its spelling in the chunk’s single UTF-8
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

use crate::executable::allocation::{array_bytes, try_string_buffer, try_vec};
use otter_bytecode::Constant;
use otter_resource::{ResourceAccount, ResourceClass, ResourceError, ResourceLease};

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

    /// Whether the isolate's name table owns this atom's spelling.
    pub(crate) const fn is_string(self) -> bool {
        self.0 < SYMBOL_ATOM_BASE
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
    /// Frozen at capture. Contains no heap handles or symbol state.
    prefix: Option<Arc<NameIndex>>,
    /// Local indices start at zero. Their global ids follow the prefix.
    local: NameIndex,
    /// Id → content hash, so growing the table rehashes no spelling.
    hashes: Vec<u64>,
    /// Symbol atoms minted so far; the next is `SYMBOL_ATOM_BASE` plus this.
    /// A symbol keeps its atom in its own body.
    symbols: u32,
}

/// One flat spelling index. Each table entry indexes this index's own names.
#[derive(Debug, Default, Clone)]
pub(crate) struct NameIndex {
    table: hashbrown::HashTable<u32>,
    names: Vec<Arc<str>>,
}

impl NameIndex {
    /// Build once when decoding a startup image or flattening a recapture.
    pub(crate) fn from_names(names: Vec<Arc<str>>) -> Self {
        let mut table = hashbrown::HashTable::with_capacity(names.len());
        for (i, name) in names.iter().enumerate() {
            table.insert_unique(NameInterner::hash_str(name), i as u32, |&id| {
                NameInterner::hash_str(&names[id as usize])
            });
        }
        Self { table, names }
    }

    pub(crate) fn names(&self) -> &[Arc<str>] {
        &self.names
    }

    fn find(&self, hash: u64, matches: impl Fn(&str) -> bool) -> Option<u32> {
        self.table
            .find(hash, |&id| matches(&self.names[id as usize]))
            .copied()
    }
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
#[inline]
fn hash_step(hash: u64, unit: u16) -> u64 {
    (hash.rotate_left(5) ^ u64::from(unit)).wrapping_mul(NAME_HASH_MULTIPLIER)
}

fn hash_units(units: impl Iterator<Item = u16>) -> u64 {
    let mut hash = NAME_HASH_SEED;
    for unit in units {
        hash = hash_step(hash, unit);
    }
    hash
}

impl NameUnits<'_> {
    pub(crate) fn hash(self) -> u64 {
        match self {
            Self::Latin1(bytes) => hash_units(bytes.iter().map(|&byte| u16::from(byte))),
            Self::Utf16(units) => hash_units(units.iter().copied()),
        }
    }

    /// `true` when `spelling` stands for exactly these code units: an
    /// unpaired surrogate matches its escape (see [`otter_bytecode::wtf16`]).
    fn spells(self, spelling: &str) -> bool {
        match self {
            Self::Latin1(bytes) if spelling.is_ascii() => spelling.as_bytes() == bytes,
            Self::Latin1(bytes) => {
                otter_bytecode::wtf16::units(spelling).eq(bytes.iter().map(|&byte| u16::from(byte)))
            }
            Self::Utf16(units) => otter_bytecode::wtf16::units(spelling).eq(units.iter().copied()),
        }
    }
}

impl NameInterner {
    /// Hash of the code units spelling `name` stands for, so a string's
    /// own units find an escaped spelling.
    fn hash_str(name: &str) -> u64 {
        // Check ASCII during the hash pass. Escapes can affect the interpretation
        // of earlier bytes, so decode the whole spelling on a non-ASCII byte.
        let mut hash = NAME_HASH_SEED;
        for byte in name.bytes() {
            if !byte.is_ascii() {
                return hash_units(otter_bytecode::wtf16::units(name));
            }
            hash = hash_step(hash, u16::from(byte));
        }
        hash
    }

    /// Return `name`'s isolate-global atom id, minting one on first sight.
    #[must_use]
    pub(crate) fn intern(&mut self, name: &str) -> AtomId {
        let hash = Self::hash_str(name);
        let existing = self.find(hash, |candidate| candidate == name);
        if existing != AtomId::NONE {
            return existing;
        }
        let id = self.len();
        assert!(
            id < SYMBOL_ATOM_BASE as usize,
            "isolate exhausted the atom id range"
        );
        let local = self.local.names.len() as u32;
        self.local.names.push(Arc::from(name));
        self.hashes.push(hash);
        let hashes = &self.hashes;
        self.local
            .table
            .insert_unique(hash, local, |&i| hashes[i as usize]);
        AtomId(id as u32)
    }

    fn find(&self, hash: u64, matches: impl Fn(&str) -> bool) -> AtomId {
        let base = if let Some(prefix) = &self.prefix {
            if let Some(id) = prefix.find(hash, &matches) {
                return AtomId(id);
            }
            prefix.names.len() as u32
        } else {
            0
        };
        self.local
            .find(hash, matches)
            .map_or(AtomId::NONE, |id| AtomId(base + id))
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

    /// Keep recaptures flat: a lookup never walks a chain of ancestors.
    pub(crate) fn snapshot(&self) -> Arc<NameIndex> {
        let Some(prefix) = &self.prefix else {
            return Arc::new(self.local.clone());
        };
        if self.local.names.is_empty() {
            return Arc::clone(prefix);
        }
        let names = prefix
            .names
            .iter()
            .chain(&self.local.names)
            .cloned()
            .collect();
        Arc::new(NameIndex::from_names(names))
    }

    pub(crate) fn from_snapshot(prefix: &Arc<NameIndex>, symbols: u32) -> Self {
        Self {
            prefix: Some(Arc::clone(prefix)),
            symbols,
            ..Self::default()
        }
    }

    /// The spelling `atom` was minted for.
    #[must_use]
    pub(crate) fn spelling(&self, atom: AtomId) -> Option<&Arc<str>> {
        let mut index = atom.raw() as usize;
        if let Some(prefix) = &self.prefix {
            if let Some(name) = prefix.names.get(index) {
                return Some(name);
            }
            index -= prefix.names.len();
        }
        self.local.names.get(index)
    }

    /// `name`'s atom id when some shape, chunk or cache has interned it, or
    /// [`AtomId::NONE`] for a spelling never interned. Nothing is minted:
    /// every shape and dictionary key is interned when it is added, so a
    /// never-interned spelling names no own string-keyed property.
    #[must_use]
    pub(crate) fn lookup(&self, name: &str) -> AtomId {
        self.find(Self::hash_str(name), |candidate| candidate == name)
    }

    /// [`Self::lookup`] of a string's code units, read in place.
    #[must_use]
    pub(crate) fn lookup_units(&self, units: NameUnits<'_>) -> AtomId {
        self.find(units.hash(), |candidate| units.spells(candidate))
    }

    pub(crate) fn len(&self) -> usize {
        self.prefix.as_ref().map_or(0, |prefix| prefix.names.len()) + self.local.names.len()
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

/// The low bit distinguishes an empty string from a non-string constant.
/// A String's byte length cannot exceed isize::MAX, leaving one bit free.
#[derive(Debug)]
struct AtomSlot(usize);

impl AtomSlot {
    fn end(&self) -> usize {
        self.0 >> 1
    }

    fn is_string(&self) -> bool {
        self.0 & 1 != 0
    }
}

/// Shared constant text and endpoints. No isolate IDs or GC handles live here.
#[derive(Debug)]
pub(crate) struct AtomSpellings {
    slots: Box<[AtomSlot]>,
    text: String,
    lease: ResourceLease,
}

impl AtomSpellings {
    pub(crate) fn new(
        constants: &[Constant],
        account: &ResourceAccount,
    ) -> Result<Arc<Self>, ResourceError> {
        let text_bytes = constants.iter().fold(0usize, |total, constant| {
            total.saturating_add(match constant {
                Constant::String { utf16 } => otter_bytecode::wtf16::encoded_len(utf16),
                _ => 0,
            })
        });
        let fixed =
            (size_of::<Self>() as u64).saturating_add(array_bytes::<AtomSlot>(constants.len()));
        let mut lease = account.reserve_exact(
            ResourceClass::SourceModuleBytes,
            fixed.saturating_add(text_bytes as u64),
        )?;
        let mut slots = try_vec(constants.len(), &mut lease)?;
        let mut text = try_string_buffer(text_bytes, &mut lease)?;
        for constant in constants {
            let is_string = if let Constant::String { utf16 } = constant {
                text.extend(otter_bytecode::wtf16::escaped_chars(utf16));
                true
            } else {
                false
            };
            slots.push(AtomSlot((text.len() << 1) | usize::from(is_string)));
        }
        debug_assert_eq!(text.len(), text_bytes);
        let slots = slots.into_boxed_slice();
        lease.resize(fixed.saturating_add(text.capacity() as u64))?;
        Ok(Arc::new(Self { slots, text, lease }))
    }

    pub(crate) fn retained_bytes(&self) -> u64 {
        self.lease.amount()
    }

    fn spelling(&self, index: usize) -> Option<&str> {
        let slot = self.slots.get(index)?;
        if !slot.is_string() {
            return None;
        }
        let start = self.slots[..index].last().map_or(0, AtomSlot::end);
        Some(&self.text[start..slot.end()])
    }
}

/// IDs are private to the adopting isolate, even when the text is shared.
#[derive(Debug)]
pub(crate) struct AtomTable {
    spellings: Arc<AtomSpellings>,
    ids: Box<[AtomicU32]>,
}

impl AtomTable {
    pub(crate) fn local_bytes(spellings: &AtomSpellings) -> u64 {
        (size_of::<Self>() as u64).saturating_add(array_bytes::<AtomicU32>(spellings.slots.len()))
    }

    pub(crate) fn new(
        spellings: &Arc<AtomSpellings>,
        captured: Option<&[u32]>,
        lease: &mut ResourceLease,
    ) -> Result<Self, ResourceError> {
        let count = spellings.slots.len();
        let mut ids = try_vec(count, lease)?;
        if let Some(captured) = captured {
            assert_eq!(captured.len(), count, "snapshot constant slot count");
            ids.extend(captured.iter().copied().map(AtomicU32::new));
        } else {
            ids.resize_with(count, || AtomicU32::new(AtomId::UNRESOLVED));
        }
        Ok(Self {
            spellings: Arc::clone(spellings),
            ids: ids.into_boxed_slice(),
        })
    }

    pub(crate) fn ids(&self) -> impl ExactSizeIterator<Item = u32> + '_ {
        self.ids.iter().map(|id| id.load(Ordering::Relaxed))
    }

    /// A snapshot normally has the same name index. Check the spelling
    /// before reusing an ID, since code can also enter another interner.
    pub(crate) fn resolve(&self, names: &mut NameInterner) {
        let mut start = 0;
        for (slot, id) in self.spellings.slots.iter().zip(&self.ids) {
            let end = slot.end();
            if slot.is_string() {
                let text = &self.spellings.text[start..end];
                let old = AtomId(id.load(Ordering::Relaxed));
                if old == AtomId::NONE || names.spelling(old).map(AsRef::as_ref) != Some(text) {
                    id.store(names.intern(text).raw(), Ordering::Relaxed);
                }
            }
            start = end;
        }
    }

    #[must_use]
    pub(crate) fn string_constant_str(&self, idx: u32) -> Option<&str> {
        self.spellings.spelling(idx as usize)
    }

    #[must_use]
    pub(crate) fn property_atom(&self, idx: u32) -> Option<AtomizedPropertyKey<'_>> {
        let index = idx as usize;
        let text = self.spellings.spelling(index)?;
        let id = self.ids[index].load(Ordering::Relaxed);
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
        let account = ResourceAccount::default();
        let spellings = AtomSpellings::new(constants, &account).unwrap();
        let mut lease = account
            .reserve_exact(
                ResourceClass::SourceModuleBytes,
                AtomTable::local_bytes(&spellings),
            )
            .unwrap();
        AtomTable::new(&spellings, None, &mut lease).unwrap()
    }

    static_assertions::assert_impl_all!(NameInterner: Send, Sync);

    fn utf16(s: &str) -> smallvec::SmallVec<[u16; 16]> {
        s.encode_utf16().collect()
    }

    #[test]
    fn snapshot_names_have_one_shared_index_and_independent_suffixes() {
        let mut donor = NameInterner::default();
        let latin = donor.intern("café");
        let wide = donor.intern("鍵");
        let _ = donor.mint_symbol();
        let frozen = donor.snapshot();
        let mut a = NameInterner::from_snapshot(&frozen, donor.symbol_atom_count());
        let mut b = NameInterner::from_snapshot(&frozen, donor.symbol_atom_count());
        let _ = donor.intern("later");
        drop(donor);
        assert!(Arc::ptr_eq(&a.snapshot(), &frozen));
        assert_eq!(a.lookup("later"), AtomId::NONE);
        assert_eq!(a.lookup_units(NameUnits::Latin1(b"caf\xe9")), latin);
        assert_eq!(b.lookup_units(NameUnits::Utf16(&utf16("鍵"))), wide);
        assert_eq!(a.intern("鍵"), wide);
        assert!(a.local.names.is_empty());
        let first = a.intern("left");
        assert_eq!(first, b.intern("right"));
        assert_eq!(b.lookup("left"), AtomId::NONE);
        assert_eq!(a.lookup("right"), AtomId::NONE);
        assert_eq!(a.mint_symbol(), b.mint_symbol());
        for id in 0..512 {
            let _ = a.intern(&format!("追加{id}"));
        }
        assert!(Arc::ptr_eq(b.prefix.as_ref().unwrap(), &frozen));
        let next = a.snapshot();
        let restored = NameInterner::from_snapshot(&next, a.symbol_atom_count());
        for (i, name) in next.names().iter().enumerate() {
            let id = AtomId(i as u32);
            assert_eq!(a.spelling(id), Some(name));
            assert_eq!(restored.lookup(name), id);
            assert_eq!(a.lookup_units(NameUnits::Utf16(&utf16(name))), id);
        }
        assert!(restored.spelling(AtomId::NONE).is_none());
        assert_eq!(restored.lookup("left"), first);
        assert!(Arc::ptr_eq(&next, &restored.snapshot()));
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
    fn shared_endpoints_preserve_empty_names_and_wtf16_boundaries() {
        let constants = [
            Constant::String {
                utf16: Default::default(),
            },
            Constant::StringLiteral {
                utf16: utf16("value only"),
            },
            Constant::String {
                utf16: vec![0xd800].into(),
            },
            Constant::Number { bits: 0 },
            Constant::String {
                utf16: Default::default(),
            },
            Constant::String {
                utf16: utf16("東京🦦"),
            },
        ];
        let table = atom_table(&constants);
        let mut names = NameInterner::default();
        table.resolve(&mut names);
        assert_eq!(table.string_constant_str(0), Some(""));
        assert_eq!(table.string_constant_str(1), None);
        assert_eq!(
            otter_bytecode::wtf16::units(table.string_constant_str(2).unwrap()).collect::<Vec<_>>(),
            [0xd800]
        );
        assert_eq!(table.string_constant_str(3), None);
        assert_eq!(table.string_constant_str(4), Some(""));
        assert_eq!(table.string_constant_str(5), Some("東京🦦"));
        assert_eq!(table.string_constant_str(6), None);
        assert_eq!(
            table.property_atom(0).unwrap().atom(),
            table.property_atom(4).unwrap().atom()
        );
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
