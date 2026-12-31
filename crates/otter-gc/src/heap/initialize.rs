//! In-place initialization of unpublished cells and nursery groups.
//!
//! # Contents
//! - [InitRead] lends read access to published sources during initialization.
//! - [RunReservation] admits an exact homogeneous page interval.
//! - [Reservation] lends the checked layout for one allocation.
//! - [CellLayout] binds a checked size and tail length to the exact payload type.
//! - [WeakBirth] binds each weak registry entry to a newly installed body.
//! - Buffered and direct reservations are consumed here before returning a handle.
//! - [CellCarve] lends exclusive nursery space to a fixed group. Only completed
//!   members contribute to runtime statistics and allocation-site feedback.
//!
//! # Invariants
//! - Only the allocator selects offsets. No safepoint runs between reservation and completion. The buffer cursor
//!   advances only over initialized cells, even when a group ends early.
//! - A failed initializer leaves a filler for an already booked page range
//!   and drops the Rust body without registering a second cleanup.
//!
//! # See also
//! - [super::machine] admits groups and retires allocation buffers.

#![forbid(unsafe_code)]

use super::{GcHeap, PendingRoots};
use crate::compressed::Gc;
use crate::header::GcHeader;
use crate::observation::GcPauseTrigger;
use crate::oom::OutOfMemory;
use crate::page::{FreshCell, LARGE_OBJECT_THRESHOLD};
use crate::trace::SafeTraceable;

/// Created once on publication. Image restore stages these tickets until
/// every page has been accepted, without publishing partial registries.
pub(crate) struct WeakBirth(crate::WeakKind, crate::raw::RawGc);

impl WeakBirth {
    pub(crate) fn restored(cell: &crate::trace::TraceCell<'_>) -> Option<Self> {
        cell.weak_kind().map(|kind| Self(kind, cell.raw()))
    }

    pub(crate) fn publish(self, heap: &mut GcHeap) {
        let Self(kind, raw) = self;
        heap.ephemerons.register(kind, raw);
    }
}

/// The allocator lends one admitted layout for a single installation.
/// The resulting vacancy cannot outlive that layout.
pub(crate) struct Reservation<'a, T> {
    offset: u32,
    layout: &'a mut CellLayout<T>,
}
impl<T> Reservation<'_, T> {
    pub(crate) fn into_parts(self) -> (u32, usize, usize) {
        (self.offset, self.layout.aligned, self.layout.extra)
    }
}

/// A checked layout cannot be reused for another payload type or tail.
pub(super) struct CellLayout<T> {
    aligned: usize,
    extra: usize,
    payload: std::marker::PhantomData<fn(T) -> T>,
}

impl<T: SafeTraceable> CellLayout<T> {
    #[inline]
    pub(super) fn new(extra: usize) -> Result<Self, OutOfMemory> {
        Ok(Self {
            aligned: GcHeap::checked_cell_bytes::<T>(extra)?,
            extra,
            payload: std::marker::PhantomData,
        })
    }

    #[inline]
    pub(super) fn bytes(&self) -> usize {
        self.aligned
    }

    #[inline]
    pub(super) fn extra(&self) -> usize {
        self.extra
    }
}

/// Policy only. No caller supplies an address or a generation flag.
pub(super) enum Direct {
    Old,
    Nursery { scavenged: bool },
}

#[derive(PartialEq, Eq)]
enum Placement {
    Nursery(u32),
    YoungLarge(u32),
    Old(u32),
    OldBuffer,
    NurseryBuffer,
}

/// Borrow published source cells while filling an unpublished allocation.
/// The callback cannot collect or inspect heap allocation state through this view.
#[derive(Clone, Copy)]
pub struct InitRead<'heap>(&'heap GcHeap);

impl<'heap> InitRead<'heap> {
    #[inline]
    pub(crate) fn root_current<'s, T: 'static>(
        &self,
        scope: &'s crate::HandleScope,
        edge: Gc<T>,
    ) -> crate::Local<'s, T> {
        assert!(scope.belongs_to(self.0), "foreign handle scope");
        if !edge.is_null() {
            assert!(
                self.0
                    .raw_type_tag(edge.raw())
                    .is_some_and(|tag| self.0.trace_table().matches_root::<T>(tag)),
                "invalid published root"
            );
        }
        scope.local(edge)
    }

    /// Reload a rooted edge from the admitting heap for the destination's
    /// field. The initializer cannot allocate or collect during this transfer.
    #[inline]
    pub fn load_local<T: ?Sized>(&self, source: &crate::Local<'_, T>) -> Gc<T> {
        // Erased edges (e.g. property keys) have no registered payload type.
        // They can be transferred, but never dereferenced through this API.
        let edge = source.load(self.0);
        assert!(
            edge.is_null() || self.0.owns_region(edge.raw()),
            "invalid initializer edge"
        );
        edge
    }

    /// Pin a reloaded source for a bounded traversal. The pin is tied to
    /// both this initialization phase and the live root.
    #[inline(always)]
    pub fn borrow_local<'a, T: SafeTraceable>(
        &'a self,
        source: &'a crate::Local<'_, T>,
    ) -> crate::GcRef<'a, T> {
        source.borrow(self.0)
    }

    /// Reload a rooted input after allocation admission, without exposing
    /// the offset or access to the unpublished destination through the heap.
    #[inline]
    pub fn read_local<T: SafeTraceable, R>(
        &self,
        source: &crate::Local<'_, T>,
        f: impl FnOnce(&T) -> R,
    ) -> R {
        source.read(self.0, f)
    }

    #[inline(always)]
    pub(super) fn heap(self) -> &'heap GcHeap {
        self.0
    }
}

impl GcHeap {
    /// Lend the same source reader used by allocation initializers.
    #[inline]
    pub fn init_read(&self) -> InitRead<'_> {
        InitRead(self)
    }

    /// Reserve only after every possible collection. The pending payload is
    /// still part of the root set on the final nursery retry.
    pub(super) fn install_direct<T: SafeTraceable>(
        &mut self,
        policy: Direct,
        layout: CellLayout<T>,
        mut value: T,
        young_site: u16,
        external_visit: &mut PendingRoots<'_>,
        initialize: impl super::Initialize<T>,
    ) -> Result<Gc<T>, OutOfMemory> {
        let aligned = layout.bytes();
        let placement = self.reserve_direct(policy, aligned, &mut |visitor| {
            external_visit(visitor);
            value.trace_pending_slots_safe(visitor);
        })?;
        let cell = self.install_cell(placement, layout, value, young_site, initialize);
        self.count_runtime_alloc(T::TYPE_TAG, aligned);
        Ok(cell)
    }

    /// A small body gets at most one capacity scavenge. If survivors still
    /// fill the nursery, tenure the body so allocation can make progress.
    fn reserve_direct(
        &mut self,
        policy: Direct,
        aligned: usize,
        roots: &mut PendingRoots<'_>,
    ) -> Result<Placement, OutOfMemory> {
        if aligned > LARGE_OBJECT_THRESHOLD {
            if matches!(policy, Direct::Nursery { .. })
                && let Some(offset) = self.admit_young_large(aligned, roots)?
            {
                return Ok(Placement::YoungLarge(offset));
            }
            return self.large_space.alloc(aligned).map(Placement::Old);
        }
        if let Direct::Nursery { mut scavenged } = policy {
            loop {
                if let Some(offset) = self
                    .new_space
                    .alloc(aligned, self.young_large_space.allocated_bytes())
                {
                    return Ok(Placement::Nursery(offset));
                }
                if scavenged || self.always_allocate_depth != 0 {
                    break;
                }
                self.collect_minor_observed(roots, GcPauseTrigger::NurseryCapacity)?;
                scavenged = true;
            }
        }
        self.help_old_sweep();
        self.old_space.alloc(aligned).map(Placement::Old)
    }

    #[inline(always)]
    pub(super) fn publish_old_lab_cell<T: SafeTraceable>(
        &mut self,
        layout: CellLayout<T>,
        value: T,
        initialize: impl super::Initialize<T>,
    ) -> Gc<T> {
        let aligned = layout.bytes();
        assert!(aligned <= self.old_lab.remaining());
        let cell = self.install_cell(Placement::OldBuffer, layout, value, 0, initialize);
        self.count_runtime_alloc(T::TYPE_TAG, aligned);
        cell
    }

    /// Both buffer cursors and direct reservations stay private until the
    /// checked body has been initialized and its outgoing edges published.
    #[inline(always)]
    fn install_cell<T: SafeTraceable, I: super::Initialize<T>>(
        &mut self,
        placement: Placement,
        mut layout: CellLayout<T>,
        value: T,
        young_site: u16,
        initialize: I,
    ) -> Gc<T> {
        let aligned = layout.bytes();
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
        let site = if old { 0 } else { young_site };
        if site != 0 {
            header.set_allocation_site(site);
        }
        let marking = self.marking.is_marking();
        if placement == Placement::OldBuffer && marking {
            header.set_mark_color(crate::header::MarkColor::Black);
        }
        let storage = FreshCell::new(Reservation {
            offset,
            layout: &mut layout,
        });
        let installed = storage.install(header, value, self.init_read(), initialize);
        self.publish_cell(placement, aligned, site, installed)
    }

    #[inline(always)]
    fn publish_cell<T: SafeTraceable, W: super::TailSlot>(
        &mut self,
        placement: Placement,
        aligned: usize,
        site: u16,
        installed: crate::page::Installed<'_, T, W>,
    ) -> Gc<T> {
        let old = matches!(placement, Placement::Old(_) | Placement::OldBuffer);
        let marking = self.marking.is_marking();
        if site != 0 {
            self.allocation_sites.record_created(site);
        }
        let cell = Gc::from_installed(&installed);
        let birth_pin = super::GcRef::from_installed(&installed);
        if matches!(placement, Placement::Nursery(_) | Placement::NurseryBuffer)
            && self.trace_table.needs_cleanup(T::TYPE_TAG)
        {
            self.new_space.track_cleanup(&installed);
        }
        let (page, header, payload, words) = installed.into_parts();
        match placement {
            Placement::NurseryBuffer => self.lab.top += aligned,
            Placement::Nursery(_) => {}
            Placement::YoungLarge(_) => {} // The page itself tracks cleanup.
            Placement::OldBuffer => {
                self.old_lab.top += aligned;
                debug_assert_eq!(self.old_lab.marks_births(), marking);
            }
            Placement::Old(_) => {}
        }
        // Old parents must remember young edges. A caller-filled tail can
        // copy white old children from an unscanned source, even on a LAB
        // hit. Trace those edges here while the initialized body is pinned.
        // Zeroed group cells can still receive stores after placement.
        if old || (marking && W::TRACE_BIRTH) {
            if marking && matches!(placement, Placement::Old(_)) {
                self.marking.record_old_birth(page, header);
            }
            let mut barrier = crate::barrier::WriteBarrier::new(
                header,
                &mut self.marking,
                &mut self.remembered_parents,
            );
            let mut visit = |raw, array| {
                crate::GcEdge::from_raw(raw)
                    .is_some_and(|edge| barrier.record_edge(edge, old && array))
            };
            let mut tracer = crate::BodyTracer::birth(&mut visit);
            payload.trace_slots_safe(&mut tracer);
            if let Some(layout) = T::WORD_TRACE {
                layout.birth(birth_pin, payload, words, &mut tracer);
            }
            if marking {
                std::sync::atomic::fence(std::sync::atomic::Ordering::Release);
            }
        }
        if let Some(kind) = T::WEAK_KIND {
            WeakBirth(kind, cell.raw()).publish(self);
        }
        cell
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
        layout: CellLayout<T>,
        value: T,
        young_site: u16,
        initialize: impl super::Initialize<T>,
    ) -> Gc<T> {
        assert!(layout.bytes() <= self.lab.remaining());
        self.install_cell(
            Placement::NurseryBuffer,
            layout,
            value,
            young_site,
            initialize,
        )
    }
}

impl<'heap> CellCarve<'heap> {
    /// Read existing cells without allowing a collection.
    pub fn heap(&self) -> &GcHeap {
        self.heap
    }

    /// Install a batch without surrendering the remaining reservation.
    /// The sealed operation has no allocation or collection authority.
    #[inline(always)]
    pub(super) fn install_words<T: super::DensePayload, V: crate::GcStore, A, R>(
        &mut self,
        owner: Gc<T>,
        operation: super::publication::Input<super::publication::InstallWords<T, V, A, R>>,
    ) -> R {
        use super::publication::Access;
        (&mut *self.heap, owner).resolve_input(operation)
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
        self.place_initialized(value, extra_bytes, 0, |body: &mut T, _: InitRead<'_>| {
            initialize(body)
        })
    }

    /// Finish a group with its owner. Only the owner contributes to the
    /// young site's survival histogram. The backing cells stay untagged.
    ///
    /// # Panics
    /// The owner must be registered and exactly fill the reservation.
    #[inline]
    pub fn finish_with_owner<T: SafeTraceable>(mut self, value: T, young_site: u16) -> Gc<T> {
        assert_eq!(self.remaining(), GcHeap::cell_bytes::<T>(0));
        self.place_initialized(value, 0, young_site, |_: &mut T, _: InitRead<'_>| {})
    }

    #[inline(always)]
    pub(super) fn place_initialized<T: SafeTraceable>(
        &mut self,
        value: T,
        extra_bytes: usize,
        young_site: u16,
        initialize: impl super::Initialize<T>,
    ) -> Gc<T> {
        let layout = CellLayout::<T>::new(extra_bytes).expect("invalid group cell size");
        assert!(
            layout.bytes() <= self.remaining(),
            "group cell exceeds reservation"
        );
        assert!(
            self.heap.trace_table.registered_as::<T>(),
            "unregistered group type"
        );
        self.heap
            .publish_lab_cell(layout, value, young_site, initialize)
    }
}

/// A checked, exclusive subrange of one nursery LAB.
pub(crate) struct RunReservation<'a> {
    offset: u32,
    end: &'a mut usize,
    bytes: usize,
}
impl RunReservation<'_> {
    pub(crate) fn into_parts(self) -> (u32, usize) {
        assert!(self.bytes <= *self.end - self.offset as usize);
        (self.offset, self.bytes)
    }
}

impl CellCarve<'_> {
    /// Place equal-stride cells directly in a typed page slice. Each item owns
    /// its body and complete array, including spare slots. The key identifies
    /// the destination root independently of the physical placement order. Only completed cells
    /// advance the cursor, including if a later producer unwinds.
    ///
    /// # Panics
    /// A wrong stride, an unregistered type or a short group is rejected
    /// before the first producer runs.
    pub fn place_inline_run<T: SafeTraceable, W: super::InlineWord, const N: usize, K>(
        &mut self,
        records: impl ExactSizeIterator<Item = (K, T, [W; N])>,
        mut placed: impl FnMut(K, Gc<T>),
    ) {
        let count = records.len();
        if count == 0 {
            return;
        }
        let extra = size_of::<[W; N]>();
        let stride = GcHeap::cell_bytes::<T>(extra);
        assert_eq!(
            stride,
            crate::page::inline_offset::<T, W>() as usize + extra
        );
        assert!(
            T::INLINE_RECORD
                && T::WORD_TRACE.is_none()
                && self.heap.trace_table.registered_as::<T>()
        );
        let bytes = stride.checked_mul(count).expect("page run overflow");
        assert!(bytes <= self.remaining(), "run exceeds reservation");
        let vacancy = crate::page::Vacancy::records_for(RunReservation {
            offset: self.heap.lab.top as u32,
            end: &mut self.end,
            bytes,
        });
        let mut page = crate::page::RecordPage::new(vacancy);
        for (key, value, tail) in records {
            T::MAP.check(&value);
            let header = GcHeader::new_young(T::TYPE_TAG, stride as u32);
            let installed = page.push(header, value, tail, N);
            let cell = self
                .heap
                .publish_cell(Placement::NurseryBuffer, stride, 0, installed);
            self.heap.count_lab_cell::<T>(stride);
            placed(key, cell);
        }
    }
}
