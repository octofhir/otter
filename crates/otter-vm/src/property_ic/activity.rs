//! Inspection of VM-served property operations.
//!
//! # Contents
//! - [Activity] records hits, pre-saturation misses and new or healed handlers.
//! - [PropertyIcStats] aggregates these events across live code blocks.
//!
//! # Invariants
//! Only the isolate mutator records events. Compiler readers can share a
//! slot but never increment a counter. A counter update cannot reenter
//! the VM, so relaxed loads and stores suffice. The counters never select
//! handlers, advance feedback epochs, or change native guards. Terminal
//! megamorphism contributes one disable even after weak pruning.
//!
//! # See also
//! [super::PropertyIcSlot] owns handler publication and cache state.

#![forbid(unsafe_code)]

use super::{PropertyIcKind, PropertyIcSlot};
use std::sync::atomic::{AtomicU32, Ordering};

/// Aggregate inline-cache counters for named property loads and stores.
/// Each site's hit, miss and install totals saturate at `u32::MAX` before
/// aggregation into the isolate's 64-bit totals.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PropertyIcStats {
    /// `LoadProperty` handler hits served by the VM.
    pub load_hits: u64,
    /// `LoadProperty` object receivers that missed or had no IC entry.
    pub load_misses: u64,
    /// `LoadProperty` IC entries installed or replaced.
    pub load_installs: u64,
    /// `LoadProperty` sites that became megamorphic.
    pub load_disables: u64,
    /// `StoreProperty` handler hits served by the VM.
    pub store_hits: u64,
    /// `StoreProperty` ordinary object receivers that missed or had no entry.
    pub store_misses: u64,
    /// `StoreProperty` IC entries installed or replaced.
    pub store_installs: u64,
    /// `StoreProperty` sites that became megamorphic.
    pub store_disables: u64,
}

impl PropertyIcStats {
    /// Add another counter set.
    pub(crate) fn add(&mut self, other: Self) {
        self.load_hits = self.load_hits.saturating_add(other.load_hits);
        self.load_misses = self.load_misses.saturating_add(other.load_misses);
        self.load_installs = self.load_installs.saturating_add(other.load_installs);
        self.load_disables = self.load_disables.saturating_add(other.load_disables);
        self.store_hits = self.store_hits.saturating_add(other.store_hits);
        self.store_misses = self.store_misses.saturating_add(other.store_misses);
        self.store_installs = self.store_installs.saturating_add(other.store_installs);
        self.store_disables = self.store_disables.saturating_add(other.store_disables);
    }
}

#[derive(Debug)]
pub(super) struct Activity {
    hits: AtomicU32,
    misses: AtomicU32,
    installs: AtomicU32,
}

impl Activity {
    pub(super) const fn new() -> Self {
        Self {
            hits: AtomicU32::new(0),
            misses: AtomicU32::new(0),
            installs: AtomicU32::new(0),
        }
    }

    #[inline]
    fn count(cell: &AtomicU32) {
        let next = cell.load(Ordering::Relaxed).saturating_add(1);
        cell.store(next, Ordering::Relaxed);
    }

    pub(super) fn install(&self) {
        Self::count(&self.installs);
    }
}

impl PropertyIcSlot {
    /// Count a VM-served hit without changing any compilation state.
    #[inline]
    pub(crate) fn record_hit(&self) {
        Activity::count(&self.activity.hits);
    }

    /// Return whether this miss belongs to the shared table.
    #[inline]
    pub(crate) fn record_miss(&self) -> bool {
        let shared = self.is_megamorphic();
        if !shared {
            Activity::count(&self.activity.misses);
        }
        shared
    }

    /// Counter snapshot attributed to the site's family.
    #[must_use]
    pub(crate) fn stats(&self) -> PropertyIcStats {
        let hits = u64::from(self.activity.hits.load(Ordering::Relaxed));
        let misses = u64::from(self.activity.misses.load(Ordering::Relaxed));
        let installs = u64::from(self.activity.installs.load(Ordering::Relaxed));
        // Megamorphic is terminal, so each slot contributes zero or one.
        let disables = u64::from(self.is_megamorphic());
        match self.kind() {
            PropertyIcKind::Load => PropertyIcStats {
                load_hits: hits,
                load_misses: misses,
                load_installs: installs,
                load_disables: disables,
                ..PropertyIcStats::default()
            },
            PropertyIcKind::Store => PropertyIcStats {
                store_hits: hits,
                store_misses: misses,
                store_installs: installs,
                store_disables: disables,
                ..PropertyIcStats::default()
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counters_saturate_without_mutating_site_state() {
        let slot = PropertyIcSlot::new(PropertyIcKind::Store, None);
        slot.activity.hits.store(u32::MAX - 1, Ordering::Relaxed);
        slot.record_hit();
        slot.record_hit();
        assert!(!slot.record_miss());
        assert_eq!(
            slot.stats(),
            PropertyIcStats {
                store_hits: u64::from(u32::MAX),
                store_misses: 1,
                ..PropertyIcStats::default()
            }
        );
        assert!(!slot.attempted());
        assert_eq!(slot.entry_count(), 0);
    }
}
