//! Insertion-ordered atom table for dictionary properties.
//!
//! # Contents
//! - [Keys] borrows bucket heads and live rows under one table pin.
//! - [DictKeysBody] publishes atom-to-slot mappings in its typed tail.
//! - [alloc_data_dictionary] builds fresh data properties with caller-owned pending roots.
//! - `table_for_install` prepares a replacement for conversion or growth.
//! - [DictKeysBody::remove] compacts live rows and rebuilds their bucket links in place.
//! - `DictionaryLayout` supplies the same physical layout to both native encoders.
//! - `dictionary_has_enumerable_string_keys` reads live string-slot attributes.
//!
//! # Invariants
//! - A string name is interned before publication. Its spelling stays owned by
//!   the isolate's name table and its permanent atom survives collections and
//!   startup-image restoration.
//! - The bucket heads and atom/chain pairs live in one pointer-free GC cell.
//!   Written entries are in insertion order and stay aligned with the object's
//!   slot bank and descriptors. Unwritten entries are never read.
//! - Heap images retain every bucket and the occupied row prefix.
//! - Growth reloads the rooted table after collecting admission and rehashes
//!   directly into the final allocation without copying any spelling.
//!
//! # See also
//! - `super::descriptor_install` owns slot and key publication.
//! - `crate::property_atom` owns spelling and atom identity.

#![forbid(unsafe_code)]

use crate::heap_read::{CurrentMutation as _, CurrentPayload as _, RootCurrent as _, table_units};
use otter_gc::BodyTracer;
use otter_gc::{Gc, GcHeap};

use crate::Value;
use crate::property_atom::AtomId;

use super::{ExoticSlots, JsObject, ObjectBody, SlotMeta, SlotMetaBody};

/// Whether a dictionary's live string slots contain an enumerable property.
/// String slots are a prefix, so this needs neither spellings nor key order.
pub(crate) fn dictionary_has_enumerable_string_keys(object: JsObject, heap: &GcHeap) -> bool {
    heap.read_payload(object, |body| {
        debug_assert!(body.is_dictionary());
        body.with_slots(|slots| slots.iter().any(|meta| meta.flags.enumerable()))
            .unwrap_or(false)
    })
}

/// Reserved [`otter_gc::SafeTraceable::TYPE_TAG`] for `DictKeysBody`.
pub const DICT_KEYS_BODY_TYPE_TAG: u8 = 0x3d;

pub(super) type DictKeysHandle = Gc<DictKeysBody>;

/// Native entry order is the next chain index followed by the atom.
type DictKeyEntry = [u32; 2];
const NEXT: usize = 0;
const ATOM: usize = 1;

/// The header followed by an equal number of bucket heads and key entries.
#[repr(C, align(8))]
pub(super) struct DictKeysBody {
    len: u32,
    bucket_mask: u32,
}

const DICT_CHAIN_END: u32 = u32::MAX;
const DICT_KEY_HASH_MULTIPLIER: u64 = 0x9e37_79b9_7f4a_7c15;

#[inline]
fn dict_key_hash(atom: AtomId) -> u32 {
    ((u64::from(atom.raw()).wrapping_mul(DICT_KEY_HASH_MULTIPLIER)) >> 32) as u32
}

/// The words generated code reads and writes a dictionary-mode object's own
/// data properties through: its sidecar's key table and slot metadata, and
/// the key table's hash. Offsets count from each cell's header. A dictionary
/// shape owns no field summaries, so a value write observes nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DictionaryLayout {
    /// The object body's compressed sidecar handle.
    pub exotic_byte: u32,
    /// The sidecar's compressed key table handle.
    pub keys_byte: u32,
    /// The sidecar's compressed slot metadata handle.
    pub metas_byte: u32,
    /// The key table's `u32` bucket mask.
    pub mask_byte: u32,
    /// The key table's first `u32` bucket head; the entry records follow
    /// the `mask + 1` buckets.
    pub buckets_byte: u32,
    /// `log2` of an atom/chain entry's size.
    pub entry_shift: u32,
    /// An entry's `u32` next index in its chain, `u32::MAX` at the end.
    pub entry_next_byte: u32,
    /// An entry's `u32` key atom.
    pub entry_atom_byte: u32,
    /// The metadata table's first record.
    pub metas_records_byte: u32,
    /// A metadata record's size.
    pub meta_bytes: u32,
    /// A metadata record's accessor flag byte.
    pub meta_accessor_byte: u32,
    /// A metadata record's [`PropertyFlags`] byte.
    pub meta_flags_byte: u32,
    /// A metadata record's byte that is nonzero while a compiled proof reads
    /// the slot's value.
    pub meta_watched_byte: u32,
    /// The bucket hash: the high word of the atom times this.
    pub hash_multiplier: u64,
}

impl DictionaryLayout {
    /// The VM's dictionary layout.
    #[must_use]
    pub const fn current() -> Self {
        let header = otter_gc::header::HEADER_SIZE as u32;
        assert!(std::mem::size_of::<DictKeyEntry>().is_power_of_two());
        Self {
            exotic_byte: header + std::mem::offset_of!(ObjectBody, exotic) as u32,
            keys_byte: header + std::mem::offset_of!(ExoticSlots, dictionary_keys) as u32,
            metas_byte: header + std::mem::offset_of!(ExoticSlots, slots) as u32,
            mask_byte: header + std::mem::offset_of!(DictKeysBody, bucket_mask) as u32,
            buckets_byte: header + std::mem::size_of::<DictKeysBody>() as u32,
            entry_shift: std::mem::size_of::<DictKeyEntry>().trailing_zeros(),
            entry_next_byte: (NEXT * std::mem::size_of::<u32>()) as u32,
            entry_atom_byte: (ATOM * std::mem::size_of::<u32>()) as u32,
            metas_records_byte: header + std::mem::size_of::<SlotMetaBody>() as u32,
            meta_bytes: std::mem::size_of::<SlotMeta>() as u32,
            meta_accessor_byte: std::mem::offset_of!(SlotMeta, is_accessor) as u32,
            meta_flags_byte: std::mem::offset_of!(SlotMeta, flags) as u32,
            meta_watched_byte: std::mem::offset_of!(SlotMeta, watched) as u32,
            hash_multiplier: DICT_KEY_HASH_MULTIPLIER,
        }
    }
}

/// Live rows only. The bucket slice carries the capacity and hence the mask.
#[derive(Clone, Copy)]
pub(super) struct Keys<'a> {
    buckets: &'a [u32],
    rows: &'a [DictKeyEntry],
}

impl<'a> Keys<'a> {
    #[inline]
    pub(super) fn new(body: &'a DictKeysBody, units: &'a [u32]) -> Self {
        let (buckets, rows) = units.split_at(body.capacity());
        Self {
            buckets,
            rows: &rows.as_chunks::<2>().0[..body.len()],
        }
    }

    pub(super) fn len(&self) -> usize {
        self.rows.len()
    }

    pub(super) fn capacity(&self) -> usize {
        self.buckets.len()
    }

    #[inline]
    pub(super) fn atom_at(&self, index: usize) -> AtomId {
        AtomId::from_global(self.rows[index][ATOM])
    }

    #[inline]
    pub(super) fn find(&self, atom: AtomId) -> Option<u32> {
        if atom == AtomId::NONE {
            return None;
        }
        let bucket = dict_key_hash(atom) as usize & (self.capacity() - 1);
        let mut current = self.buckets[bucket];
        while current != DICT_CHAIN_END {
            let row = self.rows[current as usize];
            if row[ATOM] == atom.raw() {
                return Some(current);
            }
            current = row[NEXT];
        }
        None
    }
}

#[inline]
fn insert(buckets: &mut [u32], row: &mut DictKeyEntry, index: u32, atom: AtomId) {
    debug_assert_ne!(atom, AtomId::NONE);
    let bucket = dict_key_hash(atom) as usize & (buckets.len() - 1);
    let head = &mut buckets[bucket];
    *row = [*head, atom.raw()];
    *head = index;
}

impl DictKeysBody {
    pub(super) fn len(&self) -> usize {
        self.len as usize
    }

    pub(super) fn capacity(&self) -> usize {
        self.bucket_mask as usize + 1
    }

    pub(super) fn unit_count(&self) -> usize {
        self.capacity() * 3
    }

    /// Append an atom into capacity reserved by `table_for_install`.
    #[inline]
    pub(super) fn push(&mut self, units: &mut [u32], atom: AtomId) {
        let (buckets, rows) = units[..self.unit_count()].split_at_mut(self.capacity());
        let row = &mut rows.as_chunks_mut::<2>().0[self.len()];
        insert(buckets, row, self.len, atom);
        self.len += 1;
    }

    /// The object owns this table exclusively. Shifting a row changes its
    /// index in every collision chain, so relink the surviving atoms in
    /// insertion order. Each source row is read before it can be overwritten.
    pub(super) fn remove(&mut self, units: &mut [u32], index: usize) {
        assert!(index < self.len());
        let (buckets, rows) = units[..self.unit_count()].split_at_mut(self.capacity());
        let rows = rows.as_chunks_mut::<2>().0;
        buckets.fill(DICT_CHAIN_END);
        self.len -= 1;
        for dst in 0..self.len() {
            let src = dst + usize::from(dst >= index);
            let atom = AtomId::from_global(rows[src][ATOM]);
            insert(buckets, &mut rows[dst], dst as u32, atom);
        }
    }

    pub(super) fn clear(&mut self, units: &mut [u32]) {
        units[..self.capacity()].fill(DICT_CHAIN_END);
        self.len = 0;
    }
}

impl otter_gc::SafeTraceable for DictKeysBody {
    otter_gc::image_scalars!(len, bucket_mask; |body, tail| {
        // Keep every bucket head but only the occupied (next, atom) rows.
        let live = body.capacity() + 2 * body.len();
        let words = &table_units(body, super::KEYS)[..live];
        let output = &mut tail.as_chunks_mut::<4>().0[..live];
        for (dst, word) in output.iter_mut().zip(words) {
            *dst = word.to_ne_bytes();
        }
    });
    const TYPE_TAG: u8 = DICT_KEYS_BODY_TYPE_TAG;

    fn trace_slots_safe(&mut self, _visitor: &mut BodyTracer<'_>) {}
}

/// Prepare a replacement containing `ordered` atoms and one spare entry, or
/// reserve room for one append to the receiver's existing dictionary.
pub(super) fn table_for_install(
    object: &mut JsObject,
    heap: &mut GcHeap,
    ordered: Option<&[AtomId]>,
    pending: &mut [Value],
) -> Result<Option<DictKeysHandle>, otter_gc::OutOfMemory> {
    reserve_keys(object, heap, ordered, 4, &mut super::pending_roots(pending))
}

/// Build an unpublished dictionary of ordinary writable, enumerable and
/// configurable data properties. Inputs stay in the caller's pending roots
/// until publication. Reload a value only after the final collecting reserve.
/// Duplicate keys overwrite their original slot without advancing the count.
pub(crate) fn alloc_data_dictionary<'a>(
    heap: &mut GcHeap,
    root: super::ShapeHandle,
    entries: impl ExactSizeIterator<Item = (&'a str, &'a crate::gc_trace::RootCell<Value>)>,
    pending: &mut otter_gc::heap::PendingRoots<'_>,
) -> Result<JsObject, otter_gc::OutOfMemory> {
    let shape = super::shape_body::dictionary_of(root);
    let mut object = super::alloc_object_with_roots(heap, shape, pending)?;
    if entries.len() == 0 {
        return Ok(object);
    }
    super::ensure_exotic_with_roots(&mut object, heap, pending)?;
    // Bound over-reservation for repeated keys. Wider objects grow only as
    // their distinct property count crosses each power of two.
    let mut capacity = 0;
    let mut len = 0;
    let initial = entries.len().clamp(4, 32).next_power_of_two();
    for (key, value) in entries {
        let atom = crate::isolate_names::names_mut(heap).intern(key);
        if len != 0
            && let Some(index) = heap.read_payload(object, |body| body.dictionary_index_get(atom))
        {
            super::write_layout_slot(&mut object, heap, index as usize, value.get());
            continue;
        }
        if len == capacity {
            capacity = initial.max(capacity * 2);
            super::reserve_slot_capacity_with_roots(&mut object, heap, capacity, pending)?;
            let keys = reserve_keys(&mut object, heap, None, capacity, pending)?
                .expect("fresh dictionary grows only at full capacity");
            let sidecar = heap.read_payload(object, |body| body.exotic.get());
            heap.store_field(sidecar, keys, |slots| &mut slots.dictionary_keys);
        }
        super::descriptor_install::append_reserved_dictionary_data(
            object,
            heap,
            len,
            atom,
            value.get(),
        );
        len += 1;
    }
    Ok(object)
}

fn reserve_keys(
    object: &mut JsObject,
    heap: &mut GcHeap,
    ordered: Option<&[AtomId]>,
    initial: usize,
    pending: &mut otter_gc::heap::PendingRoots<'_>,
) -> Result<Option<DictKeysHandle>, otter_gc::OutOfMemory> {
    let (capacity, len, previous) = if let Some(ordered) = ordered {
        (
            (ordered.len() + 1).next_power_of_two().max(4),
            ordered.len(),
            None,
        )
    } else {
        let sidecar = heap.read_payload(*object, |body| body.exotic.get());
        let current = (!sidecar.is_null())
            .then(|| heap.read_payload(sidecar, |slots| slots.dictionary_keys))
            .filter(|handle| !handle.is_null());
        if let Some(handle) = current {
            let (len, capacity) = heap.read_payload(handle, |body| (body.len(), body.capacity()));
            if len < capacity {
                return Ok(None);
            }
            (capacity * 2, len, Some(handle))
        } else {
            (initial, 0, None)
        }
    };
    let scope = otter_gc::HandleScope::new(heap.handle_stack());
    let source = previous.map(|handle| scope.local(handle, heap));
    let body = DictKeysBody {
        len: u32::try_from(len).expect("dictionary length exceeds u32"),
        bucket_mask: u32::try_from(capacity - 1).expect("dictionary bucket count exceeds u32"),
    };
    let count = body.unit_count();
    let table = super::with_rooted_receiver(object, heap, |heap, _| {
        heap.alloc_inline_units::<_, u32>(
            body,
            count,
            otter_gc::SitePlacement::Old,
            pending,
            |units, read| {
                let (buckets, rows) = units.split_at_mut(capacity);
                buckets.fill(DICT_CHAIN_END);
                let live = &mut rows.as_chunks_mut::<2>().0[..len];
                if let Some(ordered) = ordered {
                    for (index, (row, &atom)) in live.iter_mut().zip(ordered).enumerate() {
                        insert(buckets, row, index as u32, atom);
                    }
                } else if let Some(source) = source {
                    read.borrow_local(&source).read_resident(|resident| {
                        let previous = table_units(resident, super::KEYS);
                        let keys = Keys::new(resident, previous);
                        assert_eq!(keys.len(), len);
                        for (index, row) in live.iter_mut().enumerate() {
                            insert(buckets, row, index as u32, keys.atom_at(index));
                        }
                    });
                }
            },
        )
    })?;
    Ok(Some(table))
}

#[cfg(test)]
mod typed_tests;
