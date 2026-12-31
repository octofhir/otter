//! Insertion-ordered hash table for `Map` and `Set`, inside the GC heap.
//!
//! Buckets, insertion-ordered entries and optional cursor positions occupy
//! one collector-owned cell. Collision chains thread through the entries.
//!
//! # Contents
//!
//! - [`TableEntry`] — what `Map` and `Set` entries must provide.
//! - [`OrderedTableBody`] — the header; buckets and entries follow it.
//! - [`alloc_table`] — allocate one, with the caller's roots live.
//! - [`EMPTY`] — the end-of-chain / empty-bucket sentinel.
//!
//! # Invariants
//!
//! - Deletion clears an entry immediately. A full table reclaims deleted
//!   slots in live insertion order. Iterators carry stable insertion numbers.
//!   See [`order`] for cursor translation across compaction and clear.
//! - `len` counts appended entries, tombstones included, and is the only
//!   prefix that is traced. Capacity past it is not guaranteed to be
//!   zero: a swept cell from the old-space free list arrives with
//!   whatever the previous tenant left in it.
//! - Images retain every bucket, the appended record prefix and only the
//!   initialized cursor positions after the full record bank.
//! - Bucket count is a power of two and at least one, so a bucket index
//!   is `hash & bucket_mask`.
//! - Only keys that hash are chained. An object key hashes by its current
//!   address. Moving collection rebuilds affected chains while it still
//!   owns the table exclusively, so shared lookups are read-only.
//!   A symbol key is appended unchained and found by the caller's
//!   linear scan.
//! - Old space: a table lives as long as the collection that owns it, so
//!   a semispace copy of one is pure overhead, and an old-space body does
//!   not move.
//!
//! # See also
//!
//! - [`crate::value_slab`] — the same shape for dense elements.

mod order;
use order::Reservation;
pub(super) use order::reservation_for;

use std::marker::PhantomData;

use otter_gc::BodyTracer;

/// End of a collision chain, and the value of an unused bucket.
pub const EMPTY: u32 = u32::MAX;

/// What the table needs to know about the records it stores.
pub trait TableEntry: Sized + Clone + otter_gc::trace::ImageScalar + 'static {
    /// Whether this record still belongs to the collection.
    fn live_entry(&self) -> bool;

    /// Reserved [`otter_gc::SafeTraceable::TYPE_TAG`] for a table of these.
    const TABLE_TYPE_TAG: u8;

    /// Visit every GC reference this entry holds.
    fn trace_entry(&mut self, visitor: &mut BodyTracer<'_>);

    /// Visit every immediate bytecode function id this entry holds.
    fn visit_function_ids(&self, visitor: &mut dyn FnMut(u32));

    /// Hash of this entry's key, or `None` when the key is not
    /// chainable and must be found by linear scan.
    fn entry_hash(&self) -> Option<u64>;

    /// The word an address-hashed key's hash is computed from, `None` for
    /// any other entry: a collection that changes it stales the chains.
    fn identity_key(&self) -> Option<u64>;

    /// Index of the next entry in the same bucket, or [`EMPTY`].
    fn next(&self) -> u32;

    /// Set the next-in-bucket index.
    fn set_next(&mut self, next: u32);

    /// A record that occupies a slot but holds nothing.
    fn vacant() -> Self;
}

/// Header for an insertion-ordered hash table. The bucket array and the
/// entry array follow it in the same cell, in that order.
#[repr(C, align(8))]
pub struct OrderedTableBody<E> {
    /// Entries the table can hold before it must grow.
    capacity: u32,
    /// Entries appended so far, tombstones included.
    len: u32,
    /// `bucket_count - 1`; bucket count is a power of two.
    bucket_mask: u32,
    pub(super) live: u32,
    prefix: u32,
    has_positions: bool,
    tail_start: usize,
    _entry: PhantomData<E>,
}

/// Stable header offsets consumed by generated collection probes.
pub(crate) const ORDERED_TABLE_LEN_OFFSET: usize = std::mem::offset_of!(OrderedTableBody<()>, len);
pub(crate) const ORDERED_TABLE_BUCKET_MASK_OFFSET: usize =
    std::mem::offset_of!(OrderedTableBody<()>, bucket_mask);
pub(crate) const ORDERED_TABLE_BODY_SIZE: usize = std::mem::size_of::<OrderedTableBody<()>>();

const _: () = assert!(ORDERED_TABLE_BODY_SIZE == 32);
const _: () = assert!(ORDERED_TABLE_LEN_OFFSET == 4);
const _: () = assert!(ORDERED_TABLE_BUCKET_MASK_OFFSET == 8);

impl<E: TableEntry> OrderedTableBody<E> {
    /// Buckets a table of `capacity` entries uses.
    ///
    /// One bucket per entry, rounded up to a power of two, so a chain
    /// stays short without the table spending more on buckets than on
    /// the entries themselves.
    #[must_use]
    pub fn bucket_count_for(capacity: usize) -> usize {
        capacity.max(1).next_power_of_two()
    }

    /// Trailing bytes a table of `capacity` entries needs.
    #[must_use]
    pub fn trailing_bytes(capacity: usize, positions: bool) -> usize {
        Self::bucket_count_for(capacity) * std::mem::size_of::<u32>()
            + Self::entry_array_offset_padding(capacity)
            + capacity * std::mem::size_of::<E>()
            + if positions {
                capacity * std::mem::size_of::<usize>()
            } else {
                0
            }
    }

    /// Bytes of padding between the bucket array and the entry array, so
    /// the entries land on their own alignment.
    fn entry_array_offset_padding(capacity: usize) -> usize {
        let buckets = Self::bucket_count_for(capacity) * std::mem::size_of::<u32>();
        let align = std::mem::align_of::<E>();
        (align - (buckets % align)) % align
    }

    /// Header for an empty table sized for `capacity` entries.
    #[must_use]
    pub fn new(capacity: usize, has_positions: bool) -> Self {
        let buckets = Self::bucket_count_for(capacity);
        Self {
            capacity: u32::try_from(capacity).expect("table capacity exceeds u32"),
            len: 0,
            bucket_mask: u32::try_from(buckets - 1).expect("bucket count exceeds u32"),
            live: 0,
            prefix: 0,
            tail_start: 0,
            has_positions,
            _entry: PhantomData,
        }
    }

    /// Entries the table can hold.
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.capacity as usize
    }

    /// Entries appended so far, tombstones included.
    #[must_use]
    pub fn len(&self) -> usize {
        self.len as usize
    }

    /// `true` when nothing has been appended.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Buckets this table has.
    #[must_use]
    pub fn bucket_count(&self) -> usize {
        self.bucket_mask as usize + 1
    }

    /// Offset in the tail shared by resident access and the image writer.
    fn entries_offset(&self) -> usize {
        self.bucket_count() * size_of::<u32>() + Self::entry_array_offset_padding(self.capacity())
    }

    fn entries_ptr(&self) -> *const E {
        std::ptr::from_ref(self)
            .wrapping_add(1)
            .wrapping_byte_add(self.entries_offset())
            .cast()
    }

    fn entries_mut_ptr(&mut self) -> *mut E {
        let offset = self.entries_offset();
        std::ptr::from_mut(self)
            .wrapping_add(1)
            .wrapping_byte_add(offset)
            .cast()
    }

    /// The bucket array.
    #[must_use]
    pub fn buckets(&self) -> &[u32] {
        let buckets = std::ptr::from_ref(self).wrapping_add(1).cast();
        // SAFETY: the array holds exactly `bucket_count` words, written
        // to `EMPTY` when the table was published.
        unsafe { std::slice::from_raw_parts(buckets, self.bucket_count()) }
    }

    fn buckets_mut(&mut self) -> &mut [u32] {
        let buckets = std::ptr::from_mut(self).wrapping_add(1).cast();
        // SAFETY: as in `buckets`; `&mut self` rules out an aliasing read.
        unsafe { std::slice::from_raw_parts_mut(buckets, self.bucket_count()) }
    }

    /// The appended entries, tombstones included.
    #[must_use]
    pub fn entries(&self) -> &[E] {
        // SAFETY: the first `len` records were written before the table
        // became reachable.
        unsafe { std::slice::from_raw_parts(self.entries_ptr(), self.len()) }
    }

    pub(crate) fn visit_function_ids(&self, visitor: &mut dyn FnMut(u32)) {
        for entry in self.entries() {
            entry.visit_function_ids(visitor);
        }
    }

    /// The appended entries, mutably.
    pub fn entries_mut(&mut self) -> &mut [E] {
        // SAFETY: as in `entries`.
        unsafe { std::slice::from_raw_parts_mut(self.entries_mut_ptr(), self.len()) }
    }

    /// Point every bucket at nothing. Called once, when the table is
    /// published, because trailing storage does not arrive zeroed.
    pub fn init_buckets(&mut self) {
        self.buckets_mut().fill(EMPTY);
    }

    /// Append `entry` and return its index, linking it into its bucket
    /// when its key hashes.
    ///
    /// The caller must have reserved capacity: growth allocates, and a
    /// payload borrow has no heap to allocate from.
    pub fn push(&mut self, mut entry: E) -> usize {
        let index = self.len();
        assert!(index < self.capacity(), "table push without a reservation");
        let hash = entry.entry_hash();
        let head = match hash {
            Some(hash) => self.bucket_head(hash),
            None => EMPTY,
        };
        entry.set_next(head);
        // SAFETY: `index < capacity`, so the slot is inside the table.
        unsafe { self.entries_mut_ptr().add(index).write(entry) };
        self.len += 1;
        self.live += 1;
        if let Some(hash) = hash {
            let bucket = self.bucket_of(hash);
            self.buckets_mut()[bucket] = index as u32;
        }
        index
    }

    /// Rebuild every chain from the entries' current hashes when a
    /// collection moved an address-hashed key. Linear, in place, no
    /// allocation; runs at most once per collection that moved such a key.
    fn rebuild_chains(&mut self) {
        self.init_buckets();
        for index in 0..self.len() {
            let hash = self.entries()[index].entry_hash();
            let next = match hash {
                Some(hash) => {
                    let bucket = self.bucket_of(hash);
                    let head = self.buckets()[bucket];
                    self.buckets_mut()[bucket] = index as u32;
                    head
                }
                None => EMPTY,
            };
            self.entries_mut()[index].set_next(next);
        }
    }

    fn bucket_of(&self, hash: u64) -> usize {
        (hash as u32 & self.bucket_mask) as usize
    }

    /// First entry index in `hash`'s bucket, or [`EMPTY`].
    #[must_use]
    pub fn bucket_head(&self, hash: u64) -> u32 {
        self.buckets()[self.bucket_of(hash)]
    }

    /// Unlink the entry at `index` from `hash`'s chain.
    ///
    /// The entry itself stays where it is — it is tombstoned in place, so
    /// its index remains valid for live iterators.
    pub fn unlink(&mut self, hash: u64, index: usize) {
        let bucket = self.bucket_of(hash);
        let head = self.buckets()[bucket];
        if head == EMPTY {
            return;
        }
        if head as usize == index {
            let next = self.entries()[index].next();
            self.buckets_mut()[bucket] = next;
            return;
        }
        let mut current = head as usize;
        loop {
            let next = self.entries()[current].next();
            if next == EMPTY {
                return;
            }
            if next as usize == index {
                let after = self.entries()[index].next();
                self.entries_mut()[current].set_next(after);
                return;
            }
            current = next as usize;
        }
    }

    /// Release a live slot after resolving its key and bucket.
    pub(super) fn delete(&mut self, index: usize, hash: Option<u64>) {
        if let Some(hash) = hash {
            self.unlink(hash, index);
        }
        self.entries_mut()[index] = E::vacant();
        self.live -= 1;
    }
}

impl<E: TableEntry> otter_gc::SafeTraceable for OrderedTableBody<E> {
    otter_gc::image_scalars!(
        capacity,
        len,
        bucket_mask,
        live,
        prefix,
        has_positions,
        tail_start,
        _entry;
        |body, tail| {
            use otter_gc::trace::ImageScalar as _;
            let (heads, rest) = tail.split_at_mut(body.entries_offset());
            let (records, cursors) = rest.split_at_mut(body.capacity() * size_of::<E>());
            body.buckets().write_image_at(heads, 0);
            body.entries().write_image_at(records, 0);
            body.positions().write_image_at(cursors, 0);
        }
    );
    const TYPE_TAG: u8 = E::TABLE_TYPE_TAG;

    fn trace_slots_safe(&mut self, visitor: &mut BodyTracer<'_>) {
        let mut moved = false;
        for entry in self.entries_mut() {
            let before = entry.identity_key();
            entry.trace_entry(visitor);
            moved |= before != entry.identity_key();
        }
        if moved {
            self.rebuild_chains();
        }
    }

    /// The entry array lives in the heap cell, not in this body, so a
    /// pending copy on the stack has nothing to trace: everything
    /// `trace_slots_safe` walks is storage that does not exist yet.
    fn trace_pending_slots_safe(&mut self, _visitor: &mut BodyTracer<'_>) {}
}

/// Handle to a collection's table.
pub type TableHandle<E> = otter_gc::Gc<OrderedTableBody<E>>;

/// Initialize the replacement from the rooted, nonmoving source. The
/// allocator scans the final live prefix before publishing any edges.
///
/// `external_visit` must yield every root the caller holds: this
/// allocation can collect, and the collection waiting to receive the
/// table is exactly the kind of handle a collection would otherwise move
/// out from under the caller.
///
/// # Errors
/// Propagates [`otter_gc::OutOfMemory`].
pub(super) fn alloc_table<E: TableEntry>(
    heap: &mut otter_gc::GcHeap,
    previous: Option<&otter_gc::Local<'_, OrderedTableBody<E>>>,
    reservation: Reservation,
    external_visit: &mut otter_gc::heap::PendingRoots<'_>,
) -> Result<TableHandle<E>, otter_gc::OutOfMemory> {
    heap.alloc_variable_with_roots_initialized(
        OrderedTableBody::<E>::new(reservation.capacity, reservation.positions),
        OrderedTableBody::<E>::trailing_bytes(reservation.capacity, reservation.positions),
        external_visit,
        |body, read| {
            body.init_buckets();
            if let Some(previous) = previous {
                read.read_local(previous, |source| body.copy_live(source));
            }
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Value;
    use crate::collections::{MapKey, OrderedEntry};
    use crate::heap_read::{CurrentMutation as _, CurrentPayload as _};
    use otter_gc::SafeTraceable;

    #[test]
    fn image_keeps_compacted_positions_and_omits_retired_entries() {
        fn check<const N: usize>() {
            let mut heap = otter_gc::GcHeap::new().unwrap();
            let reservation = Reservation {
                capacity: 4,
                positions: true,
            };
            let table =
                alloc_table::<OrderedEntry<N>>(&mut heap, None, reservation, &mut |_| {}).unwrap();
            for i in 0..4 {
                OrderedEntry::live(
                    MapKey::Number(f64::from(i)),
                    Value::number_i32(i),
                    [Value::number_i32(i + 10); N],
                )
                .append_to(&mut heap, table);
            }
            heap.edit_current(table, (), |body, ()| {
                for i in [0, 2] {
                    body.delete(i, body.entries()[i].entry_hash());
                }
            });
            assert!(reservation_for(&mut heap, table).is_none());
            heap.read_resident(table, |body| {
                type Table<const N: usize> = OrderedTableBody<OrderedEntry<N>>;
                let mut bytes =
                    vec![0; size_of::<Table<N>>() + Table::<N>::trailing_bytes(4, true)];
                Table::<N>::IMAGE_WRITER.unwrap()(body, &mut bytes);
                let tail = &bytes[size_of::<Table<N>>()..];
                let (heads, rest) = tail.split_at(4 * size_of::<u32>());
                let (records, positions) = rest.split_at(4 * size_of::<OrderedEntry<N>>());
                for (head, word) in heads.as_chunks::<4>().0.iter().zip(body.buckets()) {
                    assert_eq!(*head, word.to_ne_bytes());
                }
                assert_eq!(records[..8], Value::number_i32(1).to_bits().to_ne_bytes());
                if N == 1 {
                    assert_eq!(
                        records[8..16],
                        Value::number_i32(11).to_bits().to_ne_bytes()
                    );
                }
                assert!(
                    records[2 * size_of::<OrderedEntry<N>>()..]
                        .iter()
                        .all(|&byte| byte == 0)
                );
                assert_eq!(
                    positions,
                    [1usize, 3, 0, 0].map(usize::to_ne_bytes).as_flattened()
                );
            });
        }
        check::<0>();
        check::<1>();
    }
}
