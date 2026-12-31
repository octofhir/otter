//! Phase-bound strong and weak scans during a nursery pause.
//!
//! # Contents
//! - [Scan] distinguishes exclusive walks and joined weak reads.
//! - Strong slots return the forwarding decision directly to dirty ranges.
//! - [NurseryAccess] grants forwarding only for a borrowed relocation slot.
//! - [ScanGrant] binds one exclusive scan to the owning trace table.
//! - [Deferred] transfers thread-local tickets to the owning collector.
//! - [WeakPhase] joins every worker before the serial ephemeron fixpoint.
//!
//! # Invariants
//! - A weak observation never binds a payload. Only a resolved live
//!   table can issue an ephemeron visitor after the strong drain.
//! - A scan consumes its ticket and finishes the body visit before another
//!   queued copy may run. No address or payload borrow survives the callback.
//!
//! # See also
//! - [super::evacuation] publishes each copy exactly once.

#![forbid(unsafe_code)]

use super::*;
use crate::trace::{TraceBody, TraceCell};

/// Only the strong-slot path may issue a forwarding claim. Its borrow ends
/// inside the cage callback and can neither be copied nor sent to a helper.
pub(crate) struct NurseryAccess<'pin>(TraceBody<'pin>);

impl<'pin> NurseryAccess<'pin> {
    #[inline(always)]
    pub(crate) fn into_body(self) -> TraceBody<'pin> {
        self.0
    }
}

static_assertions::assert_not_impl_any!(NurseryAccess<'static>: Clone, Copy, Send, Sync);

use claims::{Joined, Remembered};

/// Issued only for a claimed copy, a remembered parent or a table
/// proven live during the joined weak pass. A borrowed slot cannot issue it.
pub(crate) struct ScanGrant<'table, 'pin>(&'table TraceTable, TraceBody<'pin>);

impl<'table, 'pin> ScanGrant<'table, 'pin> {
    #[inline(always)]
    pub(crate) fn into_parts(self) -> (&'table TraceTable, TraceBody<'pin>) {
        (self.0, self.1)
    }
}

/// Borrow the worker group that owns the current source and destination
/// pages. A resolved weak copy inherits the same group's registrations.
pub(crate) struct ScanTarget<'a>(&'a Shared, RawGc);

impl<'a> ScanTarget<'a> {
    #[inline(always)]
    pub(crate) fn into_parts(self) -> (RawGc, &'a TraceTable) {
        (self.1, &self.0.trace_table)
    }
}

/// Keep four-byte tickets in separate batches. The collector must use
/// the remembered visitor for dirty parents, even after a handoff.
#[derive(Default)]
pub(super) struct Deferred {
    copies: Vec<PendingTrace>,
    parents: Vec<Remembered>,
}

enum Scan<'a> {
    Copy(PendingTrace),
    Remembered(Remembered),
    Weak(&'a Joined, RawGc, Option<WeakPass<'a>>),
}

impl Worker<'_> {
    /// A root, strong field or activated ephemeron value lends exactly
    /// one relocation slot. Only this operation can forward its target.
    #[inline(always)]
    pub(super) fn visit(&mut self, slot: RelocationSlot<'_>, parent: Parent<'_>) -> bool {
        match parent {
            Parent::Root => self.stats.root_slots_scanned += 1,
            Parent::Old(_) => self.stats.slots_scanned += 1,
            Parent::WeakOld(_) | Parent::Young(_) => {}
        }
        let raw = slot.load();
        if raw.is_null() {
            return false;
        }
        let shared = self.shared;
        ScanTarget(shared, raw).with_body(|body, table| {
            if shared.verify {
                verify_child_slot(
                    table,
                    slot.address(),
                    raw.offset(),
                    body.header(),
                    parent.header(),
                );
            }
            self.relocate(NurseryAccess(body), slot, parent)
        })
    }

    #[inline(always)]
    fn relocate(
        &mut self,
        access: NurseryAccess<'_>,
        slot: RelocationSlot<'_>,
        parent: Parent<'_>,
    ) -> bool {
        let young = access.evacuation_target(
            &self.shared.trace_table,
            matches!(parent, Parent::Old(_)),
            |target| {
                let copy = match target {
                    EvacuationTarget::Old => return false,
                    EvacuationTarget::Large(pin) => {
                        if pin.header().is_young() {
                            self.promote_large(pin);
                        }
                        return false;
                    }
                    EvacuationTarget::Survivor => return true,
                    EvacuationTarget::Forwarded(copy) => copy,
                    EvacuationTarget::Claimed { cell, promote } => self.evacuate(cell, promote),
                };
                slot.relocate(RawGc(copy.offset()));
                self.stats.slot_updates += 1;
                !copy.promoted()
            },
        );
        if young && let Parent::Old(parent) | Parent::WeakOld(parent) = parent {
            self.remember(parent);
            return true;
        }
        false
    }

    /// Re-trace one claimed chunk of remembered parents — the old/large
    /// objects the write barrier (and the prior scavenge's re-dirty path)
    /// recorded as holding an old→young edge. Each is a root for the young
    /// collection: re-tracing it reaches every young edge through the
    /// current body. Type-owned dirty ranges may skip clean old edges
    /// without retaining raw slot addresses. A parent's remembered bit is
    /// cleared just before it is traced, so the re-dirty path re-records
    /// (and re-sets the bit on) a parent that still points young; only the
    /// worker tracing a parent reads or sets its bit. `false` once every
    /// chunk is claimed.
    pub(super) fn trace_next_remembered(&mut self) -> bool {
        let Some(parents) = self.shared.claim_parents() else {
            return false;
        };
        self.stats.dirty_cards_scanned += parents.len();
        for parent in parents {
            self.scan(Scan::Remembered(parent));
        }
        true
    }

    #[inline]
    pub(super) fn trace_copy(&mut self, ticket: PendingTrace) {
        self.scan(Scan::Copy(ticket));
    }

    /// Prefer sharing batches whose next scan can actually run on a helper.
    /// This is a scheduling hint. Each received ticket is checked separately.
    #[inline]
    pub(super) fn next_parallel(&self) -> bool {
        let next = self.local.last().expect("nonempty donation");
        ScanTarget(self.shared, RawGc(next.entry().offset()))
            .with_body(|body, table| table.can_share_copy(body.header().type_tag()))
    }

    /// Bind matching registrations only after rejecting dead remembered
    /// entries and resolving weak targets. A table that did not move can
    /// use the first header lookup directly. A weak key needs no binding.
    #[inline(always)]
    fn scan(&mut self, scan: Scan<'_>) -> Option<RawGc> {
        let raw = match &scan {
            Scan::Copy(ticket) => RawGc(ticket.entry().offset()),
            Scan::Remembered(parent) => parent.raw(),
            Scan::Weak(_, raw, _) => *raw,
        };
        if raw.is_null() && matches!(scan, Scan::Weak(..)) {
            return None;
        }
        let shared = self.shared;
        // Only a queue ticket, claimed range or joined
        // weak pass can supply a source. Payload access needs ScanGrant.
        ScanTarget(shared, raw).with_body(|body, table| {
            let header = body.header();
            if let Scan::Weak(joined, _, pass) = scan {
                if header.is_young() && body.space() != SpaceKind::NewTo {
                    let live = RawGc(header.forwarded()?.offset());
                    self.stats.slot_updates += 1;
                    if let Some(pass) = pass {
                        ScanTarget(shared, live).with_body(|copy, table| {
                            ScanGrant(table, copy)
                                .with_cell(|cell| self.visit_keys(joined, cell, pass))
                        });
                    }
                    return Some(live);
                }
                if let Some(pass) = pass {
                    ScanGrant(table, body).with_cell(|cell| self.visit_keys(joined, cell, pass));
                }
                return Some(raw);
            }
            if let Some(deferred) = &mut self.deferred
                && !table.parallel_trace(header.type_tag())
            {
                match scan {
                    Scan::Remembered(parent) => deferred.parents.push(parent),
                    Scan::Copy(ticket) => {
                        // A copy without young children needs no relocation
                        // or remembered entry. Verification always inspects
                        // the actual physical slots on the collector.
                        if !shared.verify
                            && let Some(slots) = ScanGrant(table, body).scan_copy()
                        {
                            if ticket.entry().promoted() {
                                self.stats.slots_scanned += slots;
                            }
                            return Some(raw);
                        }
                        deferred.copies.push(ticket)
                    }
                    Scan::Weak(..) => unreachable!("weak visits require joined helpers"),
                }
                return None;
            }
            let remembered = matches!(scan, Scan::Remembered(_));
            if remembered {
                header.clear_remembered();
                if header.size_bytes() == 0 || header.is_swept_settled() {
                    return None;
                }
                self.stats.objects_retraced += 1;
            }
            let old = remembered || matches!(scan, Scan::Copy(ticket) if ticket.entry().promoted());
            ScanGrant(table, body).with_cell(|cell| self.visit_strong(cell, old, remembered));
            Some(raw)
        })
    }

    #[inline]
    fn visit_strong(&mut self, cell: &mut TraceCell<'_>, old: bool, remembered: bool) {
        let parent = if old {
            Parent::Old(cell.header_pin())
        } else {
            Parent::Young(cell.header_pin())
        };
        let mut visit = |slot: RelocationSlot<'_>| self.visit(slot, parent);
        let mut visitor = crate::BodyTracer::evacuation(&mut visit);
        if remembered {
            cell.trace_remembered(&mut visitor);
        } else {
            cell.trace(&mut visitor);
        }
    }

    fn visit_keys(&mut self, joined: &Joined, table: &mut TraceCell<'_>, mut pass: WeakPass<'_>) {
        let pin = table.header_pin();
        let parent = if pin.header().is_young() {
            Parent::Young(pin)
        } else {
            // A promoted large object already cleared its young bit, even
            // before its page is transferred into the old large space.
            Parent::WeakOld(pin)
        };
        table.ephemerons(&mut |key, values| {
            if key.is_null() {
                return;
            }
            let Some(target) = self.scan(Scan::Weak(joined, *key, None)) else {
                match &mut pass {
                    WeakPass::Activate(pending) => **pending = true,
                    WeakPass::Prune => {
                        *key = RawGc::NULL;
                        self.stats.slot_updates += 1;
                    }
                }
                return;
            };
            if *key != target {
                *key = target;
            }
            if matches!(pass, WeakPass::Activate(_)) {
                values(&mut |edge| {
                    self.visit(
                        RelocationSlot::compressed(std::cell::Cell::from_mut(edge)),
                        parent,
                    );
                });
            }
        });
    }
}

/// Only the main worker enters this phase. Its queues stay private until
/// all conditional edges have converged and weak observers are rewritten.
pub(super) struct WeakPhase<'s> {
    worker: Worker<'s>,
    joined: Joined,
}

enum WeakPass<'a> {
    Activate(&'a mut bool),
    Prune,
}

impl<'s> WeakPhase<'s> {
    pub(super) fn finish(
        mut self,
        tables: &mut crate::ephemeron::EphemeronRegistry,
        process_weak: &mut crate::heap::WeakRefProcessor<'_>,
    ) -> WorkerOutput {
        self.process_ephemeron_fixpoint(tables);
        tables.finish_relocation(|raw| self.resolve(raw));
        process_weak(&mut |raw| self.resolve(raw));
        self.worker.finish()
    }

    #[inline]
    fn resolve(&mut self, raw: RawGc) -> Option<RawGc> {
        self.worker.scan(Scan::Weak(&self.joined, raw, None))
    }

    fn visit_table(&mut self, raw: RawGc, pass: WeakPass<'_>) -> Option<RawGc> {
        self.worker.scan(Scan::Weak(&self.joined, raw, Some(pass)))
    }

    /// Keep unresolved tables and keys until a complete pass evacuates
    /// nothing. Rewriting an already forwarded offset is not progress.
    fn process_ephemeron_fixpoint(&mut self, tables: &mut crate::ephemeron::EphemeronRegistry) {
        if tables.is_empty() {
            return;
        }
        loop {
            debug_assert!(self.worker.local.is_empty());
            let mut pending_tables = false;
            let mut pending_keys = false;
            for entry in tables.handles_mut() {
                let live = self.visit_table(*entry, WeakPass::Activate(&mut pending_keys));
                if let Some(raw) = live {
                    *entry = raw;
                } else {
                    pending_tables = true;
                }
            }
            // No helper can steal tickets here. Every new survivor, including
            // an in-place large promotion, queues exactly one private walk.
            // Forwarding an already live edge queues nothing.
            let activated = !self.worker.local.is_empty();
            self.worker.drain_local();
            if !pending_tables && !pending_keys {
                return;
            }
            if activated {
                continue;
            }
            // A later table can no longer rescue a skipped key or table.
            // Revisit owners rather than retaining borrowed key addresses.
            tables.relocate(|entry| {
                if !pending_keys {
                    return self.resolve(entry);
                }
                self.visit_table(entry, WeakPass::Prune)
            });
            return;
        }
    }
}

mod claims {
    //! The scanner can borrow these permissions but cannot mint them.
    //!
    //! # Contents
    //! - One unique ticket per remembered parent and a serial drain proof.
    //!
    //! # Invariants
    //! Only the atomic chunk winner receives tickets. Only the worker
    //! that drained and joined the same job enters the weak phase.
    //!
    //! # See also
    //! - [super::Scan] consumes these permissions.
    #![forbid(unsafe_code)]
    use super::*;

    /// Issued once after all helpers have finished. A weak read must borrow
    /// this proof, including header-only observations made inside a table walk.
    pub(super) struct Joined(std::marker::PhantomData<*mut ()>);

    /// One ticket from the unique slice won by this worker. The walk
    /// consumes the ticket before re-dirtying can record the parent again.
    pub(super) struct Remembered(RawGc);

    impl Shared {
        pub(super) fn claim_parents(
            &self,
        ) -> Option<impl ExactSizeIterator<Item = Remembered> + '_> {
            let total = self.remembered.len();
            let end = |start: usize| start.saturating_add(REMEMBERED_CHUNK).min(total);
            let start = self
                .next_remembered
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |start| {
                    (start < total).then(|| end(start))
                })
                .ok()?;
            Some(
                self.remembered[start..end(start)]
                    .iter()
                    .copied()
                    .map(Remembered),
            )
        }
    }

    impl Remembered {
        #[inline(always)]
        pub(super) fn raw(&self) -> RawGc {
            self.0
        }
    }

    impl<'s> WeakPhase<'s> {
        /// No worker can start serial processing before the drain has joined.
        pub(in crate::heap::scavenger) fn join(
            mut main: Worker<'s>,
            helper: Option<Arc<Shared>>,
            threads: &mut crate::gc_threads::GcThreads,
        ) -> Self {
            // 2) Remembered parents and every copied body, on every worker.
            if let Some(shared) = helper {
                assert!(
                    std::ptr::eq(main.shared, shared.as_ref()),
                    "foreign nursery workers"
                );
                threads.run(
                    || main.drain(),
                    move || {
                        shared.pool.join();
                        let mut worker = Worker::new(&shared, Some(Deferred::default()));
                        worker.drain();
                        let output = worker.finish();
                        shared
                            .finished
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .push(output);
                    },
                );
                // No helper may create an exclusive borrow of a thread-local
                // body. Consume the original tickets before any weak decision.
                let mut finished = main.shared.finished.lock().unwrap();
                for output in finished.iter_mut() {
                    let deferred = output.deferred.take().expect("helper output");
                    for parent in deferred.parents {
                        main.scan(Scan::Remembered(parent));
                    }
                    main.drain_local();
                    for ticket in deferred.copies {
                        main.trace_copy(ticket);
                        main.drain_local();
                    }
                }
            } else {
                main.drain();
            }

            Self {
                worker: main,
                joined: Joined(std::marker::PhantomData),
            }
        }
    }
}
