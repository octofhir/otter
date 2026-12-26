//! In-place initialization of unpublished cells and nursery groups.
//!
//! # Contents
//! - [GcHeap::install_cell] initializes one body and publishes its edges.
//! - [CellCarve] lends exclusive nursery space to a fixed group.
//!
//! # Invariants
//! - No safepoint runs between admission and completion. The buffer cursor
//!   advances only over initialized cells, even when a group ends early.
//! - A failed initializer leaves a filler for an already booked page range
//!   and drops the Rust body without registering a second cleanup.
//!
//! # See also
//! - [super::machine] admits groups and retires allocation buffers.

use super::{CellInit, GcHeap};
use crate::compressed::{Gc, cage_base};
use crate::header::GcHeader;
use crate::page::CELL_SIZE;
use crate::trace::SafeTraceable;

struct PendingCell<T> {
    header: *mut GcHeader,
    payload: *mut T,
    size: u32,
}

impl<T> Drop for PendingCell<T> {
    fn drop(&mut self) {
        // SAFETY: the guard owns the initialized Rust body and the entire
        // unpublished range until installation transfers ownership to the heap.
        unsafe {
            self.header.write(GcHeader::new_free(self.size));
            self.payload.drop_in_place();
        }
    }
}

/// The reservation determines generation, cleanup and birth accounting.
/// Old buffer bytes are already charged as live at refill during marking.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Placement {
    Nursery(u32),
    YoungLarge(u32),
    Old(u32),
    OldBuffer,
    NurseryBuffer,
}

impl GcHeap {
    /// Install the body at its final address. Only a typed handle leaves this
    /// boundary, after cleanup tracking, birth accounting and initial barriers.
    ///
    /// # Safety
    /// The caller owns a fresh aligned range of the checked cell size in the
    /// selected space. A buffer reservation must start at its current cursor.
    /// No safepoint or observer may access it before initialization finishes.
    #[inline(always)]
    pub(super) unsafe fn install_cell<T: SafeTraceable>(
        &mut self,
        placement: Placement,
        aligned: usize,
        value: T,
        extra_bytes: usize,
        tail: CellInit,
        initialize: impl FnOnce(&mut T),
    ) -> Gc<T> {
        let offset = match placement {
            Placement::Old(offset) | Placement::Nursery(offset) | Placement::YoungLarge(offset) => {
                offset
            }
            Placement::OldBuffer => self.old_lab.top as u32,
            Placement::NurseryBuffer => self.lab.top as u32,
        };
        let old = matches!(placement, Placement::Old(_) | Placement::OldBuffer);
        let header = if old {
            GcHeader::new(T::TYPE_TAG, aligned as u32)
        } else {
            GcHeader::new_young(T::TYPE_TAG, aligned as u32)
        };
        // Slow paths can change the generation after admission. Only tag
        // the final young placement, while the header is still owned here.
        let site = if old { 0 } else { tail.young_site };
        if site != 0 {
            header.set_allocation_site(site);
        }
        let size = header.size_bytes();
        assert!(align_of::<T>() <= CELL_SIZE);
        debug_assert_eq!(size as usize, GcHeap::cell_bytes::<T>(extra_bytes));
        let ptr = cage_base().wrapping_add(offset as usize).cast::<GcHeader>();
        let payload = ptr.wrapping_add(1).cast::<T>();
        // SAFETY: the checked layout fits this exclusively reserved range.
        unsafe {
            ptr.write(header);
            payload.write(value);
            let guard = PendingCell {
                header: ptr,
                payload,
                size,
            };
            tail.prepare(payload, size as usize, extra_bytes);
            initialize(&mut *payload);
            crate::cell_map::debug_check_map_word(payload);
            if site != 0 {
                self.allocation_sites.record_created(site);
            }
            std::mem::forget(guard);
        }
        let marking = self.marking.is_marking();
        match placement {
            Placement::Nursery(_) | Placement::NurseryBuffer => {
                if self.trace_table.needs_cleanup(T::TYPE_TAG) {
                    self.new_space.track_cleanup(offset);
                }
                if placement == Placement::NurseryBuffer {
                    self.lab.top += aligned;
                }
            }
            Placement::YoungLarge(_) => {} // The page itself tracks cleanup.
            Placement::OldBuffer => {
                self.old_lab.top += aligned;
                debug_assert_eq!(self.old_lab.marks_births(), marking);
                if marking {
                    // SAFETY: the exclusive reservation now contains a live header.
                    unsafe { (*ptr).set_mark_color(crate::header::MarkColor::Black) };
                }
            }
            Placement::Old(_) => {
                if marking {
                    let raw = crate::compressed::RawGc(offset);
                    // SAFETY: this body is fully initialized in the active cage.
                    let body = unsafe { crate::trace::TraceBody::resolve(&raw) };
                    self.marking.record_old_birth(&body);
                }
            }
        }
        // Old parents must remember young edges. A caller-filled young tail
        // also needs insertion barriers during marking. Fast nursery bumps
        // already have their own admission and publication rules.
        if old || (placement != Placement::NurseryBuffer && marking && !tail.zero_tail) {
            // SAFETY: trace the installed body, including its initialized tail,
            // before its handle escapes. Edges belong to this heap.
            unsafe {
                crate::trace::observe_edges(
                    |tracer| (*payload).trace_slots_safe(tracer),
                    |edge| {
                        crate::barrier::write_barrier(
                            ptr,
                            edge,
                            &mut self.marking,
                            &mut self.remembered_parents,
                        )
                    },
                );
            }
            if marking {
                std::sync::atomic::fence(std::sync::atomic::Ordering::Release);
            }
        }
        // SAFETY: the header and payload were installed together for T.
        unsafe { Gc::from_offset(offset) }
    }
}

/// A noncollecting allocation group. The heap cannot move, collect or
/// allocate elsewhere during placement. Unused capacity stays in the LAB.
///
/// ```compile_fail,E0499
/// use otter_gc::GcHeap;
/// fn cannot_collect(heap: &mut GcHeap) {
///     let group = heap.carve(64).unwrap();
///     heap.collect_full(&mut |_| {}).unwrap();
///     assert_eq!(group.remaining(), 64);
/// }
/// ```
#[must_use]
pub struct CellCarve<'heap> {
    heap: &'heap mut GcHeap,
    end: usize,
}

impl GcHeap {
    /// Borrow space for a group that fits the current nursery window.
    /// Admission never collects or publishes unused capacity.
    #[inline(always)]
    pub fn carve(&mut self, aligned: usize) -> Option<CellCarve<'_>> {
        if !self.machine_allocation_ready(aligned) {
            return None;
        }
        Some(CellCarve {
            end: self.lab.top + aligned,
            heap: self,
        })
    }

    /// Install a checked nursery cell before exposing its end to page walks.
    #[inline(always)]
    pub(super) fn initialize_young<T: SafeTraceable>(
        &mut self,
        aligned: usize,
        value: T,
        extra_bytes: usize,
        tail: CellInit,
        initialize: impl FnOnce(&mut T),
    ) -> Gc<T> {
        assert!(aligned <= self.lab.remaining());
        // SAFETY: the current window exclusively owns this checked cell.
        unsafe {
            self.install_cell(
                Placement::NurseryBuffer,
                aligned,
                value,
                extra_bytes,
                tail,
                initialize,
            )
        }
    }
}

impl<'heap> CellCarve<'heap> {
    /// Read existing cells without allowing a collection.
    pub fn heap(&self) -> &GcHeap {
        self.heap
    }

    /// Release the reservation for post-placement write barriers.
    pub fn finish(self) -> &'heap mut GcHeap {
        self.heap
    }

    /// Bytes still available to this group.
    pub fn remaining(&self) -> usize {
        self.end - self.heap.lab.top
    }

    /// Place a registered body at its final address with a zeroed tail.
    /// Panics before writing if the type is unknown or the cell cannot fit.
    #[inline(always)]
    pub fn place<T: SafeTraceable>(
        &mut self,
        value: T,
        extra_bytes: usize,
        initialize: impl FnOnce(&mut T),
    ) -> Gc<T> {
        let aligned =
            GcHeap::checked_cell_bytes::<T>(extra_bytes).expect("invalid group cell size");
        assert!(
            aligned <= self.remaining(),
            "group cell exceeds reservation"
        );
        assert!(
            self.heap.trace_table.registered_as::<T>(),
            "unregistered group type"
        );
        self.heap
            .initialize_young(aligned, value, extra_bytes, CellInit::ZEROED, initialize)
    }
}
