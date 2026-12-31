//! Rust-owned pages of strong compressed handles.
//!
//! # Contents
//! - [RootPage] owns a fixed array, independent of cage allocation.
//!
//! # Invariants
//! - Moving the owner preserves the array address. Cloning makes a distinct
//!   array for snapshot traversal.
//! - Null slots are vacant. Collection rewrites live slots in place and
//!   allocates nothing, including on a page under construction.
//!
//! # See also
//! - [crate::RootStorage] defines both collector passes.

#![forbid(unsafe_code)]

use crate::{Gc, GcEdge, RootRelocator, RootStorage};

/// A fixed set of root slots owned and visited by one isolate.
pub struct RootPage<T, const N: usize>(Box<[Gc<T>; N]>);

impl<T, const N: usize> Default for RootPage<T, N> {
    fn default() -> Self {
        Self(
            vec![Gc::null(); N]
                .into_boxed_slice()
                .try_into()
                .unwrap_or_else(|_| unreachable!()),
        )
    }
}

impl<T, const N: usize> Clone for RootPage<T, N> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T, const N: usize> RootPage<T, N> {
    /// Stable storage for the lifetime of this page.
    pub fn slots(&self) -> &[Gc<T>; N] {
        &self.0
    }

    /// Fill or restore slots while holding the isolate's exclusive borrow.
    pub fn slots_mut(&mut self) -> &mut [Gc<T>; N] {
        &mut self.0
    }
}

impl<T: 'static, const N: usize> RootStorage for RootPage<T, N> {
    fn mark(&self, visit: &mut dyn FnMut(GcEdge)) {
        for slot in self.slots() {
            slot.mark(visit);
        }
    }

    fn relocate(&mut self, pass: &mut RootRelocator<'_>) {
        for slot in self.slots_mut() {
            slot.relocate(pass);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::RootPage;
    use crate::{EmptyRoots, GcHeap, HandleScope, test_support::OpaqueLeaf};

    #[test]
    fn partial_page_follows_nursery_moves_without_reallocation() {
        type Roots = RootPage<OpaqueLeaf, 4>;
        let mut heap = GcHeap::new().unwrap();
        heap.set_gc_stress(0, false);
        let original = heap.alloc(OpaqueLeaf { payload: 42 }).unwrap();
        let page = heap.isolate_roots_mut::<Roots>();
        page.slots_mut()[2] = original;
        let address = page.slots().as_ptr();
        assert_ne!(address, page.clone().slots().as_ptr());
        for _ in 0..2 {
            heap.collect_minor(EmptyRoots).unwrap();
            let slots = heap.isolate_roots::<Roots>().unwrap().slots();
            assert_eq!(address, slots.as_ptr());
            assert!(slots[0].is_null() && slots[1].is_null() && slots[3].is_null());
            assert_ne!(original.offset(), slots[2].offset());
            let scope = HandleScope::new(heap.handle_stack());
            assert_eq!(scope.local(slots[2]).read(&heap, |leaf| leaf.payload), 42);
        }
    }
}
