//! Heap liveness traps and exhaustive optional edge verification.
//!
//! # Contents
//! - Payload layout, handle liveness, and remembered-edge coverage.
//! - Post-mark closure checks and bounded failure provenance.
//!
//! # Invariants
//! - Verification never bypasses the incoming-owner garbage filter.
//! - A remembered miss stops before movement in every build profile.
//! - Both complete body walks run; incoming owners are resolved once per body.
//!
//! # See also
//! - [`super::minor`].

#![cfg_attr(not(test), forbid(unsafe_code))]

use super::GcHeap;
use crate::header::GcHeader;
use crate::page::SpaceKind;
use crate::trace::SafeTraceable;
#[path = "verification_index.rs"]
mod verification_index;

/// Refuse stale headers before borrowing the body, including in release
/// builds. Return the remaining tail bytes from that same size load.
/// A matching tag cannot detect reuse by a later object of the
/// same type. Only a traced slot preserves identity across a safepoint.
#[inline]
pub(crate) fn assert_handle_live<T: SafeTraceable>(header: &GcHeader, context: &str) -> usize {
    if !header.payload_is_current() || header.type_tag() != T::TYPE_TAG {
        stale_payload(header, context, std::any::type_name::<T>());
    }
    // This operation has a live heap pin. The forwarding bit was checked
    // above, and the pin prevents publication of a forwarding word.
    match header.pinned_tail_bytes::<T>() {
        Some(bytes) => bytes,
        None => short_cell(context),
    }
}

#[cold]
#[inline(never)]
fn short_cell(context: &str) -> ! {
    panic!("{context}: cell too small")
}

#[cold]
#[inline(never)]
fn stale_payload(header: &GcHeader, context: &str, ty: &str) -> ! {
    let reason = if header.is_forwarded() {
        "use-after-move"
    } else if header.is_swept() {
        "use-after-free"
    } else {
        "wrong tag"
    };
    panic!(
        "{reason}: {context} on {ty} (tag={:#x}), reload from a live root",
        header.type_tag()
    )
}

/// Cached `OTTER_GC_VERIFY` gate for the additional page ownership check. Read once;
/// a per-read env lookup would dominate the debug-build hot path.
fn verify_regions_enabled() -> bool {
    use std::sync::atomic::{AtomicU8, Ordering};
    static STATE: AtomicU8 = AtomicU8::new(0);
    match STATE.load(Ordering::Relaxed) {
        0 => {
            let on = std::env::var_os("OTTER_GC_VERIFY").is_some_and(|v| v != "0");
            STATE.store(if on { 2 } else { 1 }, Ordering::Relaxed);
            on
        }
        2 => true,
        _ => false,
    }
}

impl GcHeap {
    /// Check page ownership before even resolving the header. Inactive
    /// nursery pages can already be decommitted. This cannot detect reuse
    /// of the same offset in a later generation.
    #[inline]
    pub(super) fn verify_access<T: ?Sized>(&self, handle: crate::Gc<T>) {
        if cfg!(debug_assertions) && verify_regions_enabled() && !handle.is_null() {
            assert!(
                self.owns_region(handle.raw()),
                "foreign or evacuated GC handle"
            );
        }
    }

    /// `OTTER_GC_VERIFY`: before a scavenge, every young child an old cell
    /// holds is reached by a trace the scavenge runs: of a remembered parent
    /// or of a young cell, either of which may walk storage it keeps out of
    /// line (an object's old slot slab). A miss names a store no generational barrier saw: the
    /// scavenge would move the child and leave that slot pointing at its
    /// forwarded copy. Reports the holder's tag and the slot's byte offset,
    /// and the cell referencing it; an unreferenced holder is garbage no
    /// trace reads. A remembered parent counts as traced in full: a type
    /// whose re-trace reads only its dirty interval (an element slab) is
    /// checked no closer than that, since reading the interval consumes it.
    /// A reported miss is fatal before the scavenge can move its child and
    /// leave the unvisited slot stale, including in optimized builds.
    pub(super) fn verify_remembered_complete(&mut self) {
        let mut pages = self.stopped_pages();
        let old = |kind| matches!(kind, SpaceKind::Old | SpaceKind::Large);
        let mut headers = verification_index::Headers::default();
        let mut covered = verification_index::SlotCoverage::default();
        // Holder of each referenced cell, to name a reported cell's owner.
        let mut holder = verification_index::ReferenceOwners::default();
        pages.visit(
            |_| true,
            |kind, cell| {
                let offset = cell.raw().0;
                headers.insert(offset, (cell.header(), kind));
                let traced = !old(kind) || cell.header().is_remembered();
                cell.trace(&mut crate::trace::body_tracer(&mut |slot| {
                    if traced {
                        covered.insert(slot.address());
                    }
                    let child = slot.load().0;
                    if child != 0 {
                        holder.insert(child, offset);
                    }
                }));
            },
        );
        let mut reported = 0usize;
        pages.visit(old, |kind, cell| {
            let offset = cell.raw().0;
            // The incoming-owner index is immutable throughout this
            // walk. Resolve it once per body, including bodies whose
            // slots are covered by another trace. Still trace every
            // body: out-of-line storage coverage remains exhaustive.
            let owner = holder.get(offset);
            let header = cell.header();
            cell.trace(&mut crate::trace::body_tracer(&mut |slot| {
                let raw = slot.load().0;
                // An unreferenced cell is garbage the next full
                // collection reclaims. Filter it before probing slot
                // coverage or dereferencing a possibly stale child.
                let Some(owner) = owner else {
                    return;
                };
                if raw == 0 || covered.contains(&(slot.address())) {
                    return;
                }
                // A garbage holder may still have stale edges. Only a
                // current young cell needs remembered coverage.
                let Some(&(child, child_space)) = headers.get(&raw) else {
                    return;
                };
                if child.is_young() && reported < 16 {
                    reported += 1;
                    let (owner_header, owner_space) = headers[&owner];
                    eprintln!(
                        "OTTER_GC_VERIFY: old cell {offset:#x} (tag {:#x}, {} bytes) holds \
                             young cell {raw:#x} (tag {:#x}) at byte {} that no traced cell \
                             reaches; referenced by {:#x} (tag {:#x}, young {}, remembered {}); \
                             spaces {:?}/{:?}/{:?} flags {:#x}/{:#x}",
                        header.type_tag(),
                        header.size_bytes(),
                        child.type_tag(),
                        slot.address()
                            .wrapping_sub(std::ptr::from_ref(header).addr()),
                        owner,
                        owner_header.type_tag(),
                        owner_header.is_young(),
                        owner_header.is_remembered(),
                        kind,
                        owner_space,
                        child_space,
                        header.diagnostic_flags(),
                        owner_header.diagnostic_flags(),
                    );
                    if std::env::var_os("OTTER_GC_VERIFY_BT").is_some() {
                        eprintln!("{}", std::backtrace::Backtrace::force_capture());
                    }
                }
            }));
        });
        assert_eq!(reported, 0, "GC remembered-set verification failed");
    }

    /// `OTTER_GC_VERIFY`: after the final drain, every marked old cell's old
    /// children are marked. A miss names a store no barrier saw.
    pub(super) fn verify_marking_closed(&mut self) {
        let mut pages = self.stopped_pages();
        let mut headers = verification_index::Headers::default();
        pages.visit(
            |_| true,
            |kind, cell| {
                headers.insert(cell.raw().0, (cell.header(), kind));
            },
        );
        pages.visit(|kind| kind != SpaceKind::NewFrom, |_, cell| {
                if !cell.header().is_marked() {
                    return;
                }
                let header = cell.header();
                let offset = cell.raw().0;
                cell.edges(|edge| {
                    let raw = edge.0;
                    if raw == 0 {
                        return;
                    }
                    let Some(&(child, _)) = headers.get(&raw) else {
                        panic!(
                            "OTTER_GC_VERIFY: marked cell {:#x} (tag {:#x}) points outside live cells at {raw:#x}",
                            offset, header.type_tag(),
                        );
                    };
                    if !child.is_young() && !child.is_marked() {
                        panic!(
                            "OTTER_GC_VERIFY: marked cell {:#x} (tag {:#x}) points at unmarked \
                             old cell {raw:#x} (tag {:#x})",
                            offset,
                            header.type_tag(),
                            child.type_tag(),
                        );
                    }
                });
            });
    }
}
