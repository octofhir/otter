//! Consume reclamation lists while their backing pages are pinned.
//!
//! # Contents
//! - Indexed destruction after evacuation, old sweep and image restoration.
//! - [drain] retains the first failure across sweep batches and shutdown.
//! - Heap teardown for indexed and unindexed pages.
//!
//! # Invariants
//! The collector consumes each list before the corresponding pages can be
//! reused. Forwarded sources retain a header but no longer own a payload.
//! Each cursor advances before invoking a hook so an unwind cannot retry it.
//!
//! # See also
//! - [Terminal] dispatches hooks once for a checked, registered body.

#![forbid(unsafe_code)]

use super::{GcHeap, HostRefTable, Page, PublishedPage, RawGc, Terminal, TraceBody, TraceTable};
use crate::header::Evacuated;
use crate::heap::{scavenger::JoinedNursery, sweep::DeadBodies};

/// Only closed reclamation lists can issue one of these visits. Each
/// source header stays pinned through flip, page application or teardown.
pub(crate) struct CleanupTarget<'a>(RawGc, &'a TraceTable);

impl<'a> CleanupTarget<'a> {
    pub(crate) fn into_parts(self) -> (RawGc, &'a TraceTable) {
        (self.0, self.1)
    }
}

enum Indexed<'a> {
    Nursery(&'a mut HostRefTable),
    Swept(&'a mut HostRefTable),
    Shutdown,
}

impl Indexed<'_> {
    #[inline(always)]
    fn visit(self, table: &TraceTable, raw: RawGc) -> Option<Evacuated> {
        CleanupTarget(raw, table).with_body(|body, table| {
            let hosts = match self {
                Self::Shutdown => {
                    Terminal::dispose(table, body);
                    return None;
                }
                Self::Nursery(hosts) => {
                    if let Some(target) = body.header().forwarded() {
                        return Some(target);
                    }
                    hosts
                }
                Self::Swept(hosts) => {
                    debug_assert!(body.header().is_swept());
                    hosts
                }
            };
            Terminal {
                table,
                body,
                hosts: Some(hosts),
            }
            .finish();
            None
        })
    }
}

impl JoinedNursery<'_> {
    pub(in crate::heap) fn finish_cleanup(self) {
        let (new_space, trace_table, hosts) = self.into_parts();
        #[cfg(debug_assertions)]
        for page in new_space.from_pages() {
            // All helpers have joined. Even a forwarded cell retains
            // its initialized header until the semispaces flip.
            for cell in PublishedPage(page).cells() {
                let tag = cell.header().type_tag();
                if !cell.header().is_forwarded() && trace_table.needs_cleanup(tag) {
                    let offset = cell.site().offset();
                    debug_assert!(
                        new_space.tracks_cleanup(offset),
                        "young {:?} at {offset:#x} has a reclamation hook but is untracked",
                        trace_table.name(tag),
                    );
                }
            }
        }

        new_space.relocate_cleanup(|raw| Indexed::Nursery(hosts).visit(trace_table, raw));
    }
}

/// Only hook failures are recoverable. Keep cursor validation outside
/// catch_unwind and never revisit a claimed body, even if its Drop failed.
#[inline]
fn drain<I: IntoIterator>(
    result: &mut std::thread::Result<()>,
    items: I,
    mut dispose: impl FnMut(I::Item),
) {
    use std::panic::{AssertUnwindSafe, catch_unwind};
    for item in items {
        let next = catch_unwind(AssertUnwindSafe(|| dispose(item)));
        if result.is_ok() {
            *result = next;
        }
    }
}

impl DeadBodies {
    pub(in crate::heap) fn finish(
        self,
        table: &TraceTable,
        hosts: &mut HostRefTable,
    ) -> std::thread::Result<()> {
        let mut result = Ok(());
        drain(&mut result, self.into_entries(), |raw| {
            Indexed::Swept(hosts).visit(table, raw);
        });
        result
    }
}

impl Drop for GcHeap {
    fn drop(&mut self) {
        self.marking.stop_concurrent(&mut self.gc_threads);
        let mut result = self.join_old_sweep();
        self.retire_machine_labs();

        let mut old = self.old_space.pages();
        let table = &self.trace_table;
        let dispose = |result: &mut std::thread::Result<()>, page: &Page| {
            drain(result, PublishedPage(page).cells(), |cell| {
                Terminal::dispose(table, TraceBody::from_cell(&cell));
            });
        };
        for page in self.new_space.from_pages() {
            dispose(&mut result, page);
        }
        if let Some(index) = &self.restored_disposal {
            // Adopted pages have no free ranges or open tails before sweep.
            drain(&mut result, &index.bodies, |raw| {
                Indexed::Shutdown.visit(table, *raw);
            });
            old = &old[index.pages..];
        }
        for page in old
            .iter()
            .chain(self.large_space.pages())
            .chain(self.young_large_space.pages())
        {
            dispose(&mut result, page);
        }
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::Arc;

    #[test]
    fn shutdown_drains_all_spaces_before_resuming_the_first_destructor_panic() {
        struct Body(Arc<()>, Option<&'static str>);
        impl crate::SafeTraceable for Body {
            const TYPE_TAG: u8 = 1;
            fn trace_slots_safe(&mut self, _: &mut crate::BodyTracer<'_>) {}
        }
        impl Drop for Body {
            fn drop(&mut self) {
                assert!(Arc::strong_count(&self.0) > 1);
                if let Some(message) = self.1 {
                    std::panic::panic_any(message);
                }
            }
        }
        let _lock = crate::compressed::CAGE_TEST_LOCK.lock().unwrap();
        let mut heap = GcHeap::new().unwrap();
        heap.set_gc_stress(0, false);
        let held = Arc::new(());
        heap.alloc(Body(held.clone(), Some("young"))).unwrap();
        heap.alloc(Body(held.clone(), None)).unwrap();
        heap.alloc_old(Body(held.clone(), Some("old"))).unwrap();
        heap.alloc_old_trailing_with_roots(
            Body(held.clone(), None),
            crate::page::LARGE_OBJECT_THRESHOLD,
            &mut |_| {},
        )
        .unwrap();
        let failure = catch_unwind(AssertUnwindSafe(|| drop(heap))).unwrap_err();
        assert_eq!(failure.downcast_ref::<&str>(), Some(&"young"));
        assert_eq!(Arc::strong_count(&held), 1);
    }
}
