//! Insertion-ordered atom table for dictionary properties.
//!
//! # Contents
//! - `DictKeysBody` maps atoms to flat own-slot indices.
//! - `table_for_install` prepares a replacement for conversion, deletion or growth.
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
//! - Growth rereads the receiver after collecting allocation, then rehashes
//!   from the live old table into the new one without copying any spelling.
//!
//! # See also
//! - `super::descriptor_install` owns slot and key publication.
//! - `crate::property_atom` owns spelling and atom identity.

use otter_gc::heap::RootSlotVisitor;
use otter_gc::raw::{RawGc, SlotVisitor};
use otter_gc::{Gc, GcHeap};

use crate::Value;
use crate::property_atom::AtomId;

use super::{ExoticSlots, JsObject, ObjectBody, SlotMeta, SlotMetaBody};

/// Whether a dictionary's live string slots contain an enumerable property.
/// String slots are a prefix, so this needs neither spellings nor key order.
pub(crate) fn dictionary_has_enumerable_string_keys(object: JsObject, heap: &GcHeap) -> bool {
    heap.read_payload(object, |body| {
        debug_assert!(body.is_dictionary());
        (0..body.dict_key_count()).any(|index| body.slot_attrs(heap, index).0.enumerable())
    })
}

/// Reserved [`otter_gc::Traceable::TYPE_TAG`] for `DictKeysBody`.
pub const DICT_KEYS_BODY_TYPE_TAG: u8 = 0x3d;

pub(super) type DictKeysHandle = Gc<DictKeysBody>;

/// The property atom and next entry index in the bucket.
#[repr(C)]
#[derive(Clone, Copy)]
struct DictKeyEntry {
    next: u32,
    atom: u32,
}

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
            entry_next_byte: std::mem::offset_of!(DictKeyEntry, next) as u32,
            entry_atom_byte: std::mem::offset_of!(DictKeyEntry, atom) as u32,
            metas_records_byte: header + std::mem::size_of::<SlotMetaBody>() as u32,
            meta_bytes: std::mem::size_of::<SlotMeta>() as u32,
            meta_accessor_byte: std::mem::offset_of!(SlotMeta, is_accessor) as u32,
            meta_flags_byte: std::mem::offset_of!(SlotMeta, flags) as u32,
            meta_watched_byte: std::mem::offset_of!(SlotMeta, watched) as u32,
            hash_multiplier: DICT_KEY_HASH_MULTIPLIER,
        }
    }
}

impl DictKeysBody {
    pub(super) fn len(&self) -> usize {
        self.len as usize
    }

    pub(super) fn capacity(&self) -> usize {
        self.bucket_mask as usize + 1
    }

    fn buckets_ptr(&self) -> *mut u32 {
        // SAFETY: the allocation reserved the bucket array after this header.
        unsafe { (self as *const Self as *mut Self).add(1).cast() }
    }

    fn entries_ptr(&self) -> *mut DictKeyEntry {
        // SAFETY: entry records follow the bucket array with the same capacity.
        unsafe { self.buckets_ptr().add(self.capacity()).cast() }
    }

    pub(super) fn atom_at(&self, index: usize) -> AtomId {
        assert!(index < self.len());
        // SAFETY: entries below len are initialized.
        AtomId::from_global(unsafe { (*self.entries_ptr().add(index)).atom })
    }

    #[inline]
    pub(super) fn find(&self, atom: AtomId) -> Option<u32> {
        if atom == AtomId::NONE {
            return None;
        }
        let bucket = (dict_key_hash(atom) & self.bucket_mask) as usize;
        // SAFETY: the mask bounds the bucket and chains only name written entries.
        let mut current = unsafe { *self.buckets_ptr().add(bucket) };
        while current != DICT_CHAIN_END {
            let entry = unsafe { *self.entries_ptr().add(current as usize) };
            if entry.atom == atom.raw() {
                return Some(current);
            }
            current = entry.next;
        }
        None
    }

    /// Append an atom into capacity reserved by `table_for_install`.
    pub(super) fn push(&mut self, atom: AtomId) {
        let index = self.len();
        assert!(index < self.capacity(), "unreserved dictionary key");
        debug_assert_ne!(atom, AtomId::NONE);
        let bucket = (dict_key_hash(atom) & self.bucket_mask) as usize;
        // SAFETY: the mask bounds the bucket and the reservation covers index.
        unsafe {
            let head = self.buckets_ptr().add(bucket);
            self.entries_ptr().add(index).write(DictKeyEntry {
                next: *head,
                atom: atom.raw(),
            });
            *head = self.len;
        }
        self.len += 1;
    }

    pub(super) fn clear(&mut self) {
        self.len = 0;
        // SAFETY: every bucket has four bytes and an all-ones word ends the chain.
        unsafe { self.buckets_ptr().write_bytes(0xff, self.capacity()) };
    }
}

impl otter_gc::SafeTraceable for DictKeysBody {
    const TYPE_TAG: u8 = DICT_KEYS_BODY_TYPE_TAG;

    fn trace_slots_safe(&mut self, _visitor: &mut SlotVisitor<'_>) {}
}

pub(super) fn body_of(handle: DictKeysHandle) -> Option<*mut DictKeysBody> {
    if handle.is_null() {
        return None;
    }
    // SAFETY: the live table starts one GC header past the handle's address.
    Some(unsafe {
        handle
            .as_header_ptr()
            .cast::<u8>()
            .add(otter_gc::header::HEADER_SIZE)
            .cast()
    })
}

fn allocate(
    heap: &mut GcHeap,
    capacity: usize,
    visit: &mut RootSlotVisitor<'_>,
) -> Result<DictKeysHandle, otter_gc::OutOfMemory> {
    debug_assert!(capacity.is_power_of_two());
    let bucket_mask = u32::try_from(capacity - 1).expect("dictionary bucket count exceeds u32");
    heap.alloc_variable_with_roots_initialized(
        DictKeysBody {
            len: 0,
            bucket_mask,
        },
        capacity * (std::mem::size_of::<u32>() + std::mem::size_of::<DictKeyEntry>()),
        visit,
        DictKeysBody::clear,
    )
}

/// Prepare a replacement containing `ordered` atoms and one spare entry, or
/// reserve room for one append to the receiver's existing dictionary.
pub(super) fn table_for_install(
    object: &mut JsObject,
    heap: &mut GcHeap,
    ordered: Option<&[AtomId]>,
    pending: &mut [Value],
) -> Result<Option<DictKeysHandle>, otter_gc::OutOfMemory> {
    let capacity = if let Some(ordered) = ordered {
        (ordered.len() + 1).next_power_of_two().max(4)
    } else {
        match heap.read_payload(*object, |body| {
            body.dict_keys()
                .map(|table| (table.len(), table.capacity()))
        }) {
            Some((len, capacity)) if len < capacity => return Ok(None),
            Some((_, capacity)) => capacity * 2,
            None => 4,
        }
    };
    let object_slot = (object as *mut JsObject).cast::<RawGc>();
    let pending_base = pending.as_mut_ptr();
    let pending_len = pending.len();
    let table = allocate(heap, capacity, &mut |visitor| {
        visitor(object_slot);
        for index in 0..pending_len {
            // SAFETY: pending slots stay in this slice and are rewritten in place.
            unsafe { (*pending_base.add(index)).trace_value_slot_mut(visitor) };
        }
    })?;
    if let Some(ordered) = ordered {
        heap.with_payload(table, |target| {
            for &atom in ordered {
                target.push(atom);
            }
        });
    } else {
        let source = heap.read_payload(*object, |body| {
            body.exotic()
                .and_then(|exotic| body_of(exotic.dictionary_keys))
        });
        if let Some(source) = source {
            heap.with_payload(table, |target| {
                // SAFETY: source was read after allocation, is still owned by
                // the receiver, and aliases neither the new table nor its borrow.
                let source = unsafe { &*source };
                for index in 0..source.len() {
                    target.push(source.atom_at(index));
                }
            });
        }
    }
    Ok(Some(table))
}
