//! Owned prototype proofs for a property site's live handler positions.
//!
//! # Contents
//! [Proofs] allocates one fixed bank on the first guarded handler.
//! [Proofs::snapshot] gives the compiler independent strong references.
//!
//! # Invariants
//! A native entry carries only the address of its validity flag. Rust never
//! reconstructs an owner from an address. Installing, removing and compacting
//! entries changes the same positions here inside the site's write interval.
//! Unguarded accesses need no lock. A compiler takes
//! a short shared guard and checks both address identity and the site version.
//! No guard crosses a call, allocator, guest callback or collection.
//!
//! # See also
//! [super::PropertyIcSlot] owns the publication sequence and native layout.
//! [crate::object::prototype_validity] owns prototype invalidation.

#![forbid(unsafe_code)]

use super::{
    CacheAllocation, IcEntry, PROFILED_PROPERTY_PIC_CAPACITY, PrototypeValidity, ResourceAccount,
};
use once_cell::race::OnceBox;
use std::sync::Arc;
use std::sync::RwLock;

type Cell = Arc<PrototypeValidity>;
type Bank = [Option<Cell>; PROFILED_PROPERTY_PIC_CAPACITY];
type Allocation = CacheAllocation<RwLock<Bank>>;
pub(super) type Snapshot =
    smallvec::SmallVec<[(IcEntry, Option<Cell>); PROFILED_PROPERTY_PIC_CAPACITY]>;

#[derive(Debug)]
pub(super) struct Proofs(OnceBox<Allocation>);

impl Proofs {
    pub(super) const fn new() -> Self {
        Self(OnceBox::new())
    }

    pub(super) fn ensure(&self, account: Option<&ResourceAccount>) -> bool {
        if self.0.get().is_some() {
            return true;
        }
        let Some(block) = CacheAllocation::allocate(RwLock::default(), account, 0) else {
            return false;
        };
        assert!(self.0.set(block).is_ok(), "one property site writer");
        true
    }

    #[cfg(test)]
    pub(super) fn side_bytes(&self) -> usize {
        if self.0.get().is_some() {
            size_of::<Allocation>()
        } else {
            0
        }
    }

    #[inline]
    pub(super) fn holds(&self, index: usize, entry: &IcEntry) -> bool {
        let word = entry.validity_word();
        if word == 0 {
            return true;
        }
        self.0.get().is_some_and(|bank| {
            bank.entries.read().expect("property proof bank")[index]
                .as_ref()
                .is_some_and(|proof| proof.address() as u64 == word && proof.is_valid())
        })
    }

    pub(super) fn transition(&self, index: usize, entry: &IcEntry) -> Option<Cell> {
        let owned = self.0.get()?.entries.read().expect("property proof bank");
        let cell = owned[index].as_ref()?;
        (cell.address() as u64 == entry.validity_word()).then(|| cell.clone())
    }

    pub(super) fn replace(&self, index: usize, cell: Option<Cell>) {
        if let Some(bank) = self.0.get() {
            bank.entries.write().expect("property proof bank")[index] = cell;
        } else {
            assert!(cell.is_none(), "admit the proof bank before publication");
        }
    }

    pub(super) fn move_entry(&self, from: usize, to: usize) {
        if let Some(bank) = self.0.get() {
            let mut entries = bank.entries.write().expect("property proof bank");
            debug_assert!(entries[to].is_none());
            entries.swap(from, to);
        }
    }

    pub(super) fn clear(&self) {
        if let Some(bank) = self.0.get() {
            *bank.entries.write().expect("property proof bank") = Bank::default();
        }
    }

    /// The caller verifies the publication sequence after the clones.
    /// An empty or own-only snapshot requires no synchronization here.
    pub(super) fn snapshot(&self, copies: &mut Snapshot) -> Option<()> {
        if copies.iter().all(|(entry, _)| entry.validity_word() == 0) {
            return Some(());
        }
        let owners = self.0.get()?.entries.try_read().ok()?;
        for ((entry, cell), owner) in copies.iter_mut().zip(owners.iter()) {
            if owner.as_ref().map_or(0, |p| p.address() as u64) != entry.validity_word() {
                return None;
            }
            cell.clone_from(owner);
        }
        Some(())
    }
}
