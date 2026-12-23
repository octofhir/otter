//! Dense storage for independently released collector roots.
//!
//! # Contents
//! - [RootStorage] separates read-only marking from exclusive evacuation.
//! - [RootArena] owns live records and stable slot metadata.
//! - [RootKey] names one occupancy in one [RootArenaId].
//!
//! # Invariants
//! - A slot points either into the dense records or to the next free slot.
//!   A removed slot cannot resolve even before it is reused.
//! - Removing a record repairs the moved record's reverse link. No address
//!   escapes the arena borrow. Tracing visits only live records in unspecified order.
//! - Exhausted generations retire permanently. Neither identity wraps.
//!
//! # See also
//! - [crate::handle] for stack-ordered scopes.

#![forbid(unsafe_code)]

use std::sync::atomic::{AtomicU64, Ordering};

/// Strong roots owned by a heap or a published frame queue. Both passes
/// enumerate the same live edges without allocating or reentering the heap.
pub trait RootStorage: std::any::Any {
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
        for record in &self.records {
            record.value.mark(visit);
        }
    }

    fn relocate(&mut self, pass: &mut crate::RootRelocator<'_>) {
        for record in &mut self.records {
            record.value.relocate(pass);
        }
    }
}

/// Process-local identity. A restored isolate has its own root arena.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RootArenaId(u64);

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
}

#[derive(Debug)]
struct Record<T> {
    slot: u32,
    value: T,
}

/// Reusable root slots with constant-time lookup, insertion (amortized)
/// and release. Record traversal costs O(live roots).
#[derive(Debug)]
pub struct RootArena<T> {
    id: RootArenaId,
    slots: Vec<Slot>,
    records: Vec<Record<T>>,
    free: u32,
}

impl<T> Default for RootArena<T> {
    fn default() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = NEXT
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .expect("root arena identity exhausted");
        Self {
            id: RootArenaId(id),
            slots: Vec::new(),
            records: Vec::new(),
            free: END,
        }
    }
}

impl<T> RootArena<T> {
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
            });
            slot
        } else {
            let slot = self.free;
            self.free = self.slots[slot as usize].index;
            slot
        };
        let meta = &mut self.slots[slot as usize];
        meta.index = self.records.len() as u32;
        self.records.push(Record { slot, value });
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
        Some(&self.records[self.position(key)?].value)
    }

    /// Invalidate this key and return its former value.
    pub fn remove(&mut self, key: RootKey) -> Option<T> {
        let index = self.position(key)?;
        let removed = self.records.swap_remove(index);
        if let Some(moved) = self.records.get(index) {
            self.slots[moved.slot as usize].index = index as u32;
        }
        let slot = &mut self.slots[key.slot as usize];
        if let Some(next) = slot.generation.checked_add(1) {
            slot.generation = next;
            slot.index = self.free;
            self.free = key.slot;
        } else {
            slot.index = END;
        }
        Some(removed.value)
    }

    /// Borrow the live roots without inspecting any free slots.
    pub fn values(&self) -> impl ExactSizeIterator<Item = &T> {
        self.records.iter().map(|record| &record.value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
