//! The key table a shape lineage shares.
//!
//! A hidden class's keys are its transition chain: slot `i` is the key the
//! `i`-th transition added. Walking that chain costs one dependent heap read
//! per link. Once a lineage grows past [`SHAPE_KEYS_MIN`] keys its shapes
//! name one flat table: entry `i` holds slot `i`'s key, atom and attributes,
//! and an atom index finds the slot without reading its key string. A shape with
//! `n` keys reads entries `0..n` only.
//!
//! Along a transition chain, a child shares its parent's table when the
//! parent's keys are exactly the table's: it appends its key in place, and
//! the parent, which reads a shorter prefix, does not see it. A second child
//! of the same parent, or a full table, copies the prefix into a new, larger
//! table.
//!
//! # Contents
//! - [`ShapeKeysBody`] — the table: length and capacity, then the entries and
//!   the atom/data-slot index in trailing storage.
//! - [`ShapeLookupLayout`] — the owned scalar contract consumed by both JITs.
//! - [`ShapeKeysHandle`] — the handle a shape stores.
//! - [`keys_for_child`] — the table a new child shape names.
//! - [`ShapeKeysBody::slot_of_atom`] /
//!   [`ShapeKeysBody::entry`] — reads bounded by a shape's key count.
//! - [`set_last_owner`] / [`owner_of`] — the shape that added each slot, so
//!   a write finds the slot's field summary without walking the chain.
//!
//! # Invariants
//! - Entry `i` is the key of logical slot `i`; a table holds each atom at
//!   most once, since one chain adds a key once and a branch copies.
//! - Entries `0..len` are initialized and traced (the table keeps their key
//!   strings alive); entries past `len` and index buckets of no entry are
//!   never read.
//! - A shape reads entries below its own key count only; an entry another
//!   child appended is invisible to it.
//! - A table only grows in place by one entry at `len`, when `len` equals the
//!   appending parent's key count and the capacity has room; the key store
//!   is write-barriered.
//! - New tables copy the live prefix after allocation, under roots for the
//!   parent, source table and added key. No entry pointer crosses a collection.
//! - Old space: a table lives as long as the shapes naming it.
//! - Entry `i`'s owner is the shape whose transition added slot `i`: an
//!   ancestor of, or the same as, every shape that reads entry `i`, since a
//!   reader's first `count` entries were appended along its own chain or
//!   copied from it. It is traced, and set right after that shape is
//!   allocated; a null owner is one not yet set, and readers walk instead.
//!
//! # See also
//! - [`super::shape_body`] — the chain the table flattens.

#![forbid(unsafe_code)]

use super::shape_body::ShapeHandle;
pub use super::shape_key_storage::ShapeKeysBody;
use otter_gc::BodyTracer;
use otter_gc::GcHeap;
use otter_gc::heap::RootSlotVisitor;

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

/// Empty atom/data-slot bucket.
const EMPTY: u64 = 0;

impl ShapeKeysBody {
    fn mask(&self) -> u32 {
        2 * self.capacity() - 1
    }

    fn bucket_of(&self, atom: AtomId) -> u32 {
        ShapeLookupLayout::atom_hash(atom.raw()) & self.mask()
    }

    /// Entry `slot`, which must be below the reading shape's key count.
    #[must_use]
    pub(crate) fn entry(&self, slot: u32) -> KeyEntry {
        self.entries()[slot as usize]
    }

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

impl otter_gc::SafeTraceable for ShapeKeysBody {
    const IMAGE_TRACE_ONCE: bool = true;
    const TYPE_TAG: u8 = SHAPE_KEYS_BODY_TYPE_TAG;

    #[inline]
    fn trace_slots_safe(&mut self, visitor: &mut BodyTracer<'_>) {
        for entry in self.entries_mut() {
            entry.key.trace(visitor);
            visitor.handle(&mut entry.owner);
        }
    }

    /// The entries live in the heap cell, not in this header, so a pending
    /// copy on the stack has nothing to trace.
    fn trace_pending_slots_safe(&mut self, _visitor: &mut BodyTracer<'_>) {}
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
    parent: ShapeHandle,
    parent_keys: ShapeKeysHandle,
    parent_count: u32,
    first_prefix: impl FnOnce(ShapeHandle) -> [KeyEntry; SHAPE_KEYS_MIN as usize - 1],
    entry: &mut KeyEntry,
    external_visit: &mut RootSlotVisitor<'_>,
) -> Result<ShapeKeysHandle, otter_gc::OutOfMemory> {
    let count = parent_count + 1;
    if count < SHAPE_KEYS_MIN {
        return Ok(ShapeKeysHandle::null());
    }
    if !parent_keys.is_null()
        && heap.read_payload(parent_keys, |table| {
            table.len() == parent_count && table.len() < table.capacity()
        })
    {
        heap.with_payload(parent_keys, |table| table.push(*entry));
        heap.write_barrier(parent_keys, entry.key.0);
        return Ok(parent_keys);
    }
    debug_assert!(entry.owner.is_null());
    let scope = otter_gc::HandleScope::new(heap.handle_stack());
    let parent = scope.local(parent);
    let source = scope.local(parent_keys);
    let added = scope.local(entry.key.0);
    let capacity = (2 * count).next_power_of_two();
    ShapeKeysBody::allocate(heap, capacity, external_visit, |table| {
        if source.get().is_null() {
            debug_assert_eq!(count, SHAPE_KEYS_MIN);
            for item in first_prefix(parent.get()) {
                table.push(item);
            }
        } else {
            otter_gc::heap::read_payload(source.get(), |prefix| {
                for &item in &prefix.entries()[..parent_count as usize] {
                    table.push(item);
                }
            });
        }
        entry.key.0 = added.get();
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
    heap.with_payload(keys, |table| {
        table
            .entries_mut()
            .last_mut()
            .expect("nonempty key table")
            .owner = owner;
    });
    heap.write_barrier(keys, owner);
}

/// The owner of slot `slot` of a live table and whether that slot is an
/// accessor. `slot` must be below the reading shape's key count.
pub(crate) fn owner_of(keys: ShapeKeysHandle, slot: u32) -> (super::shape_body::ShapeHandle, bool) {
    otter_gc::heap::read_payload(keys, |table| {
        let entry = table.entry(slot);
        (entry.owner, entry.is_accessor)
    })
}

/// Physical layout of the shape-owned lookup directory for native probes.
/// All offsets include the GC header. Buckets contain an atom in bits 32..64,
/// an accessor bit at 16, flags at 17..20, and logical slot plus one in bits 0..16.
#[derive(Debug, Clone, Copy, Default)]
pub struct ShapeLookupLayout {
    /// Compressed directory handle in a shape.
    pub keys_byte: u32,
    /// Compressed parent shape handle.
    pub parent_byte: u32,
    /// Atom introduced by one shape transition.
    pub atom_byte: u32,
    /// Accessor discriminator of a shape transition.
    pub accessor_byte: u32,
    /// Actual geometry-only FieldLocation word for chain probes.
    pub field_byte: u32,
    /// Directory entry capacity.
    pub capacity_byte: u32,
    /// Beginning of the key entry tail.
    pub entries_byte: u32,
    /// Size of one key entry preceding the buckets.
    pub entry_bytes: u32,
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
            field_byte: header + super::shape_body::SHAPE_BODY_FIELD_OFFSET as u32,
            capacity_byte: header + ShapeKeysBody::CAPACITY_OFFSET as u32,
            entries_byte: header + std::mem::size_of::<ShapeKeysBody>() as u32,
            entry_bytes: std::mem::size_of::<KeyEntry>() as u32,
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
    fn a_shape_reads_only_its_own_prefix_of_a_shared_table() {
        let mut heap = GcHeap::new().expect("heap");
        let mut roots = |_: &mut otter_gc::raw::SlotVisitor<'_>| {};
        let prefix = |_| std::array::from_fn(|i| entry(i as u32));
        let table = keys_for_child(
            &mut heap,
            ShapeHandle::null(),
            ShapeKeysHandle::null(),
            SHAPE_KEYS_MIN - 1,
            prefix,
            &mut entry(SHAPE_KEYS_MIN - 1),
            &mut roots,
        )
        .expect("table");
        let shared = keys_for_child(
            &mut heap,
            ShapeHandle::null(),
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
            ShapeHandle::null(),
            table,
            SHAPE_KEYS_MIN,
            |_| panic!("must use existing table"),
            &mut entry(200),
            &mut roots,
        )
        .expect("branch");
        assert_ne!(branch, table, "a second child copies the prefix");
        heap.read_payload(branch, |keys| {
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
            ShapeHandle::null(),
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
    fn a_short_lineage_names_no_table() {
        let mut heap = GcHeap::new().expect("heap");
        let mut roots = |_: &mut otter_gc::raw::SlotVisitor<'_>| {};
        let table = keys_for_child(
            &mut heap,
            ShapeHandle::null(),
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
