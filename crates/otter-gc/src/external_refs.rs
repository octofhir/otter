//! Isolate-local table of external (non-GC) references held by heap bodies.
//!
//! Some bodies point at things the collector does not own and cannot move:
//! Rust function entry addresses, most of all. A heap image stores only their
//! dense indices beside the address list. An in-process restore shares the
//! exact list; a startup image records each address as its displacement from
//! the executable's image anchor, and the reading process adds its own anchor,
//! since the executable moves as one unit.
//!
//! This table gives every such address a small, dense, isolate-local
//! index. A body stores the index; the address is looked up here when
//! it is actually needed. An index is stable for the life of the heap
//! and — because interning happens in bootstrap install order — two
//! heaps built the same way in the same binary agree on every index.
//!
//! It is the same shape as [`crate::trace::TraceTable`]: a registry of
//! external function pointers, filled automatically the first time the
//! GC is asked to record one, owned per heap so no process-global
//! state can bleed one isolate's ordering into another's.
//!
//! # Contents
//!
//! - [`ExternalRefTable`] — the interner.
//! - [`SharedExternalRefs`] protects the table while compilers query it.
//! - [`NO_EXTERNAL_REF`] — the reserved "this body holds none" index.
//!
//! # Invariants
//!
//! - Index `0` is [`NO_EXTERNAL_REF`] and never names an address, so a
//!   zeroed body field reads as "absent" without a second flag.
//! - [`ExternalRefTable::intern`] is idempotent: the same address
//!   always returns the same index, and indices are handed out in
//!   ascending first-intern order.
//! - Entries are never removed or reordered. The table only grows.
//! - A snapshot shares both lookup directions until a new address is
//!   interned. Each heap keeps its own compiler-reader lock.
//!
//! # See also
//!
//! - [`crate::trace::TraceTable`] — the per-tag trace/drop registry
//!   this mirrors.

#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::sync::{Arc, PoisonError, RwLock, RwLockReadGuard, TryLockError};

/// Reserved index meaning "no external reference". A body whose index
/// field is zero holds none.
pub const NO_EXTERNAL_REF: u32 = 0;

/// Isolate-local interner mapping external addresses to dense indices.
#[derive(Clone, Debug, Default)]
pub struct ExternalRefTable {
    entries: Arc<Entries>,
}

#[derive(Clone, Debug, Default)]
struct Entries {
    /// Address at index `i + 1`; index 0 is [`NO_EXTERNAL_REF`].
    addrs: Vec<usize>,
    index_of: HashMap<usize, u32>,
}

impl ExternalRefTable {
    /// Empty table.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Index for `addr`, assigning the next one on first sight.
    ///
    /// Returns [`NO_EXTERNAL_REF`] for a null address so callers can
    /// funnel "maybe an address" through one path.
    pub fn intern(&mut self, addr: usize) -> u32 {
        if addr == 0 {
            return NO_EXTERNAL_REF;
        }
        if let Some(&index) = self.entries.index_of.get(&addr) {
            return index;
        }
        let entries = Arc::make_mut(&mut self.entries);
        entries.addrs.push(addr);
        let index = entries.addrs.len() as u32;
        entries.index_of.insert(addr, index);
        index
    }

    /// Index already assigned to `addr`, without assigning one.
    #[must_use]
    pub fn lookup(&self, addr: usize) -> Option<u32> {
        if addr == 0 {
            return None;
        }
        self.entries.index_of.get(&addr).copied()
    }

    /// Address behind `index`, or `None` for [`NO_EXTERNAL_REF`] and
    /// for any index this table never handed out.
    #[must_use]
    pub fn address(&self, index: u32) -> Option<usize> {
        if index == NO_EXTERNAL_REF {
            return None;
        }
        self.entries.addrs.get(index as usize - 1).copied()
    }

    /// Number of distinct addresses interned.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.addrs.len()
    }

    /// Whether no address has been interned yet.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.addrs.is_empty()
    }

    /// Interned addresses in index order (index `i + 1` is `addrs[i]`).
    #[must_use]
    pub fn addresses(&self) -> &[usize] {
        &self.entries.addrs
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compiler_reads_never_wait_and_see_published_indices() {
        let refs = SharedExternalRefs::default();
        refs.with_mut(|table| {
            table.intern(42);
            std::thread::scope(|scope| {
                let read = scope.spawn(|| refs.try_lookup(42));
                assert_eq!(read.join().unwrap(), Err(Contended));
            });
        });
        let owner = refs.get();
        assert_eq!(owner.address(1), Some(42));
        assert_eq!(refs.try_lookup(42), Ok(Some(1)));
        assert_eq!(refs.try_lookup(43), Ok(None));
    }

    #[test]
    fn compiler_can_read_after_owner_unwinds() {
        let refs = SharedExternalRefs::default();
        refs.with_mut(|table| table.intern(42));
        let failed = std::panic::catch_unwind(|| refs.with_mut(|_| panic!("abort registration")));
        assert!(failed.is_err());
        assert_eq!(refs.try_lookup(42), Ok(Some(1)));
        assert_eq!(refs.with_mut(|table| table.intern(43)), 2);
        assert_eq!(refs.try_lookup(43), Ok(Some(2)));
    }

    #[test]
    fn intern_is_idempotent_and_dense() {
        let mut table = ExternalRefTable::new();
        let a = table.intern(0x1000);
        let b = table.intern(0x2000);
        assert_eq!((a, b), (1, 2));
        assert_eq!(table.intern(0x1000), a);
        assert_eq!(table.intern(0x2000), b);
        assert_eq!(table.len(), 2);
    }

    #[test]
    fn zero_address_is_the_reserved_index() {
        let mut table = ExternalRefTable::new();
        assert_eq!(table.intern(0), NO_EXTERNAL_REF);
        assert_eq!(table.address(NO_EXTERNAL_REF), None);
        assert_eq!(table.lookup(0), None);
        assert!(table.is_empty());
    }

    #[test]
    fn address_round_trips_and_rejects_unknown_indices() {
        let mut table = ExternalRefTable::new();
        let index = table.intern(0xdead_beef);
        assert_eq!(table.address(index), Some(0xdead_beef));
        assert_eq!(table.lookup(0xdead_beef), Some(index));
        assert_eq!(table.address(index + 1), None);
        assert_eq!(table.lookup(0x1234), None);
    }

    #[test]
    fn only_new_addresses_detach_the_shared_index() {
        let mut donor = ExternalRefTable::new();
        donor.intern(10);
        let snapshot = donor.clone();
        let mut sibling = snapshot.clone();
        assert_eq!(sibling.intern(10), 1);
        assert_eq!(sibling.intern(0), NO_EXTERNAL_REF);
        assert!(Arc::ptr_eq(&snapshot.entries, &sibling.entries));

        assert_eq!(donor.intern(20), 2);
        assert_eq!(sibling.intern(30), 2);
        assert_eq!(snapshot.addresses(), [10]);
        assert_eq!(donor.lookup(30), None);
        assert_eq!(sibling.lookup(20), None);
        assert_eq!(sibling.address(2), Some(30));
        assert_eq!(donor.address(2), Some(20));
    }

    #[test]
    fn index_order_follows_first_intern_order() {
        let mut first = ExternalRefTable::new();
        let mut second = ExternalRefTable::new();
        for addr in [0x30, 0x10, 0x20, 0x10] {
            first.intern(addr);
            second.intern(addr);
        }
        assert_eq!(first.addresses(), [0x30, 0x10, 0x20]);
        assert_eq!(first.addresses(), second.addresses());
    }
}

/// A compiler thread's read met the owner changing the table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Contended;

/// The owner writes under an exclusive heap borrow. Compiler threads only
/// try a shared read and never wait for a registration to finish.
#[derive(Debug, Default)]
pub struct SharedExternalRefs {
    table: RwLock<ExternalRefTable>,
}

impl SharedExternalRefs {
    pub(crate) fn get(&self) -> RwLockReadGuard<'_, ExternalRefTable> {
        self.table.read().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn with_mut<R>(&self, f: impl FnOnce(&mut ExternalRefTable) -> R) -> R {
        let mut table = self.table.write().unwrap_or_else(PoisonError::into_inner);
        f(&mut table)
    }

    /// Return the assigned index, or `None` for an unknown address.
    /// Only an active writer can cause contention.
    pub fn try_lookup(&self, addr: usize) -> Result<Option<u32>, Contended> {
        let table = match self.table.try_read() {
            Ok(table) => table,
            Err(TryLockError::WouldBlock) => return Err(Contended),
            Err(TryLockError::Poisoned(error)) => error.into_inner(),
        };
        Ok(table.lookup(addr))
    }
}
