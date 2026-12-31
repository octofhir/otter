//! Shape lineages share pages of keys, descriptors and atom buckets.
//!
//! # Contents
//! - [keys_for_child] appends in place or forks a partial page.
//! - [lookup_atom] and [entry_at] walk pages using absolute slot numbers.
//! - [ShapeLookupLayout] describes the same probes for both native backends.
//!
//! # Invariants
//! - A shape can see only its prefix. Each transition adds a distinct key.
//! - Completed pages are shared. Forks rebuild the last page under roots.
//! - Owners are installed with a barrier after shape allocation.
//!
//! # See also
//! - [super::shape_key_storage] owns the arrays and traces their edges.

#![forbid(unsafe_code)]

use super::shape_key_storage::PAGE;
pub use super::shape_key_storage::ShapeKeysBody;
use crate::heap_read::CurrentMutation as _;
use crate::heap_read::CurrentPayload as _;
use crate::heap_read::RootCurrent as _;
use otter_gc::GcHeap;
use otter_gc::heap::PendingRoots;

use crate::property_atom::AtomId;

use super::descriptor::PropertyFlags;

/// Reserved [`otter_gc::SafeTraceable::TYPE_TAG`] for [`ShapeKeysBody`].
pub const SHAPE_KEYS_BODY_TYPE_TAG: u8 = 0x41;

/// Handle to a lineage's key table.
pub type ShapeKeysHandle = otter_gc::Gc<ShapeKeysBody>;

/// A shape with fewer keys walks its chain: a few links cost less than a
/// table.
pub(crate) const SHAPE_KEYS_MIN: u32 = 8;

/// One slot's key.
#[derive(Debug, Clone, Copy)]
#[repr(C)]
pub(crate) struct KeyEntry {
    pub(crate) key: super::shape_body::ShapeKey,
    pub(crate) atom: AtomId,
    pub(crate) flags: PropertyFlags,
    pub(crate) is_accessor: bool,
    /// The shape that added this slot; null until that shape exists.
    pub(crate) owner: super::shape_body::ShapeHandle,
}

impl otter_gc::trace::ImageScalar for KeyEntry {
    fn write_image_scalar(&self, dst: &mut [u8]) {
        use std::mem::offset_of;
        let Self {
            key,
            atom,
            flags,
            is_accessor,
            owner,
        } = self;
        key.0.write_image_at(dst, offset_of!(Self, key));
        atom.raw().write_image_at(dst, offset_of!(Self, atom));
        flags.bits().write_image_at(dst, offset_of!(Self, flags));
        is_accessor.write_image_at(dst, offset_of!(Self, is_accessor));
        owner.write_image_at(dst, offset_of!(Self, owner));
    }
}

/// Empty atom/data-slot bucket.
const EMPTY: u64 = 0;

impl ShapeKeysBody {
    fn mask(&self) -> u32 {
        (2 * PAGE - 1) as u32
    }

    fn bucket_of(&self, atom: AtomId) -> u32 {
        ShapeLookupLayout::atom_hash(atom.raw()) & self.mask()
    }

    #[cfg(test)]
    /// The slot of `atom` among the first `count` entries.
    #[must_use]
    pub(crate) fn slot_of_atom(&self, atom: AtomId, count: u32) -> Option<u32> {
        self.lookup_atom(atom, count).map(|(slot, _, _)| slot)
    }

    /// Slot and descriptor facts from the authoritative atom bucket.
    pub(crate) fn lookup_atom(
        &self,
        atom: AtomId,
        count: u32,
    ) -> Option<(u32, PropertyFlags, bool)> {
        let mut bucket = self.bucket_of(atom);
        loop {
            let found = self.buckets()[bucket as usize];
            if found == EMPTY {
                return None;
            }
            let slot = (found as u32 & 0xffff) - 1;
            if (found >> 32) as u32 == atom.raw() {
                return (slot < count).then_some((
                    slot,
                    PropertyFlags::from_bits(((found >> 17) & 7) as u8),
                    found & (1 << 16) != 0,
                ));
            }
            bucket = (bucket + 1) & self.mask();
        }
    }

    /// Append `entry` at `len`, indexing its atom. The caller reserved the
    /// room and writes the key's barrier.
    fn push(&mut self, entry: KeyEntry) {
        let slot = u16::try_from(self.len() + 1).expect("key table index exceeds u16");
        self.append(entry);
        let mask = self.mask();
        let mut bucket = self.bucket_of(entry.atom);
        let buckets = self.buckets_mut();
        while buckets[bucket as usize] != EMPTY {
            bucket = (bucket + 1) & mask;
        }
        buckets[bucket as usize] = u64::from(entry.atom.raw()) << 32
            | u64::from(slot)
            | u64::from(entry.is_accessor) << 16
            | u64::from(entry.flags.bits()) << 17;
    }
}

impl otter_gc::GcStore for KeyEntry {
    fn visit_gc_edges(&self, visitor: &mut (impl FnMut(otter_gc::GcEdge) + ?Sized)) {
        self.key.0.visit_gc_edges(visitor);
        self.owner.visit_gc_edges(visitor);
    }
}

/// The table a new child of `parent` names once its key is `entry`:
/// `parent_keys` itself when the parent's `parent_count` keys are exactly
/// that table's and it has room (appending in place), else a new table with
/// the parent's prefix plus `entry`. Only the first table needs to walk
/// the parent chain. Null below [`SHAPE_KEYS_MIN`] keys.
///
/// `external_visit` yields every root the caller holds: a new table's
/// allocation may collect.
///
/// # Errors
/// Propagates [`otter_gc::OutOfMemory`].
pub(crate) fn keys_for_child(
    heap: &mut GcHeap,
    parent_keys: ShapeKeysHandle,
    parent_count: u32,
    first_prefix: impl FnOnce(otter_gc::InitRead<'_>) -> [KeyEntry; SHAPE_KEYS_MIN as usize - 1],
    entry: &mut KeyEntry,
    external_visit: &mut PendingRoots<'_>,
) -> Result<ShapeKeysHandle, otter_gc::OutOfMemory> {
    let count = parent_count + 1;
    if count < SHAPE_KEYS_MIN {
        return Ok(ShapeKeysHandle::null());
    }
    debug_assert!(entry.owner.is_null());
    if !parent_keys.is_null() {
        let (len, capacity) =
            heap.read_payload(parent_keys, |table| (table.len(), table.capacity()));
        debug_assert!(len >= parent_count);
        if len == parent_count && len < capacity {
            heap.store_with(parent_keys, *entry, (), |table, entry, ()| {
                table.push(entry)
            });
            return Ok(parent_keys);
        }
    }
    let scope = otter_gc::HandleScope::new(heap.handle_stack());
    let source = (!parent_keys.is_null()).then(|| scope.local(parent_keys, heap));
    let added = scope.local(entry.key.0, heap);
    let local = parent_count % PAGE as u32;
    ShapeKeysBody::allocate(heap, parent_count - local, external_visit, |table, read| {
        if let Some(source) = source {
            if local == 0 {
                table.previous = read.load_local(&source);
            } else {
                read.read_local(&source, |prefix| {
                    table.previous = prefix.previous;
                    for &item in &prefix.entries()[..local as usize] {
                        table.push(item);
                    }
                });
            }
        } else {
            debug_assert_eq!(count, SHAPE_KEYS_MIN);
            for item in first_prefix(read) {
                table.push(item);
            }
        }
        entry.key.0 = read.load_local(&added);
        table.push(*entry);
    })
}

/// Record `owner`, just allocated, as the shape that added the last entry
/// of `keys`, which it names with exactly that many keys.
pub(crate) fn set_last_owner(
    heap: &mut GcHeap,
    keys: ShapeKeysHandle,
    owner: super::shape_body::ShapeHandle,
) {
    heap.store_field(keys, owner, |table| {
        &mut table
            .entries_mut()
            .last_mut()
            .expect("nonempty key table")
            .owner
    });
}

/// The owner of slot `slot` of a live table and whether that slot is an
/// accessor. `slot` must be below the reading shape's key count.
pub(crate) fn owner_of(
    heap: &impl crate::heap_read::HeapRead,
    keys: ShapeKeysHandle,
    slot: u32,
) -> (super::shape_body::ShapeHandle, bool) {
    let entry = entry_at(heap, keys, slot);
    (entry.owner, entry.is_accessor)
}

pub(super) fn entry_at(
    heap: &impl crate::heap_read::HeapRead,
    mut keys: ShapeKeysHandle,
    slot: u32,
) -> KeyEntry {
    loop {
        match heap.read_payload(keys, |page| {
            if slot < page.base() {
                Err(page.previous)
            } else {
                Ok(page.entries()[(slot - page.base()) as usize])
            }
        }) {
            Ok(entry) => return entry,
            Err(previous) => keys = previous,
        }
    }
}

pub(super) fn lookup_atom(
    heap: &impl crate::heap_read::HeapRead,
    mut keys: ShapeKeysHandle,
    atom: AtomId,
    count: u32,
) -> Option<(u32, PropertyFlags, bool)> {
    while !keys.is_null() {
        let (hit, previous) =
            heap.read_payload(keys, |page| (page.lookup_atom(atom, count), page.previous));
        if hit.is_some() {
            return hit;
        }
        keys = previous;
    }
    None
}

pub(super) fn visit_atoms(
    heap: &GcHeap,
    mut keys: ShapeKeysHandle,
    count: u32,
    mut visit: impl FnMut(AtomId, u32),
) {
    let mut pages = smallvec::SmallVec::<[_; 8]>::new();
    while !keys.is_null() {
        pages.push(keys);
        keys = heap.read_payload(keys, |page| page.previous);
    }
    for keys in pages.into_iter().rev() {
        heap.read_payload(keys, |page| {
            for (slot, item) in (page.base()..count).zip(page.entries()) {
                if item.atom.is_string() {
                    visit(item.atom, slot)
                }
            }
        });
    }
}

/// Physical layout of the shape-owned lookup directory for native probes.
/// All offsets include the GC header. Buckets contain an atom in bits 32..64,
/// an accessor bit at 16, flags at 17..20, and logical slot plus one in bits 0..16.
#[derive(Debug, Clone, Copy, Default)]
pub struct ShapeLookupLayout {
    /// Compressed directory handle in a shape.
    pub keys_byte: u32,
    /// Transition parent, readable only after checking a nonzero key count.
    pub parent_byte: u32,
    /// Atom introduced by one shape transition.
    pub atom_byte: u32,
    /// Accessor discriminator of a shape transition.
    pub accessor_byte: u32,
    /// Offset of the previous page handle.
    pub previous_byte: u32,
    /// Offset of the first packed bucket.
    pub buckets_byte: u32,
    /// Wraparound mask for one page.
    pub bucket_mask: u32,
}
impl ShapeLookupLayout {
    /// Hash shared by Rust and generated probes before the directory mask.
    pub const fn atom_hash(atom: u32) -> u32 {
        atom.wrapping_mul(0x9e37_79b1).rotate_right(16)
    }

    pub(crate) fn current() -> Self {
        let header = otter_gc::header::HEADER_SIZE as u32;
        Self {
            keys_byte: header + super::shape_body::SHAPE_BODY_KEYS_OFFSET as u32,
            parent_byte: header + super::shape_body::SHAPE_BODY_PARENT_OFFSET as u32,
            atom_byte: header + super::shape_body::SHAPE_BODY_ATOM_OFFSET as u32,
            accessor_byte: header + super::shape_body::SHAPE_BODY_ACCESSOR_OFFSET as u32,
            previous_byte: header + ShapeKeysBody::PREVIOUS as u32,
            buckets_byte: header + ShapeKeysBody::BUCKETS as u32,
            bucket_mask: (2 * PAGE - 1) as u32,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(atom: u32) -> KeyEntry {
        KeyEntry {
            key: super::super::shape_body::ShapeKey::NULL,
            atom: AtomId::from_global(atom),
            flags: PropertyFlags::data_default(),
            is_accessor: false,
            owner: super::super::shape_body::ShapeHandle::null(),
        }
    }

    #[test]
    fn image_keeps_packed_buckets_after_zeroed_spare_entries() {
        use std::mem::offset_of;
        let mut heap = GcHeap::new().unwrap();
        let mut item = entry(123);
        item.is_accessor = true;
        let table = ShapeKeysBody::allocate(&mut heap, 0, &mut |_| {}, |keys, _| {
            keys.push(item);
        })
        .unwrap();
        heap.read_resident(table, |body| {
            let mut bytes = [0; size_of::<ShapeKeysBody>()];
            let write = <ShapeKeysBody as otter_gc::SafeTraceable>::IMAGE_WRITER.unwrap();
            write(body, &mut bytes);
            let (records, buckets) = bytes[ShapeKeysBody::ENTRIES..]
                .split_at(ShapeKeysBody::BUCKETS - ShapeKeysBody::ENTRIES);
            let mut expected = [0; size_of::<KeyEntry>()];
            let atom = offset_of!(KeyEntry, atom);
            expected[atom..atom + 4].copy_from_slice(&123u32.to_ne_bytes());
            expected[offset_of!(KeyEntry, flags)] = item.flags.bits();
            expected[offset_of!(KeyEntry, is_accessor)] = 1;
            assert_eq!(&records[..size_of::<KeyEntry>()], &expected);
            assert!(
                records[size_of::<KeyEntry>()..]
                    .iter()
                    .all(|&byte| byte == 0)
            );
            let bucket = body.bucket_of(item.atom) as usize;
            assert_eq!(
                buckets.as_chunks::<8>().0[bucket],
                body.buckets()[bucket].to_ne_bytes()
            );
        });
    }

    #[test]
    fn a_shape_reads_only_its_own_prefix_of_a_shared_table() {
        let mut heap = GcHeap::new().expect("heap");
        let mut roots = |_: &mut otter_gc::BodyTracer<'_>| {};
        let table = keys_for_child(
            &mut heap,
            ShapeKeysHandle::null(),
            SHAPE_KEYS_MIN - 1,
            |_| std::array::from_fn(|i| entry(i as u32)),
            &mut entry(SHAPE_KEYS_MIN - 1),
            &mut roots,
        )
        .expect("table");
        let shared = keys_for_child(
            &mut heap,
            table,
            SHAPE_KEYS_MIN,
            |_| panic!("must use existing table"),
            &mut entry(100),
            &mut roots,
        )
        .expect("append");
        assert_eq!(shared, table, "the only child appends in place");
        let parent_count = SHAPE_KEYS_MIN;
        heap.read_payload(table, |keys| {
            assert_eq!(
                keys.slot_of_atom(AtomId::from_global(3), parent_count),
                Some(3)
            );
            assert_eq!(
                keys.slot_of_atom(AtomId::from_global(100), parent_count),
                None
            );
            assert_eq!(
                keys.slot_of_atom(AtomId::from_global(100), parent_count + 1),
                Some(parent_count)
            );
            assert_eq!(
                keys.slot_of_atom(AtomId::from_global(7777), parent_count + 1),
                None
            );
        });
        let branch = keys_for_child(
            &mut heap,
            table,
            SHAPE_KEYS_MIN,
            |_| panic!("must use existing table"),
            &mut entry(200),
            &mut roots,
        )
        .expect("branch");
        assert_ne!(branch, table, "a second child copies the prefix");
        heap.read_payload(branch, |keys| {
            assert_eq!(keys.capacity(), (parent_count + 1).next_power_of_two());
            assert_eq!(
                keys.slot_of_atom(AtomId::from_global(200), parent_count + 1),
                Some(parent_count)
            );
            assert_eq!(
                keys.slot_of_atom(AtomId::from_global(100), parent_count + 1),
                None
            );
        });
    }

    #[test]
    fn atom_buckets_keep_collision_slots_and_descriptor_kinds() {
        let mut heap = GcHeap::new().expect("heap");
        let mut entries: Vec<_> = (0..SHAPE_KEYS_MIN).map(entry).collect();
        entries[3].is_accessor = true;
        // The packed directory must describe each entry, including accessors,
        // and cannot conflate the low sixteen bits of distinct atom ids.
        entries[4].atom = AtomId::from_global(0x1_0003);
        let mut last = *entries.last().unwrap();
        let table = keys_for_child(
            &mut heap,
            ShapeKeysHandle::null(),
            SHAPE_KEYS_MIN - 1,
            |_| std::array::from_fn(|i| entries[i]),
            &mut last,
            &mut |_| {},
        )
        .expect("directory");
        heap.read_payload(table, |keys| {
            for (slot, entry) in entries.iter().enumerate() {
                assert_eq!(
                    keys.slot_of_atom(entry.atom, SHAPE_KEYS_MIN),
                    Some(slot as u32)
                );
                let mut bucket = keys.bucket_of(entry.atom);
                loop {
                    let word = keys.buckets()[bucket as usize];
                    assert_ne!(word, EMPTY);
                    if (word >> 32) as u32 == entry.atom.raw() {
                        assert_eq!((word as u32 & 0xffff) - 1, slot as u32);
                        assert_eq!((word >> 16) & 1, u64::from(entry.is_accessor));
                        break;
                    }
                    bucket = (bucket + 1) & keys.mask();
                }
            }
        });
    }

    #[test]
    fn forks_share_completed_pages_and_copy_only_the_visible_prefix() {
        let mut heap = GcHeap::new().unwrap();
        let mut keys = ShapeKeysHandle::null();
        for slot in SHAPE_KEYS_MIN - 1..40 {
            keys = keys_for_child(
                &mut heap,
                keys,
                slot,
                |_| std::array::from_fn(|i| entry(i as u32)),
                &mut entry(slot),
                &mut |_| {},
            )
            .unwrap();
        }
        for slot in 0..40 {
            let atom = AtomId::from_global(slot);
            assert_eq!(entry_at(&heap, keys, slot).atom, atom);
            assert_eq!(lookup_atom(&heap, keys, atom, 40).unwrap().0, slot);
        }
        let fork = keys_for_child(
            &mut heap,
            keys,
            35,
            |_| unreachable!(),
            &mut entry(99),
            &mut |v| v.handle(&mut keys),
        )
        .unwrap();
        assert_eq!(
            heap.read_payload(keys, |p| p.previous),
            heap.read_payload(fork, |p| p.previous)
        );
        assert!(lookup_atom(&heap, fork, AtomId::from_global(35), 36).is_none());
        assert_eq!(entry_at(&heap, fork, 35).atom, AtomId::from_global(99));
        assert_eq!(entry_at(&heap, keys, 35).atom, AtomId::from_global(35));
        assert_eq!(entry_at(&heap, fork, 0).atom, AtomId::from_global(0));
    }

    #[test]
    fn a_short_lineage_names_no_table() {
        let mut heap = GcHeap::new().expect("heap");
        let mut roots = |_: &mut otter_gc::BodyTracer<'_>| {};
        let table = keys_for_child(
            &mut heap,
            ShapeKeysHandle::null(),
            2,
            |_| panic!("short chain"),
            &mut entry(2),
            &mut roots,
        )
        .expect("no table");
        assert!(table.is_null());
    }
}
