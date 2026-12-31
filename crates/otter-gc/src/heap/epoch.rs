//! Non-rooting observations of typed cells between heap transitions.
//!
//! # Contents
//! - [Epoch] identifies a heap and a period without address reuse.
//! - [ErasedObservation] retains identity across runtime type checks.
//! - [Prepared] binds a deferred VM operation to a single heap period.
//! - [Observed] checks that period before issuing a borrow or a root.
//!
//! # Invariants
//! Only a live walk or a traced slot can issue an observation. A copied
//! offset cannot be stamped retrospectively. Invalidate before movement,
//! reclamation or in-place trimming, even when a collection later fails.
//! Epochs are allocated lazily and never wrap. Ordinary edges stay four bytes.
//!
//! # See also
//! - [crate::Local] for identities that must survive collection.

#![forbid(unsafe_code)]

use super::GcHeap;
use crate::{Gc, GcRef, HandleScope, Local, SafeTraceable};
use std::num::NonZeroU64;
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Epoch(NonZeroU64);

impl Epoch {
    pub(crate) fn fresh() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = NEXT
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .expect("GC epoch exhausted");
        Self(NonZeroU64::new(id).unwrap())
    }
}

impl GcHeap {
    #[inline]
    fn current_epoch(&self) -> Epoch {
        self.observation_epoch.get().unwrap_or_else(|| {
            let epoch = Epoch::fresh();
            self.observation_epoch.set(Some(epoch));
            epoch
        })
    }

    fn observe_current<T>(&self, handle: Gc<T>) -> Observed<T> {
        Observed {
            epoch: self.current_epoch(),
            handle,
        }
    }
}

/// One non-rooting VM operation. Its storage stays private until commit
/// checks the issuing heap and epoch. This grants no authority to dereference
/// offsets. Admission must still read current inputs and callers must exclude
/// intervening layout changes unrelated to collection.
pub struct Prepared<T> {
    epoch: Epoch,
    operation: T,
}

impl<T> Prepared<T> {
    /// Capture the operation under a shared borrow. A declined operation
    /// does not allocate an epoch.
    #[inline]
    pub fn prepare(heap: &GcHeap, read: impl FnOnce(&GcHeap) -> Option<T>) -> Option<Self> {
        let operation = read(heap)?;
        Some(Self {
            epoch: heap.current_epoch(),
            operation,
        })
    }

    /// Reject an expired or foreign operation before invoking any code
    /// that can access its stored fields. The operation is consumed once.
    #[inline]
    pub fn commit<R>(self, heap: &mut GcHeap, run: impl FnOnce(&mut GcHeap, T) -> R) -> Option<R> {
        if heap.observation_epoch.get() != Some(self.epoch) {
            return None;
        }
        Some(run(heap, self.operation))
    }
}

/// A temporary typed identity. This does not retain the object and expires
/// on collection. Save a [Local] instead if the object must stay reachable.
pub struct Observed<T> {
    epoch: Epoch,
    handle: Gc<T>,
}

/// A non-rooting identity with the static type removed. Unlike a raw
/// offset, this cannot name the next occupant of the same cell.
///
/// ```compile_fail,E0308
/// use otter_gc::{ErasedObservation, raw::RawGc};
/// fn restamp(raw: RawGc) -> ErasedObservation { raw }
/// ```
pub struct ErasedObservation {
    epoch: Epoch,
    raw: crate::raw::RawGc,
}

impl ErasedObservation {
    /// Reject foreign or expired identities before reading any page.
    pub fn downcast<T: SafeTraceable>(&self, heap: &GcHeap) -> Option<Observed<T>> {
        if heap.observation_epoch.get() != Some(self.epoch) {
            return None;
        }
        Some(Observed {
            epoch: self.epoch,
            handle: Gc::from_heap(heap, self.raw)?,
        })
    }
}

impl<T: SafeTraceable> Observed<T> {
    /// Preserve the issuing epoch even when the concrete type is forgotten.
    #[must_use]
    pub fn erase(&self) -> ErasedObservation {
        ErasedObservation {
            epoch: self.epoch,
            raw: self.handle.raw(),
        }
    }

    pub(super) fn from_live(body: crate::LivePayload<'_>) -> Option<Self> {
        Gc::from_live(body).map(|handle| body.heap().observe_current(handle))
    }

    /// Acquire exclusive access only if the original identity still exists.
    /// The borrow prevents movement until the final operation on this pin.
    #[inline]
    pub fn borrow_mut<'h>(&self, heap: &'h mut GcHeap) -> Option<crate::GcMut<'h, T>> {
        crate::GcMut::from_observed(heap, self)
    }

    /// Never resolve an expired address, even if its replacement has the same tag.
    #[inline]
    pub fn borrow<'h>(&self, heap: &'h GcHeap) -> Option<GcRef<'h, T>> {
        GcRef::from_observed(heap, self)
    }

    /// Skip the projection when this heap no longer owns the observed identity.
    #[inline]
    pub fn read<R>(&self, heap: &GcHeap, f: impl FnOnce(&T) -> R) -> Option<R> {
        Some(self.borrow(heap)?.read(f))
    }

    /// Edit only in the issuing heap and epoch. For outgoing GC edges
    /// use [Self::try_store_field] so the write includes its barrier.
    #[inline]
    pub fn update<F: crate::Scalar, R>(
        &self,
        heap: &mut GcHeap,
        field: crate::GcField<T, F>,
        f: impl FnOnce(&mut F) -> R,
    ) -> Option<R> {
        Some(self.borrow_mut(heap)?.update(field, f))
    }

    #[inline]
    pub(super) fn current(&self, heap: &GcHeap) -> Option<Gc<T>> {
        (heap.observation_epoch.get() == Some(self.epoch)).then_some(self.handle)
    }

    /// Reload the incoming edge from a strong slot only after checking
    /// the owner epoch. An expired owner skips the selector and barrier.
    /// A null slot clears the field.
    ///
    /// ```compile_fail,E0308
    /// use otter_gc::{Gc, GcHeap, Observed, test_support::OpaqueLeaf};
    /// fn invalid(heap: &mut GcHeap, owner: Observed<OpaqueLeaf>, saved: Gc<OpaqueLeaf>,
    ///            field: otter_gc::GcField<OpaqueLeaf, Gc<OpaqueLeaf>>) {
    ///     owner.try_store_field(heap, saved, field);
    /// }
    /// ```
    #[must_use]
    pub fn try_store_field<U: SafeTraceable>(
        &self,
        heap: &mut GcHeap,
        source: &Local<'_, U>,
        field: crate::GcField<T, impl crate::EdgeSlot<U>>,
    ) -> Option<()> {
        self.borrow_mut(heap)?.store_field(source, field);
        Some(())
    }

    /// Promote a current observation into a traced slot before allocation.
    /// A failed promotion never adds a slot.
    pub fn root<'s>(&self, heap: &GcHeap, scope: &'s HandleScope) -> Option<Local<'s, T>> {
        let handle = self.current(heap)?;
        scope.belongs_to(heap).then(|| scope.local(handle))
    }
}

impl<T: SafeTraceable> Local<'_, T> {
    /// Keep a non-rooting identity after closing the scope. Reacquire it
    /// before the next collection, or discard it on a cache miss.
    pub fn observe(&self, heap: &GcHeap) -> Observed<T> {
        heap.observe_current(self.current(heap))
    }
}
