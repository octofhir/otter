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
//! - The table stores only VM [`Value`] roots and lives on the isolate.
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

use crate::gc_trace::RootCell;
use crate::{JsWeakRef, Value, weak_refs};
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
enum PersistentRootValue {
    Strong(RootCell<Value>),
    Weak(RootCell<Value>),
}

impl PersistentRootValue {
    fn resolve(&self, heap: &otter_gc::GcHeap) -> Option<Value> {
        match self {
            Self::Strong(value) => Some(value.get()),
            Self::Weak(cell) => {
                let weak_ref = cell
                    .get()
                    .as_weak_ref()
                    .expect("weak root contains a WeakRef cell");
                let value = weak_refs::weak_ref_deref(weak_ref, heap);
                (!value.is_undefined()).then_some(value)
            }
        }
    }
}

/// Per-isolate persistent root table.
#[derive(Debug)]
pub(crate) struct PersistentRoots {
    entries: RootArena<PersistentRootValue>,
}

impl PersistentRoots {
    pub fn new() -> Self {
        Self {
            entries: RootArena::default(),
        }
    }

    pub(crate) fn owner(&self) -> RootArenaId {
        self.entries.id()
    }

    pub fn insert(&mut self, value: Value) -> PersistentRootId {
        PersistentRootId(
            self.entries
                .insert(PersistentRootValue::Strong(RootCell::new(value))),
        )
    }

    /// Insert a collector-managed weak cell and return its root id.
    ///
    /// The cell itself remains rooted so its target slot can be forwarded or
    /// cleared by moving/full GC. The target is not made strongly reachable.
    pub fn insert_weak(&mut self, weak_ref: JsWeakRef) -> PersistentRootId {
        PersistentRootId(self.entries.insert(PersistentRootValue::Weak(RootCell::new(
            Value::weak_ref(weak_ref),
        ))))
    }

    pub fn get(&self, id: PersistentRootId, heap: &otter_gc::GcHeap) -> Option<Value> {
        self.entries.get(id.0)?.resolve(heap)
    }

    pub fn remove(&mut self, id: PersistentRootId, heap: &otter_gc::GcHeap) -> Option<Value> {
        self.entries.remove(id.0)?.resolve(heap)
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
                crate::code_liveness::visit_value(&value.get(), visitor);
            }
        }
    }

    pub(crate) fn trace_gc_slots(&self, visitor: &mut dyn FnMut(*mut otter_gc::raw::RawGc)) {
        for entry in self.entries.values() {
            let (PersistentRootValue::Strong(value) | PersistentRootValue::Weak(value)) = entry;
            value.trace(visitor);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::NumberValue;

    #[test]
    fn persistent_roots_reject_stale_reused_keys() {
        let mut roots = PersistentRoots::new();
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

        assert!(roots.remove(first, &heap).is_some());
        assert!(roots.get(first, &heap).is_none());
        assert_eq!(roots.len(), 1);

        let reused = roots.insert(Value::number(NumberValue::from_i32(3)));
        assert_eq!(reused.index(), first.index());
        assert_ne!(reused, first);
        assert!(roots.get(first, &heap).is_none());
        assert!(roots.remove(first, &heap).is_none());
        assert_eq!(
            roots
                .get(reused, &heap)
                .and_then(Value::as_number)
                .unwrap()
                .as_f64(),
            3.0
        );
        assert!(roots.remove(second, &heap).is_some());
        assert!(roots.remove(reused, &heap).is_some());
        assert!(roots.is_empty());
    }
}
