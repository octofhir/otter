//! Phase-bound access to queued old-generation cells.
//!
//! # Contents
//! - [Drain] pairs one phase with its queue.
//! - [MarkTicket] lends a popped entry only while that drain stays borrowed.
//! - [BlackClaim] authorizes one stopped trace after winning the black claim.
//! - [PendingSnapshot] supplies a concurrent reader from the job's registrations.
//!
//! # Invariants
//! A standalone table or gray offset does not authorize a visit. Serial work
//! consumes a marking pause, and helper drains borrow their job until join.
//! A concurrent reader can enqueue children but cannot borrow a mutable body.
//! Helpers return collector-only tickets while still gray. Only completed
//! first visits charge live bytes.
//!
//! # See also
//! - [super::MarkingPause] constructs both kinds of jobs.
//! - [crate::trace::TraceTable] checks registrations before payload access.

use super::{Concurrent, MarkingPause, ParallelMark, SHARE_THRESHOLD};
use crate::header::MarkColor;
use crate::trace::{Gray, TraceBody, TraceTable};
use std::sync::atomic::{Ordering, fence};

pub(super) struct Drain<'a, P> {
    phase: &'a P,
    pub(super) local: &'a mut Vec<Gray>,
}

/// The ticket borrows the popped entry and its active drain together.
/// A ticket cannot be constructed by the code that resolves its address.
pub(crate) struct MarkTicket<'a> {
    phase: std::marker::PhantomData<(&'a (), *mut ())>,
    entry: &'a Gray,
}

static_assertions::assert_not_impl_any!(MarkTicket<'static>: Send, Sync, Copy, Clone);

impl<'a> MarkTicket<'a> {
    fn new<P>(_phase: &'a P, entry: &'a Gray) -> Self {
        Self {
            phase: std::marker::PhantomData,
            entry,
        }
    }

    pub(crate) fn entry(self) -> &'a Gray {
        self.entry
    }
}

/// Only a successful stopped claim may authorize an exclusive trace.
pub(crate) struct BlackClaim<'a> {
    table: &'a TraceTable,
    body: TraceBody<'a>,
}

impl<'a> BlackClaim<'a> {
    pub(crate) fn into_parts(self) -> (&'a TraceTable, TraceBody<'a>) {
        (self.table, self.body)
    }
}

/// A marking worker may request a read-only visit, including during a pause.
pub(crate) struct PendingSnapshot<'a> {
    table: &'a TraceTable,
    body: &'a TraceBody<'a>,
}

impl<'a> PendingSnapshot<'a> {
    pub(crate) fn into_parts(self) -> (&'a TraceTable, &'a TraceBody<'a>) {
        (self.table, self.body)
    }
}

impl PendingSnapshot<'_> {
    /// Paused helpers can reuse the registered atomic reader without
    /// borrowing a thread-local payload. A declined read leaves the
    /// original ticket and accounting for the collecting thread.
    #[inline]
    fn visit<const MUTATOR_RUNNING: bool>(self, local: &mut Vec<Gray>) -> Option<usize> {
        let body = self.body;
        let read = self.reader()?;
        let header = body.header();
        let Some(first) = header.try_begin_visit() else {
            return Some(0);
        };
        if MUTATOR_RUNNING {
            // Pairs with regray_changed. Either the snapshot sees the
            // new word or the mutator observes black and re-grays it.
            fence(Ordering::SeqCst);
        }
        if !read(local) {
            header.set_mark_color(if first {
                MarkColor::Gray
            } else {
                MarkColor::Regray
            });
            return None;
        }
        Some(if first { body.account_live() } else { 0 })
    }
}

impl<'a, P> Drain<'a, P> {
    fn new(phase: &'a P, local: &'a mut Vec<Gray>) -> Self {
        Self { phase, local }
    }

    /// Resolution ends before the entry can be returned to any worklist.
    #[inline(always)]
    fn with_next<R>(
        &mut self,
        visit: impl FnOnce(&P, TraceBody<'_>, &mut Vec<Gray>) -> R,
    ) -> Option<(Gray, R)> {
        let entry = self.local.pop()?;
        let ticket = MarkTicket::new(self.phase, &entry);
        let result = ticket.with_body(|body| visit(self.phase, body, self.local));
        Some((entry, result))
    }

    #[inline]
    pub(super) fn share_if(&mut self, idle: impl FnOnce() -> bool) -> Option<Vec<Gray>> {
        (self.local.len() > SHARE_THRESHOLD && idle())
            .then(|| self.local.split_off(self.local.len() / 2))
    }
}

impl<'a> Drain<'a, Concurrent> {
    pub(super) fn concurrent(job: &'a Concurrent, local: &'a mut Vec<Gray>) -> Self {
        Self::new(job, local)
    }

    /// A deferred or lost claim still consumes one stop-poll slot.
    #[inline]
    pub(super) fn visit_snapshot(&mut self, deferred: &mut Vec<Gray>) -> Option<usize> {
        let (entry, live) = self.with_next(|job, body, local| {
            PendingSnapshot {
                table: &job.table,
                body: &body,
            }
            .visit::<true>(local)
        })?;
        Some(live.unwrap_or_else(|| {
            deferred.push(entry);
            0
        }))
    }
}

impl<'a> Drain<'a, TraceTable> {
    pub(super) fn serial(pause: MarkingPause<'a>, budget: usize) -> usize {
        let (marker, table, _) = pause.parts();
        let mut drain = Self::new(table.as_ref(), &mut marker.worklist);
        let mut done = 0;
        while done < budget {
            if let Some(live) = drain.visit_next(None) {
                marker.live_bytes += live;
                done += 1;
            } else if let Some(chunk) = marker.chunks.pop() {
                *drain.local = chunk;
            } else {
                break;
            }
        }
        done
    }

    pub(super) fn parallel(job: &'a ParallelMark, local: &'a mut Vec<Gray>) -> Self {
        Self::new(job.trace_table.as_ref(), local)
    }

    /// Only exhaustion ends a budgeted chunk. A competing claim counts as work.
    #[inline]
    pub(super) fn visit_next(&mut self, deferred: Option<&mut Vec<Gray>>) -> Option<usize> {
        let (entry, live) = self.with_next(|table, body, local| {
            let header = body.header();
            if deferred.is_some() && !table.parallel_trace(header.type_tag()) {
                return PendingSnapshot { table, body: &body }.visit::<false>(local);
            }
            let Some(first) = header.try_begin_visit() else {
                return Some(0);
            };
            let live = if first { body.account_live() } else { 0 };
            BlackClaim { table, body }.trace(local);
            Some(live)
        })?;
        Some(live.unwrap_or_else(|| {
            deferred.expect("helper queue").push(entry);
            0
        }))
    }
}

#[test]
fn stopped_helper_leaves_local_payload_gray_for_the_collector() {
    use crate::{BodyTracer, GcHeap, SafeTraceable, test_support::OpaqueLeaf};
    use std::cell::Cell;
    use std::rc::Rc;

    struct Local(Rc<Cell<usize>>);
    impl SafeTraceable for Local {
        const TYPE_TAG: u8 = 0x99;
        fn trace_slots_safe(&mut self, _: &mut BodyTracer<'_>) {
            self.0.set(self.0.get() + 1);
        }
    }

    let mut heap = GcHeap::new().unwrap();
    heap.set_gc_stress(0, false);
    let calls = Rc::new(Cell::new(0));
    let local = heap.alloc_old(Local(calls.clone())).unwrap();
    let leaf = heap.alloc_old(OpaqueLeaf { payload: 42 }).unwrap();
    calls.set(0);
    let mut queue = vec![
        heap.borrow_current(local)
            .with_read_pin(|body| body.shade().unwrap()),
        heap.borrow_current(leaf)
            .with_read_pin(|body| body.shade().unwrap()),
    ];
    let mut deferred = Vec::new();
    let mut helper = Drain::new(heap.trace_table(), &mut queue);
    assert_eq!(helper.visit_next(Some(&mut deferred)), Some(16));
    assert_eq!(helper.visit_next(Some(&mut deferred)), Some(0));
    assert_eq!(deferred.len(), 1);
    assert_eq!(calls.get(), 0);
    assert_eq!(
        heap.borrow_current(local).mark_color(),
        crate::MarkColor::Gray
    );
    let mut collector = Drain::new(heap.trace_table(), &mut deferred);
    assert_eq!(collector.visit_next(None), Some(16));
    assert_eq!(calls.get(), 1);
    assert_eq!(
        heap.borrow_current(local).mark_color(),
        crate::MarkColor::Black
    );
}

#[test]
fn paused_helper_can_mark_local_edges_without_borrowing_the_payload() {
    use crate::{BodyTracer, Gc, GcHeap, SafeTraceable, test_support::OpaqueLeaf};
    use std::{cell::Cell, rc::Rc};

    struct Local {
        child: Gc<OpaqueLeaf>,
        visits: Rc<Cell<usize>>,
    }
    impl SafeTraceable for Local {
        const TYPE_TAG: u8 = 0x98;
        const CONCURRENT_MARKING: bool = true;
        const SNAPSHOT_HANDLES: bool = true;
        fn trace_slots_safe(&mut self, visitor: &mut BodyTracer<'_>) {
            self.visits.set(self.visits.get() + 1);
            visitor.handle(&mut self.child);
        }
        fn trace_concurrent_snapshot(
            snapshot: crate::trace::ConcurrentSnapshot<'_, Self>,
            visit: &mut crate::raw::ConcurrentSlotVisitor<'_>,
        ) -> bool {
            visit(snapshot.handle(crate::gc_field!(Local, child)));
            true
        }
    }
    let mut heap = GcHeap::new().unwrap();
    heap.set_gc_stress(0, false);
    let visits = Rc::new(Cell::new(0));
    let child = heap.alloc_old(OpaqueLeaf { payload: 5 }).unwrap();
    let owner = heap
        .alloc_old(Local {
            child,
            visits: visits.clone(),
        })
        .unwrap();
    visits.set(0);
    let pin = heap.borrow_current(owner);
    let mut local = vec![pin.with_read_pin(|body| body.shade().unwrap())];
    let mut helper = Drain::new(heap.trace_table(), &mut local);
    let mut deferred = Vec::new();
    assert_eq!(
        helper.visit_next(Some(&mut deferred)),
        Some(pin.size_bytes() as usize)
    );
    assert_eq!(helper.visit_next(Some(&mut deferred)), Some(16));
    assert_eq!(helper.visit_next(Some(&mut deferred)), None);
    assert_eq!(visits.get(), 0);
    assert!(deferred.is_empty());
    assert_eq!(pin.mark_color(), MarkColor::Black);
    assert_eq!(heap.borrow_current(child).mark_color(), MarkColor::Black);
}

#[test]
fn full_pause_drains_local_parents_and_their_only_children_before_sweep() {
    use crate::{BodyTracer, Gc, GcHeap, HandleScope, SafeTraceable, test_support::OpaqueLeaf};
    use std::thread::{ThreadId, current};
    struct Owner {
        thread: ThreadId,
        child: Gc<OpaqueLeaf>,
    }
    impl SafeTraceable for Owner {
        const TYPE_TAG: u8 = 0x96;
        fn trace_slots_safe(&mut self, visitor: &mut BodyTracer<'_>) {
            assert_eq!(self.thread, current().id());
            visitor.handle(&mut self.child);
        }
    }

    let mut heap = GcHeap::new().unwrap();
    heap.set_gc_stress(0, false);
    let scope = HandleScope::new(heap.handle_stack());
    let mut parents = Vec::new();
    // Cross the threshold for a parallel old-space drain. Only parent
    // tickets are roots, so missing a deferred walk loses its child.
    for payload in 0..2048 {
        let child = heap.alloc_old(OpaqueLeaf { payload }).unwrap();
        let owner = Owner {
            thread: current().id(),
            child,
        };
        parents.push(
            scope.local(
                heap.alloc_old_trailing_with_roots(owner, 4096, &mut |_| {})
                    .unwrap(),
            ),
        );
    }
    heap.collect_full(&mut |_| {}).unwrap();
    for (index, parent) in parents.iter().enumerate() {
        let child = parent.read(&heap, |owner| owner.child);
        assert_eq!(
            heap.borrow_current(child).read(|leaf| leaf.payload),
            index as u64
        );
    }
}
