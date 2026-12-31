//! Generic persistent roots for host-owned resources.
//!
//! Host integrations sometimes need to keep a JavaScript callback or helper
//! object alive after the native function returns, while the actual host state
//! remains ordinary Rust data. This table gives those integrations opaque root
//! ids instead of letting them store [`Value`] in host objects.
//!
//! # Contents
//! - [`PersistentRootId`] - generational key stored by host resources.
//! - [`PersistentRoots`] - per-isolate strong/weak root table with free-list reuse.
//!
//! # Invariants
//! - The heap owns strong [`Value`] roots and typed [`JsWeakRef`] cells.
//! - Host data stores ids, never raw [`Value`] handles.
//! - Each table has a fresh owner identity, including nested temporary tables.
//!   Keys resolve only in their issuing table.
//! - A stale key can never read or remove a root that later reused its slot.
//! - Weak entries strongly retain only their `WeakRef` cell; its target follows
//!   the collector's normal weak-reference clearing rules.
//! - Callers should still remove roots when the host resource closes.
//!
//! # See also
//! - [`crate::timers`] for callback-specific traced state.

#![forbid(unsafe_code)]

use crate::{JsWeakRef, Value, weak_refs};
use otter_gc::RootStorage;
use otter_gc::root_arena::{RootArena, RootArenaId, RootKey};

/// Opaque generational persistent-root key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PersistentRootId(RootKey);

impl PersistentRootId {
    /// Slot index for diagnostics. It is not sufficient to reconstruct a key.
    #[must_use]
    pub const fn index(self) -> u64 {
        self.0.index() as u64
    }

    /// Generation for diagnostics and owned host DTOs.
    #[must_use]
    pub const fn generation(self) -> u64 {
        self.0.generation() as u64
    }
}

#[derive(Debug)]
pub(crate) enum PersistentRootValue {
    Strong(Value),
    Weak(JsWeakRef),
}

impl PersistentRootValue {
    pub(crate) fn resolve(&self, heap: &otter_gc::GcHeap) -> Option<Value> {
        match self {
            Self::Strong(value) => Some(*value),
            Self::Weak(cell) => {
                let value = weak_refs::weak_ref_deref(*cell, heap);
                (!value.is_undefined()).then_some(value)
            }
        }
    }
}

/// Per-isolate persistent root table.
#[derive(Debug, Default)]
pub(crate) struct PersistentRoots {
    entries: RootArena<PersistentRootValue>,
}

impl PersistentRoots {
    pub(crate) fn owner(&self) -> RootArenaId {
        self.entries.id()
    }

    pub fn insert(&mut self, value: Value) -> PersistentRootId {
        PersistentRootId(self.entries.insert(PersistentRootValue::Strong(value)))
    }

    /// Insert a collector-managed weak cell and return its root id.
    ///
    /// The cell itself remains rooted so its target slot can be forwarded or
    /// cleared by moving/full GC. The target is not made strongly reachable.
    pub fn insert_weak(&mut self, weak_ref: JsWeakRef) -> PersistentRootId {
        PersistentRootId(self.entries.insert(PersistentRootValue::Weak(weak_ref)))
    }

    pub fn get(&self, id: PersistentRootId, heap: &otter_gc::GcHeap) -> Option<Value> {
        self.entries.get(id.0)?.resolve(heap)
    }

    pub(crate) fn remove(&mut self, id: PersistentRootId) -> Option<PersistentRootValue> {
        self.entries.remove(id.0)
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.values().len()
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub(crate) fn visit_function_ids(&self, visitor: &mut dyn FnMut(u32)) {
        for entry in self.entries.values() {
            if let PersistentRootValue::Strong(value) = entry {
                crate::code_liveness::visit_value(value, visitor);
            }
        }
    }
}

impl RootStorage for PersistentRootValue {
    fn mark(&self, visit: &mut dyn FnMut(otter_gc::GcEdge)) {
        match self {
            Self::Strong(value) => value.mark(visit),
            Self::Weak(cell) => cell.mark(visit),
        }
    }
    fn relocate(&mut self, pass: &mut otter_gc::RootRelocator<'_>) {
        match self {
            Self::Strong(value) => value.relocate(pass),
            Self::Weak(cell) => cell.relocate_root(pass),
        }
    }
}

impl RootStorage for PersistentRoots {
    fn mark(&self, visit: &mut dyn FnMut(otter_gc::GcEdge)) {
        self.entries.mark(visit);
    }
    fn relocate(&mut self, pass: &mut otter_gc::RootRelocator<'_>) {
        self.entries.relocate(pass);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::NumberValue;

    #[test]
    fn host_and_nested_pending_tables_relocate_without_a_runtime_registration() {
        use crate::gc_trace::HeapRoots;
        let mut heap = otter_gc::GcHeap::new().unwrap();
        heap.set_gc_stress(0, false);
        let object =
            crate::object::alloc_fixture_object_with_roots(&mut heap, &mut |_| {}).unwrap();
        let value = Value::object(object);
        let roots = heap.isolate_roots_mut::<HeapRoots>();
        let persistent = roots.persistent.insert(value);
        let outer = roots.begin_pending();
        let first = roots.pending_table(&outer).unwrap().insert(value);
        let inner = roots.begin_pending();
        let second = roots.pending_table(&inner).unwrap().insert(value);
        assert!(roots.pending_table(&outer).unwrap().get(second).is_none());
        assert!(!heap.has_extra_roots());
        heap.collect_minor(otter_gc::EmptyRoots).unwrap();
        let moved = HeapRoots::of(&heap)
            .persistent
            .get(persistent, &heap)
            .unwrap();
        assert_ne!(moved, value);
        let roots = heap.isolate_roots_mut::<HeapRoots>();
        assert_eq!(
            roots.pending_table(&inner).unwrap().get(second),
            Some(&moved)
        );
        roots.end_pending(&inner);
        let replacement = roots.begin_pending();
        assert!(roots.pending_table(&inner).is_none());
        assert!(
            roots
                .pending_table(&replacement)
                .unwrap()
                .get(second)
                .is_none()
        );
        roots.end_pending(&replacement);
        assert_eq!(
            roots.pending_table(&outer).unwrap().remove(first),
            Some(moved)
        );
        roots.end_pending(&outer);
        assert!(roots.pending.is_empty());
        heap.collect_full(&mut |_| {}).unwrap();
        let live = HeapRoots::of(&heap)
            .persistent
            .get(persistent, &heap)
            .unwrap();
        assert!(live.as_object().is_some());
    }

    #[test]
    fn persistent_roots_reject_stale_reused_keys() {
        let mut roots = PersistentRoots::default();
        let heap = otter_gc::GcHeap::new().expect("heap");
        assert!(roots.is_empty());

        let first = roots.insert(Value::number(NumberValue::from_i32(1)));
        let second = roots.insert(Value::number(NumberValue::from_i32(2)));
        assert_eq!(roots.len(), 2);
        assert_eq!(
            roots
                .get(first, &heap)
                .and_then(Value::as_number)
                .unwrap()
                .as_f64(),
            1.0
        );

        assert!(roots.remove(first).is_some());
        assert!(roots.get(first, &heap).is_none());
        assert_eq!(roots.len(), 1);

        let reused = roots.insert(Value::number(NumberValue::from_i32(3)));
        assert_eq!(reused.index(), first.index());
        assert_ne!(reused, first);
        assert!(roots.get(first, &heap).is_none());
        assert!(roots.remove(first).is_none());
        assert_eq!(
            roots
                .get(reused, &heap)
                .and_then(Value::as_number)
                .unwrap()
                .as_f64(),
            3.0
        );
        assert!(roots.remove(second).is_some());
        assert!(roots.remove(reused).is_some());
        assert!(roots.is_empty());
    }
}
