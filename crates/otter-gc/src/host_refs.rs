//! Isolate-owned typed pages for Rust payloads referenced from GC cells.
//!
//! # Contents
//! [PageKey] binds a checked slot to one Rust type without exposing an index.
//! [ErasedPageKey] keeps operations for heterogeneous fields beside the key.
//! [HostRefTable] erases the type once per arena. Each [Arena] owns stable
//! pages and recycles slots with a generation checked on reads and removal.
//!
//! # Invariants
//! A key belongs to one heap and one payload type. The collector moves only
//! the key. Rust owns the value until release or isolate shutdown. Helpers
//! never receive the table. Generation exhaustion permanently retires a slot.
//! Restore can populate only slots that have never been used. Empty pages
//! retain generation history even when their payload storage is released.
//!
//! # See also
//! [crate::trace::ReleaseHostRefs] runs on the owning thread during cleanup.

#![forbid(unsafe_code)]

use std::any::Any;

/// An empty reference in a zero-initialized image.
pub const NO_HOST_REF: u32 = 0;

const SLOTS: usize = 64;
const INDEX_BITS: u32 = 24;
const MASK: u32 = (1 << INDEX_BITS) - 1;

/// A type-bound generation and slot in an isolate's Rust-owned pages.
/// The owning GC body carries this key through evacuation. Borrowing it
/// requires the table, and a reused slot rejects the earlier generation.
#[repr(transparent)]
pub struct PageKey<T>(std::num::NonZeroU32, std::marker::PhantomData<fn() -> T>);

impl<T> PartialEq for PageKey<T> {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}
impl<T> Eq for PageKey<T> {}
impl<T> Copy for PageKey<T> {}
impl<T> Clone for PageKey<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> std::fmt::Debug for PageKey<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("PageKey").field(&self.0).finish()
    }
}

impl<T: 'static> PageKey<T> {
    /// Reserve the Rust owner before allocating its GC body. Failed
    /// allocation immediately returns the slot and its external resources.
    pub fn install<B: crate::trace::ReleaseHostRefs>(
        heap: &mut crate::GcHeap,
        value: T,
        allocate: impl FnOnce(&mut crate::GcHeap, Self) -> Result<crate::Gc<B>, crate::OutOfMemory>,
    ) -> Result<crate::Gc<B>, crate::OutOfMemory> {
        let key = Self::reserve::<B>(heap, value);
        allocate(heap, key).inspect_err(|_| key.release(heap.host_refs_mut()))
    }

    /// Reserve a typed record for an existing owner. The caller must install
    /// it without a safepoint or release it if publication fails.
    #[must_use]
    pub fn reserve<B: crate::trace::ReleaseHostRefs>(heap: &mut crate::GcHeap, value: T) -> Self {
        Self(
            std::num::NonZeroU32::new(heap.intern_host_ref::<B>(value)).expect("nonzero page key"),
            std::marker::PhantomData,
        )
    }

    /// Borrow a live record without projecting any cage storage.
    pub fn get(self, table: &HostRefTable) -> Option<&T> {
        table.get(self.0.get())
    }

    /// The exclusive borrow of the table prevents collection or removal.
    pub fn get_mut(self, slots: HostSlots<'_>) -> Option<&mut T> {
        slots.get_mut(self.0.get())
    }

    /// Borrow distinct live slots for a direct copy. Both generations are
    /// checked before lending storage, including for two keys on one page.
    pub fn get_pair_mut(self, other: Self, slots: HostSlots<'_>) -> Option<(&mut T, &mut T)> {
        let (a, i, ga) = Arena::<T>::locate(self.0.get())?;
        let (b, j, gb) = Arena::<T>::locate(other.0.get())?;
        let pages = &mut slots.arena::<T>()?.pages;
        if pages.get(a)?.generations[i] != ga || pages.get(b)?.generations[j] != gb {
            return None;
        }
        let [left, right] = if a == b {
            pages[a].values.get_disjoint_mut([i, j]).ok()?
        } else {
            let [left, right] = pages.get_disjoint_mut([a, b]).ok()?;
            [left.values.get_mut(i)?, right.values.get_mut(j)?]
        };
        Some((left.as_mut()?, right.as_mut()?))
    }

    /// Retire this generation before dropping the value.
    pub fn release(self, table: HostSlots<'_>) {
        table.release::<T>(self.0.get());
    }
}

/// A table edit can retire or restore individual slots. It cannot replace
/// the arena underneath outstanding native byte caches.
pub struct HostSlots<'a>(pub(crate) &'a mut HostRefTable);

impl<'a> HostSlots<'a> {
    /// Lend the release phase to one of several independent fields.
    pub fn reborrow(&mut self) -> HostSlots<'_> {
        HostSlots(self.0)
    }

    fn arena<T: 'static>(self) -> Option<&'a mut Arena<T>> {
        self.0
            .arenas
            .iter_mut()
            .find_map(|a| a.downcast_mut::<Arena<T>>())
    }

    /// Borrow a typed slot selected by a heterogeneous host record.
    fn get_mut<T: 'static>(self, key: u32) -> Option<&'a mut T> {
        let (id, slot, generation) = Arena::<T>::locate(key)?;
        let arena = self.arena::<T>()?;
        let page = arena.pages.get_mut(id)?;
        if page.generations[slot] != generation {
            return None;
        }
        page.values.get_mut(slot)?.as_mut()
    }

    /// Retire a snapshot-addressed or native slot.
    pub fn release<T: 'static>(self, key: u32) {
        self.0.release::<T>(key);
    }

    /// Restore one saved generation in a fresh slot.
    pub fn insert_at<T: 'static>(self, key: u32, value: T) {
        self.0.insert_at(key, value);
    }
}

/// An opaque record in a heterogeneous field. The allocation fixes the
/// operations together with the generation. A caller cannot supply a raw
/// slot number or select the layout of the value reached through it.
#[derive(Clone, Copy)]
pub struct ErasedPageKey {
    key: u32,
    ops: &'static Operations,
}

// Isolate these slots from other uses of T, including snapshot keys.
struct Opaque<T>(T);

struct Operations {
    name: fn() -> &'static str,
    read: fn(&HostRefTable, u32) -> Option<&dyn Any>,
    edit: for<'a> fn(HostSlots<'a>, u32) -> Option<&'a mut dyn Any>,
    release: fn(HostSlots<'_>, u32),
}

impl ErasedPageKey {
    /// Reserve a record for a sidecar. The caller releases it on failed
    /// installation and the owning sidecar releases it on reclamation.
    pub fn reserve<B: crate::trace::ReleaseHostRefs, T: Any>(
        heap: &mut crate::GcHeap,
        value: T,
    ) -> Self {
        ErasedPageKey {
            key: heap.intern_host_ref::<B>(Opaque(value)),
            ops: &Operations {
                name: std::any::type_name::<T>,
                read: |table, key| Some(&table.get::<Opaque<T>>(key)?.0),
                edit: |slots, key| Some(&mut slots.get_mut::<Opaque<T>>(key)?.0),
                release: |slots, key| slots.release::<Opaque<T>>(key),
            },
        }
    }

    /// Rust name of the stored value.
    pub fn name(self) -> &'static str {
        (self.ops.name)()
    }

    /// A reused slot rejects the previous generation.
    pub fn get(self, table: &HostRefTable) -> Option<&dyn Any> {
        (self.ops.read)(table, self.key)
    }

    /// Edit only this record under the table's exclusive borrow.
    pub fn get_mut(self, slots: HostSlots<'_>) -> Option<&mut dyn Any> {
        (self.ops.edit)(slots, self.key)
    }

    /// Retire the slot before dropping the value.
    pub fn release(self, slots: HostSlots<'_>) {
        (self.ops.release)(slots, self.key);
    }
}

struct Page<T> {
    values: Box<[Option<T>]>,
    generations: [u8; SLOTS],
    free: u64,
    occupied: u8,
}

impl<T> Default for Page<T> {
    fn default() -> Self {
        Self {
            values: Box::default(),
            occupied: 0,
            generations: [0; SLOTS],
            free: u64::MAX,
        }
    }
}

impl<T> Page<T> {
    fn install(&mut self, slot: usize, value: T) {
        if self.values.is_empty() {
            self.values = std::iter::repeat_with(|| None).take(SLOTS).collect();
        }
        self.values[slot] = Some(value);
        self.free &= !(1 << slot);
        self.occupied += 1;
    }
}

struct Arena<T> {
    pages: Vec<Page<T>>,
    available: Vec<usize>,
}

impl<T> Arena<T> {
    fn locate(key: u32) -> Option<(usize, usize, u8)> {
        let index = (key & MASK).checked_sub(1)? as usize;
        Some((index / SLOTS, index % SLOTS, (key >> INDEX_BITS) as u8))
    }

    fn key(page: usize, slot: usize, generation: u8) -> u32 {
        ((generation as u32) << INDEX_BITS) | (page * SLOTS + slot + 1) as u32
    }

    fn grow(&mut self) -> usize {
        let id = self.pages.len();
        assert!(id * SLOTS < MASK as usize, "host reference space exhausted");
        let mut page = Page::default();
        if (id + 1) * SLOTS > MASK as usize {
            page.free >>= 1;
        }
        self.pages.push(page);
        self.available.push(id);
        id
    }

    fn insert(&mut self, value: T) -> u32 {
        let id = self
            .available
            .last()
            .copied()
            .unwrap_or_else(|| self.grow());
        let page = &mut self.pages[id];
        let slot = page.free.trailing_zeros() as usize;
        page.install(slot, value);
        if page.free == 0 {
            self.available.pop();
        }
        Self::key(id, slot, page.generations[slot])
    }

    fn restore(&mut self, key: u32, value: T) {
        let (id, slot, generation) = Self::locate(key).expect("invalid host key");
        while self.pages.len() <= id {
            self.grow();
        }
        let page = &mut self.pages[id];
        assert!(
            page.free & (1 << slot) != 0 && page.generations[slot] == 0,
            "restore requires a fresh slot"
        );
        page.generations[slot] = generation;
        page.install(slot, value);
        if page.free == 0 {
            let pos = self.available.iter().position(|&p| p == id).unwrap();
            self.available.swap_remove(pos);
        }
    }

    fn remove(&mut self, key: u32) -> Option<T> {
        let (id, slot, generation) = Self::locate(key)?;
        let page = self.pages.get_mut(id)?;
        if page.generations[slot] != generation {
            return None;
        }
        let value = page.values.get_mut(slot)?.take()?;
        page.occupied -= 1;
        if let Some(next) = generation.checked_add(1) {
            page.generations[slot] = next;
            if page.free == 0 {
                self.available.push(id);
            }
            page.free |= 1 << slot;
        }
        // Keep the first page warm across small collections.
        if page.occupied == 0 && (id != 0 || page.free == 0) {
            page.values = Box::default();
        }
        Some(value)
    }
}

/// The type of the owning cell selects its arena. No per-slot type erasure.
#[derive(Default)]
pub struct HostRefTable {
    arenas: Vec<Box<dyn Any>>,
    live: usize,
}

impl HostRefTable {
    fn arena<T: 'static>(&mut self) -> &mut Arena<T> {
        let id = self
            .arenas
            .iter()
            .position(|a| a.is::<Arena<T>>())
            .unwrap_or_else(|| {
                self.arenas.push(Box::new(Arena::<T> {
                    pages: Vec::new(),
                    available: Vec::new(),
                }));
                self.arenas.len() - 1
            });
        self.arenas[id].downcast_mut().unwrap()
    }

    /// Transfer ownership to the isolate.
    pub fn insert<T: 'static>(&mut self, value: T) -> u32 {
        let key = self.arena().insert(value);
        self.live += 1;
        key
    }

    /// Borrow a live payload of the requested type.
    pub fn get<T: 'static>(&self, key: u32) -> Option<&T> {
        let (id, slot, generation) = Arena::<T>::locate(key)?;
        let arena = self
            .arenas
            .iter()
            .find_map(|a| a.downcast_ref::<Arena<T>>())?;
        let page = arena.pages.get(id)?;
        if page.generations[slot] != generation {
            return None;
        }
        page.values.get(slot)?.as_ref()
    }

    /// Invalidate the key before running user drop glue.
    pub fn release<T: 'static>(&mut self, key: u32) {
        if let Some(arena) = self
            .arenas
            .iter_mut()
            .find_map(|a| a.downcast_mut::<Arena<T>>())
            && let Some(value) = arena.remove(key)
        {
            self.live -= 1;
            drop(value);
        }
    }

    /// Snapshot only this payload family in physical slot order.
    pub fn entries<T: 'static>(&self) -> impl Iterator<Item = (u32, &T)> {
        self.arenas
            .iter()
            .filter_map(|a| a.downcast_ref::<Arena<T>>())
            .flat_map(|a| a.pages.iter().enumerate())
            .flat_map(|(id, page)| {
                page.values
                    .iter()
                    .enumerate()
                    .filter_map(move |(slot, value)| {
                        Some((
                            Arena::<T>::key(id, slot, page.generations[slot]),
                            value.as_ref()?,
                        ))
                    })
            })
    }

    /// Restore a captured key, including its generation.
    pub fn insert_at<T: 'static>(&mut self, key: u32, value: T) {
        self.arena().restore(key, value);
        self.live += 1;
    }

    /// Occupied slots across all families.
    pub fn len(&self) -> usize {
        self.live
    }

    /// Whether the isolate owns any payloads.
    pub fn is_empty(&self) -> bool {
        self.live == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::rc::Rc;

    #[test]
    fn moving_and_promoting_the_owner_keeps_one_thread_local_payload() {
        use crate::{
            BodyTracer, EmptyRoots, GcHeap, HandleScope, SafeTraceable, trace::ReleaseHostRefs,
        };
        struct Owner(u32);
        impl SafeTraceable for Owner {
            const TYPE_TAG: u8 = 0x89;
            fn trace_slots_safe(&mut self, _: &mut BodyTracer<'_>) {}
        }
        impl ReleaseHostRefs for Owner {
            fn release_host_refs(&mut self, table: HostSlots<'_>) {
                table.release::<Rc<str>>(self.0);
            }
        }
        let mut heap = GcHeap::new().unwrap();
        heap.set_gc_stress(0, false);
        let text = Rc::<str>::from("owned by the isolate");
        let key = heap.intern_host_ref::<Owner>(text.clone());
        let address = std::ptr::from_ref(heap.host_refs().get::<Rc<str>>(key).unwrap());
        {
            let scope = HandleScope::new(heap.handle_stack());
            let root = scope.alloc(&mut heap, Owner(key)).unwrap();
            for young in [true, false] {
                let before = root.borrow(&heap).offset();
                heap.collect_minor(EmptyRoots).unwrap();
                let owner = root.borrow(&heap);
                assert_ne!(owner.offset(), before);
                assert_eq!(owner.is_young(), young);
                assert_eq!(owner.read(|body| body.0), key);
                assert_eq!(
                    address,
                    std::ptr::from_ref(heap.host_refs().get::<Rc<str>>(key).unwrap())
                );
                assert_eq!(Rc::strong_count(&text), 2);
            }
        }
        heap.collect_full(&mut |_| {}).unwrap();
        assert!(heap.host_refs().is_empty());
        assert_eq!(Rc::strong_count(&text), 1);
    }

    #[test]
    fn heterogeneous_keys_reject_reuse_and_select_only_their_own_arena() {
        struct Owner(ErasedPageKey);
        impl crate::SafeTraceable for Owner {
            const TYPE_TAG: u8 = 0x89;
            fn trace_slots_safe(&mut self, _: &mut crate::BodyTracer<'_>) {}
        }
        impl crate::trace::ReleaseHostRefs for Owner {
            fn release_host_refs(&mut self, slots: HostSlots<'_>) {
                self.0.release(slots);
            }
        }
        let mut heap = crate::GcHeap::new().unwrap();
        let old = ErasedPageKey::reserve::<Owner, _>(&mut heap, 41u32);
        let other = ErasedPageKey::reserve::<Owner, _>(&mut heap, 18u64);
        assert_eq!(old.key, other.key);
        old.release(heap.host_refs_mut());
        let new = ErasedPageKey::reserve::<Owner, _>(&mut heap, 7u32);
        assert!(old.get(heap.host_refs()).is_none());
        assert!(old.get_mut(heap.host_refs_mut()).is_none());
        old.release(heap.host_refs_mut());
        *new.get_mut(heap.host_refs_mut())
            .unwrap()
            .downcast_mut::<u32>()
            .unwrap() += 1;
        assert_eq!(
            new.get(heap.host_refs()).unwrap().downcast_ref::<u32>(),
            Some(&8)
        );
        assert_eq!(
            other.get(heap.host_refs()).unwrap().downcast_ref::<u64>(),
            Some(&18)
        );
        new.release(heap.host_refs_mut());
        other.release(heap.host_refs_mut());
        assert!(heap.host_refs().is_empty());
    }

    #[test]
    fn stable_pages_and_stale_keys_across_reuse_and_restore() {
        let mut table = HostRefTable::default();
        let first = table.insert(42u64);
        let address = std::ptr::from_ref(table.get::<u64>(first).unwrap());
        for n in 1..SLOTS * 5 {
            table.insert(n as u64);
        }
        assert_eq!(
            address,
            std::ptr::from_ref(table.get::<u64>(first).unwrap())
        );
        table.release::<u64>(first);
        let next = table.insert(99u64);
        assert_eq!(next & MASK, first & MASK);
        assert_ne!(next, first);
        assert!(table.get::<u64>(first).is_none());
        table.release::<u64>(first);
        assert_eq!(table.get(next), Some(&99u64));
        let mut restored = HostRefTable::default();
        for (key, value) in table.entries::<u64>() {
            restored.insert_at(key, *value);
        }
        assert_eq!(restored.len(), table.len());
        assert_eq!(restored.get(next), Some(&99u64));
        assert!(restored.get::<u64>(first).is_none());
        assert_eq!(restored.insert(0u64), (SLOTS * 5 + 1) as u32);
    }

    #[test]
    fn exhausted_slot_never_wraps_and_local_values_drop_once() {
        let owner = Rc::new(());
        let mut table = HostRefTable::default();
        for generation in 0..=u8::MAX {
            let key = table.insert(owner.clone());
            assert_eq!(key, Arena::<Rc<()>>::key(0, 0, generation));
            table.release::<Rc<()>>(key);
            table.release::<Rc<()>>(key);
            assert!(table.is_empty());
            assert_eq!(Rc::strong_count(&owner), 1);
        }
        assert_eq!(table.insert(owner.clone()), 2);
        drop(table);
        assert_eq!(Rc::strong_count(&owner), 1);
    }

    #[test]
    fn sparse_restore_does_not_resurrect_released_keys() {
        let mut table = HostRefTable::default();
        table.insert_at(130, 7u64);
        table.insert_at(1, 9u64);
        table.release::<u64>(130);
        let arena = table.arena::<u64>();
        assert!(arena.pages[1].values.is_empty());
        assert!(arena.pages[2].values.is_empty());
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                table.insert_at(130, 8u64);
            }))
            .is_err()
        );
        assert_eq!(table.len(), 1);
        assert_eq!(table.get(1), Some(&9u64));
        assert!(table.get::<u64>(130).is_none());
    }
}
