//! Dense storage for independently released collector roots.
//!
//! # Contents
//! - [RootStorage] separates read-only marking from exclusive evacuation.
//! - [RootArena] keeps live values contiguous and both indices in the slot table.
//! - Session reset invalidates old keys before reusing small buffers.
//! - [RootKey] names one occupancy in one [RootArenaId].
//!
//! # Invariants
//! - A slot points either into the dense records or to the next free slot.
//!   A removed slot cannot resolve even before it is reused.
//! - For each live dense index i, slots[i].owner identifies its stable slot.
//!   The owner column is independent of slot occupancy. A retired slot can
//!   still hold a reverse link. Tracing reads only the packed values.
//! - Exhausted generations retire permanently. Zero is reserved for absent
//!   arena identities so optional keys have the same size as active keys.
//!
//! # See also
//! - [crate::handle] for stack-ordered scopes.

#![forbid(unsafe_code)]

use std::num::NonZeroU64;
use std::sync::atomic::{AtomicU64, Ordering};

/// Roots owned by a heap or a published frame queue. Both strong passes
/// enumerate the same live edges without allocating or reentering the heap.
pub trait RootStorage: std::any::Any {
    /// Prepare observations before a collection boundary. Only the top-level
    /// isolate store receives this hook. Do not retain or reenter the heap.
    fn prepare_collection(&self, _heap: &crate::GcHeap) {}

    /// Discard weak cache entries after marking, before reclaiming any cells.
    /// Like preparation, this runs only on the top-level isolate store.
    fn sweep_weak(&self, _heap: &crate::GcHeap) {}

    /// Rewrite or clear weak observations after the strong and ephemeron
    /// fixpoint, before recycling nursery or old-space addresses. Only the
    /// isolate store receives this hook. The resolver never marks a target.
    fn process_weak(
        &self,
        _resolve: &mut dyn FnMut(crate::compressed::RawGc) -> Option<crate::compressed::RawGc>,
    ) {
    }

    /// Report every non-null edge by value.
    fn mark(&self, visit: &mut dyn FnMut(crate::GcEdge));
    /// Rewrite the corresponding slots during nursery evacuation.
    fn relocate(&mut self, pass: &mut crate::RootRelocator<'_>);
}

impl<T: ?Sized + 'static> RootStorage for crate::Gc<T> {
    #[inline]
    fn mark(&self, visit: &mut dyn FnMut(crate::GcEdge)) {
        if let Some(edge) = crate::GcEdge::from_gc(*self) {
            visit(edge);
        }
    }

    #[inline]
    fn relocate(&mut self, pass: &mut crate::RootRelocator<'_>) {
        self.relocate_root(pass);
    }
}

impl<T: RootStorage> RootStorage for RootArena<T> {
    fn mark(&self, visit: &mut dyn FnMut(crate::GcEdge)) {
        for value in &self.records {
            value.mark(visit);
        }
    }

    fn relocate(&mut self, pass: &mut crate::RootRelocator<'_>) {
        for value in &mut self.records {
            value.relocate(pass);
        }
    }
}

/// Process-local identity. A restored isolate has its own root arena.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RootArenaId(NonZeroU64);

/// Stable key with no pointer into the underlying store.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RootKey {
    owner: RootArenaId,
    slot: u32,
    generation: u32,
}

impl RootKey {
    /// Diagnostic slot number. Insufficient to reconstruct a key.
    pub const fn index(self) -> u32 {
        self.slot
    }
    /// Diagnostic reuse counter.
    pub const fn generation(self) -> u32 {
        self.generation
    }
}

const END: u32 = u32::MAX;

#[derive(Debug)]
struct Slot {
    generation: u32,
    // On free, the generation changes before this becomes a free-list link.
    index: u32,
    // Indexed by dense position, independently of generation and index.
    // Keeping this word here avoids padding every eight-byte root.
    owner: u32,
}

/// Reusable root slots with constant-time lookup, insertion (amortized)
/// and release. Record traversal costs O(live roots).
#[derive(Debug)]
pub struct RootArena<T> {
    id: RootArenaId,
    slots: Vec<Slot>,
    records: Vec<T>,
    free: u32,
}

impl RootArenaId {
    fn fresh() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = NEXT
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .expect("root arena identity exhausted");
        Self(NonZeroU64::new(id).expect("arena identity starts at one"))
    }
}

impl<T> Default for RootArena<T> {
    fn default() -> Self {
        Self {
            id: RootArenaId::fresh(),
            slots: Vec::new(),
            records: Vec::new(),
            free: END,
        }
    }
}

impl<T> RootArena<T> {
    /// Discard even forgotten keys. Never let a fresh slot inherit the
    /// previous arena's identity, including when both buffers are reused.
    /// A dormant session retains at most 4 KiB of capacity per arena.
    pub(crate) fn reset_session(&mut self) {
        if self.slots.is_empty() {
            return;
        }
        let bytes =
            self.slots.capacity() * size_of::<Slot>() + self.records.capacity() * size_of::<T>();
        if bytes > 4096 {
            *self = Self::default();
        } else {
            self.id = RootArenaId::fresh();
            self.slots.clear();
            self.records.clear();
            self.free = END;
        }
    }

    /// Stable identity across growth and relocation.
    pub fn id(&self) -> RootArenaId {
        self.id
    }

    /// Insert a live root.
    pub fn insert(&mut self, value: T) -> RootKey {
        let slot = if self.free == END {
            assert!(
                self.slots.len() < END as usize,
                "root slot capacity exceeded"
            );
            let slot = self.slots.len() as u32;
            self.slots.push(Slot {
                generation: 1,
                index: END,
                owner: END,
            });
            slot
        } else {
            let slot = self.free;
            self.free = self.slots[slot as usize].index;
            slot
        };
        let index = self.records.len();
        self.slots[index].owner = slot;
        let meta = &mut self.slots[slot as usize];
        meta.index = index as u32;
        self.records.push(value);
        RootKey {
            owner: self.id,
            slot,
            generation: meta.generation,
        }
    }

    fn position(&self, key: RootKey) -> Option<usize> {
        if key.owner != self.id {
            return None;
        }
        let slot = self.slots.get(key.slot as usize)?;
        (slot.generation == key.generation && slot.index != END).then_some(slot.index as usize)
    }

    /// Resolve a live key from this arena.
    pub fn get(&self, key: RootKey) -> Option<&T> {
        self.records.get(self.position(key)?)
    }

    /// Invalidate this key and return its former value.
    pub fn remove(&mut self, key: RootKey) -> Option<T> {
        let index = self.position(key)?;
        let removed = self.records.swap_remove(index);
        let last = self.records.len();
        if index != last {
            // The former last value moved into the removed value's position.
            let moved = self.slots[last].owner;
            self.slots[index].owner = moved;
            self.slots[moved as usize].index = index as u32;
        }
        let slot = &mut self.slots[key.slot as usize];
        if let Some(next) = slot.generation.checked_add(1) {
            slot.generation = next;
            slot.index = self.free;
            self.free = key.slot;
        } else {
            slot.index = END;
        }
        Some(removed)
    }

    /// Borrow the live roots without inspecting any free slots.
    pub fn values(&self) -> impl ExactSizeIterator<Item = &T> {
        self.records.iter()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_reset_reuses_small_buffers_without_reusing_keys() {
        let mut arena = RootArena::default();
        let forgotten = arena.insert(1);
        let buffer = arena.records.as_ptr();
        arena.reset_session();
        let next = arena.insert(2);
        assert_eq!(buffer, arena.records.as_ptr());
        assert_eq!(forgotten.index(), next.index());
        assert!(arena.get(forgotten).is_none());
        assert_eq!(arena.get(next), Some(&2));
        for i in 0..1024 {
            arena.insert(i);
        }
        arena.reset_session();
        assert_eq!(arena.slots.capacity(), 0);
        assert_eq!(arena.records.capacity(), 0);
    }

    #[test]
    fn packed_values_keep_reverse_links_through_retirement_and_reuse() {
        assert_eq!(size_of::<Slot>(), 12);
        assert_eq!(size_of::<Option<RootKey>>(), size_of::<RootKey>());
        let mut arena = RootArena::default();
        let mut keys = (0u64..128).map(|n| arena.insert(n)).collect::<Vec<_>>();
        assert_eq!(std::mem::size_of_val(arena.records.as_slice()), 128 * 8);
        // Retire the stable slot that must still track dense position zero.
        arena.slots[0].generation = u32::MAX;
        keys[0].generation = u32::MAX;
        assert_eq!(arena.remove(keys[0]), Some(0));
        for i in (1..128).step_by(2) {
            assert_eq!(arena.remove(keys[i]), Some(i as u64));
        }
        for i in (1..128).step_by(2) {
            let old = keys[i];
            keys[i] = arena.insert(i as u64);
            assert!(arena.get(old).is_none());
            assert_ne!(keys[i].index(), 0);
        }
        for (i, &key) in keys.iter().enumerate().skip(1).rev() {
            assert_eq!(arena.remove(key), Some(i as u64));
        }
        assert_eq!(arena.values().len(), 0);
    }

    #[test]
    fn sparse_release_keeps_dense_keys_and_rejects_foreign_and_retired_keys() {
        let mut arena = RootArena::default();
        let keys: Vec<_> = (0..1024).map(|i| arena.insert(i)).collect();
        let foreign = RootArena::default().insert(42);
        assert_eq!(arena.remove(foreign), None);
        for (i, &key) in keys.iter().enumerate().filter(|(i, _)| i % 17 != 0) {
            assert_eq!(arena.remove(key), Some(i));
            assert_eq!(arena.remove(key), None);
        }
        assert_eq!(arena.values().len(), 61);
        for i in (0..1024).step_by(17) {
            assert_eq!(arena.get(keys[i]), Some(&i));
        }
        arena.slots[0].generation = u32::MAX;
        let last = RootKey {
            generation: u32::MAX,
            ..keys[0]
        };
        assert_eq!(arena.remove(last), Some(0));
        assert_eq!(arena.get(last), None);
        assert_ne!(arena.insert(77).index(), 0);
    }
}
