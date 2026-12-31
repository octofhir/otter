//! Weak-reference and finalization registry bookkeeping.
//!
//! The collector owns only type-erased handles here. JavaScript
//! semantics stay in `otter-vm`: after ordinary marking and
//! ephemeron fixpoint work, the VM walks these registered objects,
//! clears dead `WeakRef` targets, and enqueues
//! `FinalizationRegistry` cleanup jobs on its isolate-local
//! microtask queue. The GC never calls JS during raw sweep.
//!
//! # Contents
//!
//! - [`WeakFinalizationRegistry`] — mixed-family secondary indexes for
//!   `WeakRef` and `FinalizationRegistry` bodies.
//!
//! # Invariants
//!
//! - Registered handles are not strong roots. A single-family registry
//!   uses its ephemeron table list directly and never owns these indexes.
//! - A minor collection rewrites and prunes entries in one pass after
//!   ephemerons converge. Full sweep prunes against the final mark bits.
//! - Cleanup scheduling checks the live registry list directly. Once the
//!   last registry is pruned, subsequent collections skip cleanup again.
//!
//! # See also
//!
//! - <https://tc39.es/ecma262/#sec-weak-ref-objects>
//! - <https://tc39.es/ecma262/#sec-finalization-registry-objects>

#![forbid(unsafe_code)]

use crate::WeakKind;
use crate::compressed::RawGc;

/// Per-heap raw-handle registry for weak references and finalizers.
#[derive(Debug, Default)]
pub struct WeakFinalizationRegistry {
    weak_refs: Vec<RawGc>,
    finalization_registries: Vec<RawGc>,
}

impl WeakFinalizationRegistry {
    /// Materialize the existing single-family prefix before crossing over.
    pub(crate) fn from_prefix(kind: WeakKind, prefix: &[RawGc]) -> Self {
        let mut indexes = Self::default();
        match kind {
            WeakKind::Ephemeron => {}
            WeakKind::WeakRef => indexes.weak_refs.extend_from_slice(prefix),
            WeakKind::FinalizationRegistry => {
                indexes.finalization_registries.extend_from_slice(prefix)
            }
        }
        indexes
    }

    pub(crate) fn register(&mut self, kind: WeakKind, handle: RawGc) {
        match kind {
            WeakKind::Ephemeron => {}
            WeakKind::WeakRef => self.weak_refs.push(handle),
            WeakKind::FinalizationRegistry => self.finalization_registries.push(handle),
        }
    }

    /// Borrow live `WeakRef` body handles.
    #[must_use]
    pub fn weak_refs(&self) -> &[RawGc] {
        &self.weak_refs
    }

    /// Borrow live `FinalizationRegistry` body handles.
    #[must_use]
    pub fn finalization_registries(&self) -> &[RawGc] {
        &self.finalization_registries
    }

    /// Whether a finalization registry is still tracked.
    #[must_use]
    pub fn has_finalization_registries(&self) -> bool {
        !self.finalization_registries.is_empty()
    }

    /// Whether no weak-finalization handles are currently tracked.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.weak_refs.is_empty() && self.finalization_registries.is_empty()
    }

    /// Count registered `WeakRef` bodies.
    #[must_use]
    pub fn weak_ref_count(&self) -> usize {
        self.weak_refs.len()
    }

    /// Count registered `FinalizationRegistry` bodies.
    #[must_use]
    pub fn finalization_registry_count(&self) -> usize {
        self.finalization_registries.len()
    }

    /// Retain only handles still marked live in the current full-GC cycle.
    pub fn retain_marked(&mut self, mut is_marked: impl FnMut(RawGc) -> bool) {
        self.weak_refs.retain(|raw| is_marked(*raw));
        self.finalization_registries.retain(|raw| is_marked(*raw));
    }

    /// Compact each registry in insertion order, without publishing null slots.
    pub(crate) fn relocate(&mut self, mut resolve: impl FnMut(RawGc) -> Option<RawGc>) {
        relocate_live(&mut self.weak_refs, &mut resolve);
        relocate_live(&mut self.finalization_registries, resolve);
    }
}

/// The resolver observes reachability without turning a weak edge into a root.
/// The vector keeps its allocation for registrations after this collection.
pub(crate) fn relocate_live(
    handles: &mut Vec<RawGc>,
    mut resolve: impl FnMut(RawGc) -> Option<RawGc>,
) {
    handles.retain_mut(|slot| {
        let Some(target) = resolve(*slot) else {
            return false;
        };
        debug_assert!(!target.is_null());
        if target != *slot {
            *slot = target;
        }
        true
    });
}
