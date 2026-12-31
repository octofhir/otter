//! Keep the installed header, payload and typed suffix under one owner.
//!
//! # Contents
//! - [Owner] guards every initializer and disarms on publication.
//! - Publication splits the resident prefix into a shared header and mutable body.
//! - Disposal uses the withdrawn header as its discriminant and extent.
//!
//! # Invariants
//! Only a complete fresh write or a terminal claim grants the entire prefix.
//! One typed write initializes the complete prefix before any callback. Retirement
//! owns the rounded prefix and never exposes a tail to a destructor.
//! The variant transition drops T at its original address and installs
//! a walkable filler even when user drop glue unwinds.
//!
//! # See also
//! [super::region] binds storage to its physical extent.

#![forbid(unsafe_code)]

use super::{GcHeader, SafeTraceable};
use crate::page::Prefix;
use crate::trace::cell::Retired;
#[cfg(test)]
use {super::MaybeUninit, crate::page::Bank};

/// The prefix is initialized as a unit. Its disjoint tail retains the
/// original checked element count throughout initialization and publication.
pub(crate) struct Owner<'a, T, W> {
    prefix: Option<&'a mut Prefix<T>>,
    tail: &'a mut [W],
}

impl<'a, T, W> Owner<'a, T, W> {
    #[inline(always)]
    pub(crate) fn new(prefix: &'a mut Prefix<T>, tail: &'a mut [W]) -> Self {
        Self {
            prefix: Some(prefix),
            tail,
        }
    }

    #[inline(always)]
    pub(crate) fn publish(mut self) -> (&'a GcHeader, &'a mut T, &'a mut [W]) {
        let slot = self.prefix.take().expect("installed payload");
        (
            &slot.header,
            &mut slot.fixed,
            std::mem::take(&mut self.tail),
        )
    }
}

impl<T, W> Drop for Owner<'_, T, W> {
    #[inline(always)]
    fn drop(&mut self) {
        let Some(slot) = self.prefix.take() else {
            return;
        };
        let bytes = slot.header.size_bytes();
        if !std::mem::needs_drop::<T>() {
            slot.header = GcHeader::new_free(bytes);
            return;
        }
        super::region::dispose(slot, bytes);
    }
}

#[cfg(test)]
impl<'a, T: SafeTraceable, W: crate::heap::TailSlot> Bank<'a, MaybeUninit<Prefix<T>>, W> {
    #[inline(always)]
    pub(crate) fn install<I: crate::heap::Initialize<T, Slot = W>>(
        self,
        header: GcHeader,
        value: T,
        read: crate::heap::InitRead<'_>,
        initialize: I,
    ) -> Owner<'a, T, W> {
        let installed = self.fixed.write(Prefix {
            header,
            fixed: value,
        });
        let mut owner = Owner::new(installed, self.tail);
        owner.initialize(read, initialize);
        owner
    }
}

impl<T: SafeTraceable, W: crate::heap::TailSlot> Owner<'_, T, W> {
    #[inline(always)]
    pub(crate) fn initialize<I: crate::heap::Initialize<T, Slot = W>>(
        &mut self,
        read: crate::heap::InitRead<'_>,
        initialize: I,
    ) {
        let slot = self.prefix.as_mut().expect("installed payload");
        initialize.run(&mut slot.fixed, read, self.tail);
        T::MAP.check(&slot.fixed);
    }
}

impl Retired<'_> {
    #[inline(always)]
    pub(in crate::trace) fn with_payload<T: SafeTraceable>(mut self, finish: impl FnOnce(&mut T)) {
        debug_assert!(self.0.header().is_swept());
        debug_assert!(!self.0.header().is_forwarded());
        if !std::mem::needs_drop::<T>() {
            finish(self.0.project::<T>());
            return;
        }
        let body = self.0.registered::<T>();
        let prefix = body.retiring_prefix::<T>();
        let mut owner = Owner::<T, u8> {
            prefix: Some(prefix),
            tail: &mut [],
        };
        finish(&mut owner.prefix.as_mut().expect("retiring payload").fixed);
    }
}

#[cfg(test)]
mod tests {
    use super::super::region::TestCell;
    use super::*;
    use crate::header::FREE_TAG;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    #[test]
    fn tail_writer_failure_drops_once_and_leaves_the_destination_unpublished() {
        struct Pending(Arc<()>);
        impl crate::SafeTraceable for Pending {
            const TYPE_TAG: u8 = 1;
            fn trace_slots_safe(&mut self, _: &mut crate::BodyTracer<'_>) {}
        }
        struct Fail;
        impl crate::heap::Initialize<Pending> for Fail {
            type Slot = u8;
            fn run(self, value: &mut Pending, _: crate::heap::InitRead<'_>, _: &mut [u8]) {
                assert_eq!(Arc::strong_count(&value.0), 2);
                panic!("short tail");
            }
        }

        let heap = crate::GcHeap::new().unwrap();
        let live = Arc::new(());
        let mut slot = TestCell::new();
        assert!(
            catch_unwind(AssertUnwindSafe(|| {
                let _ = slot.storage().install(
                    GcHeader::new(1, 16),
                    Pending(live.clone()),
                    heap.init_read(),
                    Fail,
                );
            }))
            .is_err()
        );
        assert_eq!(Arc::strong_count(&live), 1);
        assert_eq!(slot.header.type_tag(), FREE_TAG);
        assert_eq!(slot.header.size_bytes(), 16);
        assert_eq!(
            size_of::<crate::page::Installed<'_, [u8; 16384], u8>>(),
            4 * size_of::<usize>()
        );
    }

    #[test]
    fn resident_initializers_keep_their_address_and_publish_once() {
        use crate::test_support::OpaqueLeaf;
        let heap = crate::GcHeap::new().unwrap();
        let mut slot = TestCell::new();
        let storage = slot.storage::<OpaqueLeaf, _>();
        let address = storage
            .fixed
            .as_ptr()
            .cast::<u8>()
            .wrapping_add(crate::header::HEADER_SIZE)
            .cast::<OpaqueLeaf>();
        let owner = storage.install(
            GcHeader::new(<OpaqueLeaf as crate::SafeTraceable>::TYPE_TAG, 16),
            OpaqueLeaf { payload: 0 },
            heap.init_read(),
            |value: &mut OpaqueLeaf, _: crate::heap::InitRead<'_>| {
                assert!(std::ptr::eq(address, value));
                value.payload = 71;
            },
        );
        let (header, payload, _) = owner.publish();
        assert_eq!(header.type_tag(), OpaqueLeaf::TYPE_TAG);
        assert_eq!(header.size_bytes(), 16);
        assert!(std::ptr::eq(address, payload));
        assert_eq!(payload.payload, 71);
    }

    #[test]
    fn rollback_keeps_a_walkable_filler_when_drop_panics() {
        struct FailingDrop(Arc<AtomicUsize>);
        impl crate::SafeTraceable for FailingDrop {
            const TYPE_TAG: u8 = 1;
            fn trace_slots_safe(&mut self, _: &mut crate::BodyTracer<'_>) {}
        }
        impl Drop for FailingDrop {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::Relaxed);
                panic!("destructor failed");
            }
        }

        let drops = Arc::new(AtomicUsize::new(0));
        let mut slot = TestCell::new();
        let heap = crate::GcHeap::new().unwrap();
        let owner = slot.storage().install(
            GcHeader::new_young_at_site(1, 64, 7),
            FailingDrop(drops.clone()),
            heap.init_read(),
            |_: &mut FailingDrop, _: crate::heap::InitRead<'_>| {},
        );
        assert!(catch_unwind(AssertUnwindSafe(|| drop(owner))).is_err());
        assert_eq!(drops.load(Ordering::Relaxed), 1);
        let header = &slot.header;
        assert_eq!(header.type_tag(), FREE_TAG);
        assert_eq!(header.size_bytes(), 64);
        assert_eq!(header.allocation_site(), 0);
        assert!(!header.is_young());
    }
}
