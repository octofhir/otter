//! Ordered registry of weak collections, references and finalization tables.
//!
//! # Contents
//! - [EphemeronRegistry] owns the complete ordered list for fixpoint walks.
//! - [Families] provides typed sublists to post-mark observers.
//!
//! # Invariants
//! Entries are weak observations. Every body participates in the nursery
//! fixpoint, including individually clearable weak references. A single
//! family borrows its sublist directly from the ordered list. Only mixed
//! registries need secondary indexes. Rebuild their views only after all
//! unresolved weak edges have converged.
//!
//! # See also
//! - [crate::finalize] compacts the secondary indexes in registration order.

#![forbid(unsafe_code)]

use crate::WeakKind;
use crate::compressed::RawGc;
use crate::finalize::WeakFinalizationRegistry;

#[derive(Debug)]
enum Families {
    Single(WeakKind),
    Mixed(WeakFinalizationRegistry),
}

impl Default for Families {
    fn default() -> Self {
        Self::Single(WeakKind::Ephemeron)
    }
}

/// Per-heap weak tables, in allocation order.
#[derive(Debug, Default)]
pub struct EphemeronRegistry {
    tables: Vec<RawGc>,
    families: Families,
}

impl EphemeronRegistry {
    pub(crate) fn register(&mut self, kind: WeakKind, table: RawGc) {
        debug_assert!(!table.is_null());
        if let Families::Single(previous) = self.families {
            if self.tables.is_empty() {
                self.families = Families::Single(kind);
            } else if previous != kind {
                self.families = Families::Mixed(WeakFinalizationRegistry::from_prefix(
                    previous,
                    &self.tables,
                ));
            }
        }
        if let Families::Mixed(indexes) = &mut self.families {
            indexes.register(kind, table);
        }
        self.tables.push(table);
    }

    pub(crate) fn tables(&self) -> &[RawGc] {
        &self.tables
    }

    pub(crate) fn weak_refs(&self) -> &[RawGc] {
        match &self.families {
            Families::Single(WeakKind::WeakRef) => &self.tables,
            Families::Single(_) => &[],
            Families::Mixed(indexes) => indexes.weak_refs(),
        }
    }

    pub(crate) fn finalization_registries(&self) -> &[RawGc] {
        match &self.families {
            Families::Single(WeakKind::FinalizationRegistry) => &self.tables,
            Families::Single(_) => &[],
            Families::Mixed(indexes) => indexes.finalization_registries(),
        }
    }

    /// All indexes are ordered subsets of tables. Equal lengths imply
    /// identical lists once both passes have finished pruning.
    fn compact_indexes(&mut self) {
        let Families::Mixed(indexes) = &self.families else {
            return;
        };
        let kind = if indexes.is_empty() {
            WeakKind::Ephemeron
        } else if indexes.weak_ref_count() == self.len() {
            WeakKind::WeakRef
        } else if indexes.finalization_registry_count() == self.len() {
            WeakKind::FinalizationRegistry
        } else {
            return;
        };
        self.families = Families::Single(kind);
    }

    /// Retain only tables still live after the mark phase.
    pub fn retain_marked(&mut self, mut is_marked: impl FnMut(RawGc) -> bool) {
        self.tables.retain(|raw| is_marked(*raw));
        if let Families::Mixed(indexes) = &mut self.families {
            indexes.retain_marked(is_marked);
            self.compact_indexes();
        }
    }

    pub(crate) fn handles_mut(&mut self) -> &mut [RawGc] {
        &mut self.tables
    }

    /// Only the final fixpoint pass may remove unresolved entries.
    pub(crate) fn relocate(&mut self, resolve: impl FnMut(RawGc) -> Option<RawGc>) {
        crate::finalize::relocate_live(&mut self.tables, resolve);
    }

    /// Run after the fixpoint even when no keys needed pruning. Secondary
    /// lists still contain the original offsets in that case.
    pub(crate) fn finish_relocation(&mut self, resolve: impl FnMut(RawGc) -> Option<RawGc>) {
        if let Families::Mixed(indexes) = &mut self.families {
            indexes.relocate(resolve);
            self.compact_indexes();
        }
    }

    /// Number of registered tables.
    #[must_use]
    pub fn len(&self) -> usize {
        self.tables.len()
    }

    /// Whether the registry is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.tables.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use WeakKind::{Ephemeron, FinalizationRegistry, WeakRef};

    #[test]
    fn single_family_views_share_storage_before_and_after_mixed_collections() {
        let mut tables = EphemeronRegistry::default();
        let [a, b, c, d] = [8, 16, 24, 32].map(RawGc);
        tables.register(WeakRef, a);
        tables.register(WeakRef, b);
        assert_eq!(tables.weak_refs().as_ptr(), tables.tables().as_ptr());
        tables.register(FinalizationRegistry, c);
        tables.register(Ephemeron, d);
        assert_eq!(tables.tables(), &[a, b, c, d]);
        assert_eq!(tables.weak_refs(), &[a, b]);
        assert_eq!(tables.finalization_registries(), &[c]);
        let move_only_registry = |raw| (raw == c).then_some(RawGc(40));
        tables.relocate(move_only_registry);
        tables.finish_relocation(move_only_registry);
        assert_eq!(tables.finalization_registries(), &[RawGc(40)]);
        assert_eq!(
            tables.finalization_registries().as_ptr(),
            tables.tables().as_ptr()
        );
        tables.register(WeakRef, a);
        tables.retain_marked(|raw| raw == a);
        assert_eq!(tables.weak_refs(), &[a]);
        assert_eq!(tables.weak_refs().as_ptr(), tables.tables().as_ptr());
        tables.retain_marked(|_| false);
        tables.register(Ephemeron, b);
        assert!(tables.weak_refs().is_empty());
        assert!(tables.finalization_registries().is_empty());
        assert_eq!(tables.tables(), &[b]);
    }
}
