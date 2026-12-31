//! Exclusive copy destinations and payload scans for a nursery pause.
//!
//! # Contents
//! - [CopyAllocator] owns one worker's to-space page and promotion buffer.
//! - [PendingTrace] transfers the right to scan a published copy once.
//! - [Worker::enqueue] lets helpers scan full batches during a long slot walk.
//! - [super::scan] consumes the ticket before visiting the published body.
//!
//! # Invariants
//! - No reservation escapes publication. Losing workers see only the offset.
//! - Returning a buffer consumes the allocator. No other worker can reuse
//!   an unfinished copy, and remembered ranges never overlap.
//! - A handoff transfers only published tickets. The current parent and
//!   its mutable slots stay on the worker performing the walk.
//!
//! # See also
//! - [super::scavenge] joins all workers before recycling the source pages.

#![forbid(unsafe_code)]

use super::*;
use crate::page::FreshCell;
use crate::trace::ClaimedCell;

/// Only an evacuation winner enqueues the copy for tracing. Other visitors
/// can copy its forwarding word, but a queue handoff transfers this ticket.
#[repr(transparent)]
pub(super) struct PendingTrace(Evacuated);

impl PendingTrace {
    pub(super) fn entry(&self) -> Evacuated {
        self.0
    }
}

static_assertions::assert_eq_size!(PendingTrace, u32);
static_assertions::assert_not_impl_any!(PendingTrace: Clone, Copy);

/// Amortize a wakeup across a 32 KiB batch of four-byte tickets. Smaller
/// queues retain the ordinary split policy between body visits.
const HANDOFF_MIN: usize = 32 * 1024 / size_of::<PendingTrace>();

/// Only the worker that won forwarding may reserve the exact destination.
pub(crate) struct CopyGrant<'a>(&'a mut CopyAllocator, Evacuated, usize);
impl<'a> CopyGrant<'a> {
    pub(crate) fn into_parts(self) -> (u32, usize) {
        let Self(_allocator, entry, bytes) = self;
        (entry.offset(), bytes)
    }
}

/// A fresh reservation borrowed exclusively until the move publishes it.
pub(crate) struct MoveTarget<'a> {
    storage: FreshCell<'a>,
    entry: Evacuated,
}

impl<'a> MoveTarget<'a> {
    #[inline]
    fn new(grant: CopyGrant<'a>) -> Self {
        let entry = grant.1;
        let storage = FreshCell::evacuation(grant);
        Self { storage, entry }
    }

    #[inline]
    pub(crate) fn into_parts(self) -> (FreshCell<'a>, Evacuated) {
        (self.storage, self.entry)
    }
}

#[derive(Default)]
pub(super) struct CopyAllocator {
    /// Retained until full or until this worker finishes.
    to_page: Option<Page>,
    to_exhausted: bool,
    /// Old-space linear area `[cursor, end)` this worker promotes into.
    lab_cursor: u32,
    lab_end: u32,
}

impl CopyAllocator {
    pub(super) fn finish(mut self, shared: &Shared) {
        let unused = (self.lab_end - self.lab_cursor) as usize;
        if unused != 0 {
            shared.old_space().return_lab(self.lab_cursor, unused);
        }
        if let Some(page) = self.to_page.take() {
            shared
                .to_pages
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .put(page);
        }
    }
    /// Lend one allocation until publication. Neither allocator can hand
    /// the same bytes to another worker during this pause.
    #[inline]
    fn publish(&mut self, shared: &Shared, cell: ClaimedCell<'_>, promote: bool) -> PendingTrace {
        let size = cell.size();
        let young = if promote {
            None
        } else {
            self.alloc_to(shared, size)
        };
        let entry = match young {
            Some(offset) => Evacuated::new(offset, false),
            None => Evacuated::new(self.alloc_old(shared, size), true),
        };
        let grant = CopyGrant(self, entry, size);
        PendingTrace(cell.move_to(MoveTarget::new(grant), shared.marking))
    }

    /// Bump-allocate `size` bytes in a to-space page this worker owns,
    /// claiming the next unclaimed page when the current one is full.
    /// `None` once to-space has no page left.
    #[inline]
    fn alloc_to(&mut self, shared: &Shared, size: usize) -> Option<u32> {
        loop {
            if let Some(page) = &mut self.to_page
                && let Some(offset) = page.bump_alloc(size)
            {
                return Some(offset);
            }
            if self.to_exhausted {
                return None;
            }
            let mut pages = shared
                .to_pages
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(page) = self.to_page.take() {
                pages.put(page);
            }
            self.to_page = pages.take();
            if self.to_page.is_none() {
                self.to_exhausted = true;
                return None;
            }
        }
    }

    /// Small promotions use this worker's linear area. Only refills and
    /// large promotions lock the borrowed old space.
    fn alloc_old(&mut self, shared: &Shared, size: usize) -> u32 {
        if size <= LAB_OBJECT_MAX {
            if (self.lab_end - self.lab_cursor) as usize >= size {
                let offset = self.lab_cursor;
                self.lab_cursor += size as u32;
                return offset;
            }
            let mut old_space = shared.old_space();
            let unused = (self.lab_end - self.lab_cursor) as usize;
            old_space.return_lab(self.lab_cursor, unused);
            let (offset, len) = old_space
                .take_lab(size, LAB_BYTES, crate::page::PAGE_PAYLOAD_SIZE)
                .expect("old-space linear area during scavenge");
            self.lab_cursor = offset + size as u32;
            self.lab_end = offset + len as u32;
            return offset;
        }
        shared
            .old_space()
            .alloc(size)
            .expect("old-space alloc during scavenge")
    }
}

impl Worker<'_> {
    /// A single remembered slab can fill the queue many times before
    /// returning to the drain loop. At a growth boundary, give the complete
    /// allocation to a waiting helper rather than copying it into a larger
    /// vector. No helper waits in the pool during roots or after join.
    #[inline]
    fn enqueue(&mut self, ticket: PendingTrace) {
        if self.local.len() == self.local.capacity() {
            self.refill_queue();
        }
        self.local.push(ticket);
    }

    #[cold]
    fn refill_queue(&mut self) {
        if self.local.len() >= HANDOFF_MIN && self.shared.pool.has_idle() && self.next_parallel() {
            let batch = std::mem::take(&mut self.local);
            self.shared.pool.share(batch);
            self.local.reserve_exact(HANDOFF_MIN);
        } else {
            self.local.reserve(1);
        }
    }

    /// Promote a young large cell in place: the visit that clears its young
    /// bit queues it for tracing as a promoted body; the heap moves its page
    /// to the old large object space after the scavenge.
    ///
    #[inline(never)]
    pub(super) fn promote_large(&mut self, pin: HeaderPin<'_>) {
        let header = pin.header();
        if !header.try_promote_in_place() {
            return;
        }
        let site = header.allocation_site();
        if site != 0 {
            self.found.record(site, &self.shared.sites);
            header.set_allocation_site(0);
        }
        let entry = Evacuated::new(pin.raw().offset(), true);
        if self.shared.marking {
            header.set_mark_color(crate::header::MarkColor::Gray);
            self.promoted_gray.push(crate::trace::Gray::promoted(entry));
        }
        self.stats.promoted_large_bytes += header.size_bytes() as usize;
        self.enqueue(PendingTrace(entry));
    }

    /// A remembered edge promotes immediately. Younger survivors stay in
    /// to-space unless all destination pages are exhausted.
    #[inline(never)]
    pub(super) fn evacuate(&mut self, cell: ClaimedCell<'_>, promote: bool) -> Evacuated {
        let size = cell.size();
        let site = cell.site();
        if site != 0 {
            self.found.record(site, &self.shared.sites);
        }
        let marking = self.shared.marking;
        let ticket = self.copies.publish(self.shared, cell, promote);
        let copy = ticket.0;
        if copy.promoted() {
            if marking {
                self.promoted_gray.push(crate::trace::Gray::promoted(copy));
            }
            self.stats.promoted_bytes += size;
        } else {
            self.stats.copied_bytes += size;
        }
        self.enqueue(ticket);
        copy
    }
}

#[cfg(test)]
mod tests {
    use super::HANDOFF_MIN;
    use crate::test_support::{OPAQUE_LEAF_TAG, OpaqueLeaf};
    use crate::{
        BodyTracer, EmptyRoots, Gc, GcHeap, HandleScope, MarkColor, SafeTraceable, SitePlacement,
    };

    #[test]
    fn long_walk_preserves_local_tickets_and_aliases_across_batches() {
        use std::thread::{ThreadId, current};

        struct Local(ThreadId, Gc<OpaqueLeaf>);
        impl SafeTraceable for Local {
            const TYPE_TAG: u8 = 0x92;
            fn trace_slots_safe(&mut self, visitor: &mut BodyTracer<'_>) {
                assert_eq!(current().id(), self.0);
                visitor.handle(&mut self.1);
            }
        }
        struct Fanout(Vec<(Gc<Local>, Gc<OpaqueLeaf>)>);
        impl SafeTraceable for Fanout {
            const TYPE_TAG: u8 = 0x93;
            fn trace_slots_safe(&mut self, visitor: &mut BodyTracer<'_>) {
                for (owner, leaf) in &mut self.0 {
                    visitor.handle(owner);
                    visitor.handle(leaf);
                }
            }
        }
        let mut heap = GcHeap::new().unwrap();
        heap.set_gc_stress(0, false);
        let scope = HandleScope::new(heap.handle_stack());
        // Only the fanout remains rooted. Each full batch ends with a
        // shareable ticket, but its local owners must return to this thread.
        let count = HANDOFF_MIN + 1;
        let children = {
            let inner = HandleScope::new(heap.handle_stack());
            let mut pairs = Vec::with_capacity(count);
            for i in 0..count {
                let leaf = inner
                    .alloc(&mut heap, OpaqueLeaf { payload: i as u64 })
                    .unwrap();
                let owner = inner
                    .alloc_trailing(&mut heap, Local(current().id(), Gc::from_local(&leaf)), 112)
                    .unwrap();
                pairs.push((owner, leaf));
            }
            pairs
                .iter()
                .map(|(owner, leaf)| (Gc::from_local(owner), Gc::from_local(leaf)))
                .collect()
        };
        let root = scope.alloc(&mut heap, Fanout(children)).unwrap();
        assert_eq!(heap.gc_cycle_counts().0, 0);
        for _ in 0..2 {
            heap.collect_minor(EmptyRoots).unwrap();
            assert_eq!(heap.stats().last_scavenge.slot_updates, 1 + count * 3);
            root.read(&heap, |body| {
                for (i, &(owner, leaf)) in body.0.iter().enumerate() {
                    assert_eq!(heap.borrow_current(owner).read(|x| x.1.raw()), leaf.raw());
                    assert_eq!(heap.borrow_current(leaf).read(|x| x.payload), i as u64);
                }
            });
        }
    }

    #[test]
    fn forwarding_offset_round_trip() {
        const WORD: u64 = 0xCAFE_BABE_DEAD_BEEF;
        let mut heap = GcHeap::new().unwrap();
        heap.set_gc_stress(0, false);
        let scope = HandleScope::new(heap.handle_stack());
        let site = heap.allocation_sites_mut().register();
        let root = scope
            .alloc_at_site(
                &mut heap,
                OpaqueLeaf { payload: WORD },
                SitePlacement::Young(site),
            )
            .unwrap();
        let alias = scope.duplicate(&root);
        assert_ne!(site, 0);
        assert_eq!(root.borrow(&heap).inspect(|h| h.allocation_site()), site);

        // The first root wins the claim and the other consumes the same
        // forwarding word. The second pause promotes the aged survivor.
        heap.marking.start_cycle();
        for promoted in [false, true] {
            let before = root.borrow(&heap).offset();
            heap.collect_minor(EmptyRoots).unwrap();
            let dst = root.borrow(&heap);
            assert_ne!(dst.offset(), before);
            assert_eq!(dst.offset(), alias.borrow(&heap).offset());
            assert_eq!(dst.read(|body| body.payload), WORD);
            assert_eq!(dst.inspect(|h| h.type_tag()), OPAQUE_LEAF_TAG);
            assert_eq!(dst.size_bytes(), 16);
            assert_eq!(dst.inspect(|h| h.allocation_site()), 0);
            assert_eq!(dst.is_young(), !promoted);
            assert!(!dst.is_forwarded());
            assert_eq!(
                dst.mark_color(),
                if promoted {
                    MarkColor::Gray
                } else {
                    MarkColor::White
                }
            );
            let stats = heap.stats().last_scavenge;
            assert_eq!(stats.slot_updates, 2);
            assert_eq!(stats.copied_bytes + stats.promoted_bytes, 16);
            assert_eq!(heap.marking.pending(), usize::from(promoted));
        }
        heap.finish_incremental_mark_phase(&mut |_| {}).unwrap();
        heap.sweep_phase();
        assert_eq!(alias.read(&heap, |body| body.payload), WORD);
    }
}
