//! GC-owned identity tables for weak maps and sets.
//!
//! # Contents
//! - [WeakTableBody] owns the live row count and collision-chain state.
//! - [grow] rehashes the rooted source directly into its final allocation.
//! - [WeakTableBody::walk] lends conditional values only while visiting keys.
//!
//! # Invariants
//! - A single old-space cell contains a power-of-two bucket array followed by
//!   initialized u32 rows. Each row stores a tagged key, a chain link and,
//!   only for maps, a tagged value. Only the live prefix is traversed.
//! - Images preserve the stale-chain bit, bucket heads and occupied rows.
//! - Minor and major pruning compact the live prefix and clear retired rows.
//! - All accepted keys, including unregistered symbols, are heap identities.
//!   Relocation and compaction invalidate the index before the next probe.
//! - Strong tracing visits the table handle. The stopped collection owner
//!   visits the ephemeron rows in place while the table is pinned.
//!
//! # See also
//! - [super::run_ephemeron_fixpoint] marks conditional edges before pruning.

#![forbid(unsafe_code)]

use super::WeakCollectionKey;
use crate::Value;
use crate::heap_read::{self, CurrentMutation as _, CurrentPayload as _};
use otter_gc::{BodyTracer, GcHeap, SitePlacement, raw::RawGc};
use std::marker::PhantomData;

pub const WEAK_MAP_TABLE_BODY_TYPE_TAG: u8 = 0x39;
pub const WEAK_SET_TABLE_BODY_TYPE_TAG: u8 = 0x3a;
const EMPTY: u32 = u32::MAX;
const NEXT: usize = 2;
const VALUE: usize = 3;

/// Maps store a conditional value after each key and chain link.
pub trait WeakTableKind: 'static {
    const TABLE_TYPE_TAG: u8;
    const WIDTH: usize;
}

pub struct MapKind;
impl WeakTableKind for MapKind {
    const TABLE_TYPE_TAG: u8 = WEAK_MAP_TABLE_BODY_TYPE_TAG;
    const WIDTH: usize = 5;
}

pub struct SetKind;
impl WeakTableKind for SetKind {
    const TABLE_TYPE_TAG: u8 = WEAK_SET_TABLE_BODY_TYPE_TAG;
    const WIDTH: usize = 3;
}

pub type WeakTableHandle<K> = otter_gc::Gc<WeakTableBody<K>>;

/// The low and high words are stored in this order on all hosts.
fn read_value(words: &[u32]) -> Value {
    Value::from_abi_bits(u64::from(words[0]) | (u64::from(words[1]) << 32))
}

fn write_value(words: &mut [u32], value: Value) {
    let bits = value.to_abi_bits();
    words[0] = bits as u32;
    words[1] = (bits >> 32) as u32;
}

fn entry_value(row: &[u32]) -> Value {
    if row.len() == SetKind::WIDTH {
        Value::undefined()
    } else {
        read_value(&row[VALUE..])
    }
}

fn key_of(row: &[u32]) -> RawGc {
    read_value(row)
        .as_raw_gc()
        .expect("weak key must be a cell")
}

fn bucket(key: RawGc, count: usize) -> usize {
    use std::hash::Hasher;
    let mut hasher = rustc_hash::FxHasher::default();
    hasher.write_u32(key.offset());
    hasher.finish() as usize & (count - 1)
}

fn link(buckets: &mut [u32], row: &mut [u32], index: usize) {
    let head = &mut buckets[bucket(key_of(row), buckets.len())];
    row[NEXT] = *head;
    *head = index as u32;
}

#[repr(C)]
pub struct WeakTableBody<K> {
    capacity: u32,
    len: u32,
    chains_stale: bool,
    _kind: PhantomData<K>,
}

impl<K: WeakTableKind> WeakTableBody<K> {
    fn new(capacity: usize) -> Self {
        assert!(capacity.is_power_of_two());
        Self {
            capacity: u32::try_from(capacity).expect("weak table capacity exceeds u32"),
            len: 0,
            chains_stale: false,
            _kind: PhantomData,
        }
    }

    pub(super) fn capacity(&self) -> usize {
        self.capacity as usize
    }
    pub(super) fn len(&self) -> usize {
        self.len as usize
    }
    pub(crate) fn unit_count(&self) -> usize {
        self.capacity() * (1 + K::WIDTH)
    }

    fn rows<'a>(&self, units: &'a [u32]) -> &'a [u32] {
        &units[self.capacity()..][..self.len() * K::WIDTH]
    }

    fn rows_mut<'a>(&self, units: &'a mut [u32]) -> &'a mut [u32] {
        &mut units[self.capacity()..][..self.len() * K::WIDTH]
    }

    pub(crate) fn walk(
        &mut self,
        units: &mut [u32],
        visitor: &mut otter_gc::trace::EphemeronVisitor<'_>,
    ) {
        self.chains_stale = true;
        self.retain(units, |row| {
            let mut key = read_value(row);
            let mut value = entry_value(row);
            key.trace_ephemeron_value(&mut |raw| {
                visitor(raw, &mut |visit| value.trace_ephemeron_value(visit));
            });
            if key.as_raw_gc().is_none_or(|key| key.is_null()) {
                return false;
            }
            write_value(row, key);
            if K::WIDTH == MapKind::WIDTH {
                write_value(&mut row[VALUE..], value);
            }
            true
        });
    }

    fn rethread(&mut self, units: &mut [u32]) {
        let (buckets, rows) = units.split_at_mut(self.capacity());
        buckets.fill(EMPTY);
        for (index, row) in rows.chunks_exact_mut(K::WIDTH).take(self.len()).enumerate() {
            link(buckets, row, index);
        }
        self.chains_stale = false;
    }

    fn lookup(&self, units: &[u32], key: RawGc) -> Option<(usize, Value)> {
        debug_assert!(!self.chains_stale);
        let mut current = units[bucket(key, self.capacity())];
        let rows = self.rows(units);
        while current != EMPTY {
            let row = &rows[current as usize * K::WIDTH..][..K::WIDTH];
            if key_of(row) == key {
                return Some((current as usize, entry_value(row)));
            }
            current = row[NEXT];
        }
        None
    }

    fn push(&mut self, units: &mut [u32], entry: WeakEntry, (): ()) {
        let index = self.len();
        assert!(
            index < self.capacity(),
            "weak table append without reservation"
        );
        if self.chains_stale {
            self.rethread(units);
        }
        let (buckets, rows) = units.split_at_mut(self.capacity());
        let row = &mut rows[index * K::WIDTH..][..K::WIDTH];
        write_value(row, entry.key.0);
        if K::WIDTH == MapKind::WIDTH {
            write_value(&mut row[VALUE..], entry.value);
        }
        link(buckets, row, index);
        self.len += 1;
    }

    fn swap_remove(&mut self, units: &mut [u32], (): (), index: usize) {
        assert!(index < self.len());
        let last = (self.len() - 1) * K::WIDTH;
        let rows = self.rows_mut(units);
        rows.copy_within(last.., index * K::WIDTH);
        rows[last..].fill(0);
        self.len -= 1;
        self.chains_stale = true;
    }

    pub(crate) fn prune(&mut self, units: &mut [u32], marked: &dyn Fn(RawGc) -> bool) {
        self.retain(units, |row| marked(key_of(row)));
    }

    fn retain(&mut self, units: &mut [u32], mut keep: impl FnMut(&mut [u32]) -> bool) {
        let len = self.len();
        let rows = self.rows_mut(units);
        let mut write = 0;
        for read in 0..len {
            let start = read * K::WIDTH;
            if keep(&mut rows[start..start + K::WIDTH]) {
                if write != read {
                    rows.copy_within(start..start + K::WIDTH, write * K::WIDTH);
                }
                write += 1;
            }
        }
        if write != len {
            rows[write * K::WIDTH..].fill(0);
            self.len = write as u32;
            self.chains_stale = true;
        }
    }
}

impl<K: WeakTableKind> otter_gc::SafeTraceable for WeakTableBody<K> {
    otter_gc::image_scalars!(capacity, len, chains_stale, _kind; |body, tail| {
        use otter_gc::trace::ImageScalar as _;
        let used = body.capacity() + body.len() * K::WIDTH;
        let words = &heap_read::weak_units(body)[..used];
        words.write_image_at(tail, 0);
    });
    const TYPE_TAG: u8 = K::TABLE_TYPE_TAG;
    fn trace_slots_safe(&mut self, _visitor: &mut BodyTracer<'_>) {}
}

/// The stopped code census considers only the immediate functions in maps.
pub(crate) fn visit_function_ids(
    live: otter_gc::LivePayload<'_>,
    visitor: &mut dyn FnMut(u32),
) -> bool {
    let Some((body, units)) = heap_read::live_weak_map(live) else {
        return false;
    };
    for row in body.rows(units).as_chunks::<{ MapKind::WIDTH }>().0 {
        crate::code_liveness::visit_value(&entry_value(row), visitor);
    }
    true
}

pub(super) fn for_each<K: WeakTableKind>(
    heap: &GcHeap,
    table: WeakTableHandle<K>,
    mut visit: impl FnMut(RawGc, Value),
) {
    if table.is_null() {
        return;
    }
    heap.read_resident(table, |body| {
        for row in body
            .rows(heap_read::weak_units(body))
            .chunks_exact(K::WIDTH)
        {
            visit(key_of(row), entry_value(row));
        }
    });
}

pub(super) fn lookup<K: WeakTableKind>(
    heap: &mut GcHeap,
    table: WeakTableHandle<K>,
    key: &WeakCollectionKey,
) -> Option<(usize, Value)> {
    if table.is_null() {
        return None;
    }
    let raw = key.0.as_raw_gc().expect("validated key");
    if let Some(hit) = heap.read_resident(table, |body| {
        (!body.chains_stale).then(|| body.lookup(heap_read::weak_units(body), raw))
    }) {
        return hit;
    }
    heap_read::install_weak_units(heap, table, (), (), |body, units, (), ()| {
        body.rethread(units)
    });
    heap.read_resident(table, |body| body.lookup(heap_read::weak_units(body), raw))
}

pub(super) fn delete<K: WeakTableKind>(
    heap: &mut GcHeap,
    table: WeakTableHandle<K>,
    key: &WeakCollectionKey,
) -> bool {
    let Some((index, _)) = lookup(heap, table, key) else {
        return false;
    };
    heap_read::install_weak_units(heap, table, (), index, WeakTableBody::swap_remove);
    true
}

// The incremental insertion barrier sees only the conditional value.
struct WeakEntry {
    key: WeakCollectionKey,
    value: Value,
}
impl otter_gc::GcStore for WeakEntry {
    const SINGLE_SLOT: bool = true;

    #[inline]
    fn visit_gc_edges(&self, visitor: &mut (impl FnMut(otter_gc::GcEdge) + ?Sized)) {
        self.value.visit_gc_edges(visitor);
    }
}

pub(super) fn insert<K: WeakTableKind>(
    heap: &mut GcHeap,
    table: WeakTableHandle<K>,
    key: WeakCollectionKey,
    value: Value,
) {
    heap_read::install_weak_units(
        heap,
        table,
        WeakEntry { key, value },
        (),
        WeakTableBody::push,
    );
}

pub(super) fn replace(
    heap: &mut GcHeap,
    table: WeakTableHandle<MapKind>,
    index: usize,
    value: Value,
) {
    heap_read::install_weak_units(heap, table, value, index, |body, units, value, index| {
        let row = &mut body.rows_mut(units)[index * MapKind::WIDTH..][..MapKind::WIDTH];
        write_value(&mut row[VALUE..], value);
    });
}

/// Admission can move or clear keys. Copy only post-collection survivors
/// from the rooted source and publish their count before attaching the table.
pub(super) fn grow<K: WeakTableKind>(
    heap: &mut GcHeap,
    old: Option<&otter_gc::Local<'_, WeakTableBody<K>>>,
    capacity: usize,
    external_visit: &mut otter_gc::heap::PendingRoots<'_>,
) -> Result<WeakTableHandle<K>, otter_gc::OutOfMemory> {
    let body = WeakTableBody::<K>::new(capacity);
    let count = body.unit_count();
    let mut copied = 0;
    let result = heap.alloc_inline_units::<_, u32>(
        body,
        count,
        SitePlacement::Old,
        external_visit,
        |units, read| {
            let (buckets, rows) = units.split_at_mut(capacity);
            buckets.fill(EMPTY);
            if let Some(old) = old {
                read.borrow_local(old).read_resident(|source| {
                    let live = source.rows(heap_read::weak_units(source));
                    copied = source.len();
                    let rows = &mut rows[..live.len()];
                    rows.copy_from_slice(live);
                    for (index, row) in rows.chunks_exact_mut(K::WIDTH).enumerate() {
                        link(buckets, row, index);
                    }
                });
            }
        },
    )?;
    if copied != 0 {
        heap.edit_current(result, copied, |body, len| body.len = len as u32);
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use otter_gc::SafeTraceable;

    #[test]
    fn image_keeps_weak_chains_and_only_the_live_row_prefix() {
        fn check<K: WeakTableKind>() {
            let mut heap = GcHeap::new().unwrap();
            let scope = otter_gc::HandleScope::new(heap.handle_stack());
            let key = crate::object::alloc_object_old_for_fixture(&mut heap).unwrap();
            let key = crate::heap_read::RootCurrent::local(&scope, key, &heap);
            let table = grow::<K>(&mut heap, None, 2, &mut |_| {}).unwrap();
            let entry = WeakCollectionKey(Value::from_local(&heap, &key));
            insert(&mut heap, table, entry, Value::number_i32(37));
            heap_read::install_weak_units(&mut heap, table, (), (), |body, units, (), ()| {
                body.chains_stale = true;
                units[2 + K::WIDTH..].fill(0xfeedface);
            });
            heap.read_resident(table, |body| {
                let mut bytes =
                    vec![0; size_of::<WeakTableBody<K>>() + body.unit_count() * size_of::<u32>()];
                WeakTableBody::<K>::IMAGE_WRITER.unwrap()(body, &mut bytes);
                assert_eq!(
                    bytes[std::mem::offset_of!(WeakTableBody<K>, chains_stale)],
                    1
                );
                let tail = &bytes[size_of::<WeakTableBody<K>>()..];
                let (rows, spare) = tail.split_at((2 + K::WIDTH) * size_of::<u32>());
                for (word, source) in rows
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(heap_read::weak_units(body))
                {
                    assert_eq!(*word, source.to_ne_bytes());
                }
                assert!(spare.iter().all(|&byte| byte == 0));
            });
        }
        check::<MapKind>();
        check::<SetKind>();
    }
}
