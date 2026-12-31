//! Phase-specific projections into pinned storage.
//!
//! # Contents
//! [Tail] binds an owner layout and a physical limit to every suffix read.
//! Scalar tables share one checked extent for live reads, stores and pruning.
//! The private exclusive module fixes the tail type before any mutable projection.
//! Single fields retain their concrete type. Only arrays carry slice metadata.
//! [Resident] borrows the fixed value once and retains a separate bounded tail.
//! Page ownership is read from the typed table without projecting cage bytes.
//! Typed heap pins check the body before lending it. Erased edges only mark.
//! [Restoring] repairs copied fields without first interpreting their bytes.
//! Typed borrows, shared native windows, atomic property stores and registered nursery moves.
//!
//! # Invariants
//! The mapping retains provenance for the entire allocation. No shared
//! reference to a whole T exists during a concurrent field load.
//!
//! # See also
//! [crate::trace::snapshot] issues the atomic layout permissions.

#![deny(unsafe_code)]

mod exclusive;
pub(crate) use exclusive::Owner;
use exclusive::region::Tail;

use super::{GcHeader, Gray, HEADER_SIZE, PageCell, RawGc, SpaceKind};
use crate::page::PageHeader;
use crate::trace::{
    SafeTraceable,
    snapshot::{AtomicPrefix, Sampled, SnapshotWord},
};
use std::num::NonZeroU32;

impl TraceBody<'_> {
    /// Only the registration, scan and mark grants below can call this
    /// directly. A raw coordinate carries no evidence of lifetime. Neither
    /// the body nor its header can be returned by the callback.
    #[inline(always)]
    fn lend<R>(raw: RawGc, visit: impl for<'pin> FnOnce(TraceBody<'pin>) -> R) -> R {
        visit(TraceBody {
            site: NonZeroU32::new(raw.offset()).expect("null trace target"),
            pin: std::marker::PhantomData,
        })
    }
}

// Erasure permits these fixed marking operations only. No erased
// edge can select a payload projection or export a trace body.
impl crate::GcEdge {
    /// Only a winning transition queues an old child.
    #[inline]
    pub(crate) fn shade(self) -> Option<Gray> {
        TraceBody::lend(self.raw(), |body| body.shade())
    }

    /// A young child can require remembering but never enters the old
    /// worklist. Read its generation only if the parent needs that decision.
    #[inline]
    pub(crate) fn mark_store(
        self,
        marking: Option<&mut crate::marking::MarkingState>,
        remember: bool,
    ) -> bool {
        TraceBody::lend(self.raw(), |body| {
            if remember && body.header().is_young() {
                return true;
            }
            if let Some(marking) = marking {
                marking.shade_body(&body);
            }
            false
        })
    }

    #[inline]
    pub(crate) fn mark(self, marking: &mut crate::marking::MarkingState) {
        TraceBody::lend(self.raw(), |body| marking.shade_body(&body));
    }
}

impl<T: ?Sized> crate::Gc<T> {
    /// Header-only observations cannot retain the header across a pause.
    #[inline]
    pub(crate) fn with_header<R>(self, visit: impl FnOnce(&GcHeader) -> R) -> Option<R> {
        let edge = crate::GcEdge::from_gc(self)?;
        Some(TraceBody::lend(edge.raw(), |body| visit(body.header())))
    }
}

impl<T: SafeTraceable> crate::GcRef<'_, T> {
    /// Only a typed pin can request a body. Check the registration's
    /// tag and fixed extent before lending it to the operation.
    #[inline(always)]
    pub(crate) fn with_current_body<R>(
        &self,
        context: &'static str,
        visit: impl FnOnce(TraceBody<'_>) -> R,
    ) -> R {
        self.with_current_extent(context, |body, _| visit(body))
    }

    /// Hold the layout lock across the edit without giving the writer
    /// a header reference that outlives the write pin.
    #[inline(always)]
    pub(crate) fn with_edit_extent<R>(
        &self,
        context: &'static str,
        lock: bool,
        edit: impl FnOnce(TraceBody<'_>, usize) -> R,
    ) -> R {
        self.with_current_extent(context, |body, bytes| {
            if lock && !body.header().is_young() {
                body.pinned_header().with_layout_lock(|| edit(body, bytes))
            } else {
                edit(body, bytes)
            }
        })
    }

    /// Reuse the checked extent before the pin expires. A caller cannot
    /// detach a length from its cell and ask for a larger projection.
    #[inline(always)]
    pub(crate) fn with_current_extent<R>(
        &self,
        context: &'static str,
        visit: impl FnOnce(TraceBody<'_>, usize) -> R,
    ) -> R {
        let raw = RawGc(self.offset());
        if raw.is_null() {
            crate::heap::null_payload();
        }
        TraceBody::lend(raw, |body| {
            let tail = crate::heap::assert_handle_live::<T>(body.header(), context);
            visit(body, tail)
        })
    }
}

impl crate::marking::MarkTicket<'_> {
    /// The borrowed drain keeps the popped cell alive until this visit ends.
    #[inline(always)]
    pub(crate) fn with_body<R>(self, visit: impl for<'pin> FnOnce(TraceBody<'pin>) -> R) -> R {
        let entry = self.entry();
        TraceBody::lend(entry.raw(), visit)
    }
}

impl crate::heap::scavenger::ScanTarget<'_> {
    /// The scan owns its source and trace table until the semispace flip.
    #[inline(always)]
    pub(crate) fn with_body<R>(
        self,
        visit: impl for<'pin> FnOnce(TraceBody<'pin>, &super::TraceTable) -> R,
    ) -> R {
        let (raw, table) = self.into_parts();
        TraceBody::lend(raw, |body| visit(body, table))
    }
}

impl crate::heap::walk::CleanupTarget<'_> {
    /// Resolution borrows the registrations of the list being drained.
    #[inline(always)]
    pub(crate) fn with_body<R>(
        self,
        visit: impl for<'pin> FnOnce(TraceBody<'pin>, &super::TraceTable) -> R,
    ) -> R {
        let (raw, table) = self.into_parts();
        TraceBody::lend(raw, |body| visit(body, table))
    }
}

impl Sampled<'_> {
    /// A snapshot job pins the page even when allocation of the sampled
    /// nursery cell is in progress. Only old cells can be shaded here.
    #[inline(always)]
    pub(in crate::trace) fn with_old<R>(
        self,
        read: impl for<'pin> FnOnce(TraceBody<'pin>) -> Option<R>,
    ) -> Option<R> {
        let edge = self.raw();
        match PageHeader::sampled_space(edge) {
            SpaceKind::NewFrom | SpaceKind::NewTo | SpaceKind::NewLarge => None,
            SpaceKind::Old | SpaceKind::Large => TraceBody::lend(edge, read),
        }
    }
}

/// An initialized header pinned by a page borrow or a collector phase.
/// The phase pins an index, never a borrowed address. A shared header
/// reference alone cannot authorize access to adjacent bytes.
#[repr(transparent)]
pub(crate) struct TraceBody<'a> {
    site: NonZeroU32,
    pin: std::marker::PhantomData<(&'a GcHeader, *mut ())>,
}

const _: () = assert!(size_of::<Option<TraceBody<'_>>>() == 4);

impl<'a> TraceBody<'a> {
    #[inline]
    fn page(&self) -> &PageHeader {
        PageHeader::for_body(self)
    }

    #[inline]
    pub(crate) fn site(&self) -> NonZeroU32 {
        self.site
    }

    #[inline]
    pub(crate) fn raw(&self) -> RawGc {
        RawGc(self.site.get())
    }

    /// A single winning white-to-gray transition owns the queue entry.
    #[inline]
    pub(crate) fn shade(&self) -> Option<Gray> {
        self.header().try_shade_old().then(|| Gray::new(self.raw()))
    }

    #[inline]
    pub(crate) fn space(&self) -> crate::page::SpaceKind {
        self.page().space()
    }

    pub(crate) fn from_cell(cell: &PageCell<'a>) -> Self {
        Self {
            site: NonZeroU32::new(cell.site().offset()).expect("published header"),
            pin: std::marker::PhantomData,
        }
    }

    #[inline]
    pub(crate) fn header(&self) -> &GcHeader {
        self.pinned_header()
    }

    #[inline]
    pub(crate) fn account_live(&self) -> usize {
        self.page().account_live(self.header())
    }
}

/// Write-only access to a copied body before it owns its host resources.
/// A field can be replaced, but its previous contents cannot be borrowed.
///
/// ```compile_fail,E0614
/// use otter_gc::{trace::Restoring, test_support::OpaqueLeaf};
/// fn read(body: Restoring<'_, OpaqueLeaf>) -> u64 {
///     (*body).payload
/// }
/// ```
///
/// ```compile_fail,E0308
/// use otter_gc::{gc_field, trace::Restoring, test_support::OpaqueLeaf};
/// fn mismatch(mut body: Restoring<'_, OpaqueLeaf>) {
///     body.write(gc_field!(OpaqueLeaf, payload), String::new());
/// }
/// ```
pub struct Restoring<'page, T> {
    body: TraceBody<'page>,
    owner: std::marker::PhantomData<fn(T) -> T>,
}

impl<'page, T: crate::trace::SeverRestoredPayload> Restoring<'page, T> {
    pub(in crate::trace) fn repair(cell: super::TraceCell<'page>) {
        assert_eq!(
            cell.layout.ty,
            std::any::TypeId::of::<T>(),
            "wrong image payload type"
        );
        T::sever_restored_payload(Self {
            body: cell.body,
            owner: std::marker::PhantomData,
        });
    }
}

impl<T> Restoring<'_, T> {
    /// Initialize one field directly in the page. Neither T nor the
    /// displaced field needs to be a valid Rust value during this call.
    #[inline]
    pub fn write<F>(&mut self, field: crate::GcField<T, F>, value: F) {
        self.field_slot(field).write(value);
    }
}

impl<'pin, T: crate::heap::WordPayload> Tail<'pin, T> {
    #[inline(always)]
    fn words(&self) -> &'pin [T::Word] {
        const {
            assert!(size_of::<T::Word>() == size_of::<u64>());
        }
        let count = self.bytes() / size_of::<u64>();
        self.prefix(count)
    }
}

impl<'a, T: SafeTraceable, W: SnapshotWord> AtomicPrefix<'a, T, W> {
    #[inline(always)]
    pub(in crate::trace) fn project(self) -> Option<&'a [W::Atomic]> {
        let (body, count) = self.into_parts();
        let offset = crate::page::fixed_bytes::<T>();
        let bytes = body.header().pinned_tail_bytes::<T>()?;
        if count > bytes / size_of::<W::Atomic>() || !offset.is_multiple_of(align_of::<W::Atomic>())
        {
            return None;
        }
        Some(body.tail::<T>(bytes).prefix(count))
    }
}

impl<'pin> TraceBody<'pin> {
    #[inline]
    pub(crate) fn copy_image_payload(
        grant: crate::heap_image::ImagePayload<'_>,
        dst: &mut [u8],
    ) -> Result<(), crate::ImageError> {
        let (table, body) = grant.into_parts();
        let type_tag = body.header().type_tag();
        let cell = table
            .checked_cell(body)
            .ok_or(crate::ImageError::UnregisteredTypeTag { type_tag })?;
        let write =
            cell.layout
                .write_image
                .ok_or_else(|| crate::ImageError::MissingImageWriter {
                    type_name: (cell.layout.name)(),
                })?;
        write(cell.body, dst);
        Ok(())
    }

    pub(in crate::trace) fn write_image<T: SafeTraceable>(self, dst: &mut [u8]) {
        let resident = self.resident::<T>(dst.len() - crate::page::fixed_bytes::<T>());
        T::IMAGE_WRITER.expect("registered image writer")(&resident, dst);
    }

    #[inline(always)]
    fn resident<T: SafeTraceable>(&self, bytes: usize) -> Resident<'pin, T> {
        Resident {
            fixed: self.read_typed(),
            tail: self.tail(bytes),
        }
    }
}

/// A fixed body and its checked physical tail, borrowed in the same phase.
/// The fixed borrow cannot be widened to include a concurrently writable slot.
pub struct Resident<'pin, T> {
    fixed: &'pin T,
    tail: Tail<'pin, T>,
}

impl<T: SafeTraceable> std::ops::Deref for Resident<'_, T> {
    type Target = T;
    #[inline(always)]
    fn deref(&self) -> &T {
        self.fixed
    }
}

impl<T: crate::heap::DensePayload> Resident<'_, T> {
    /// Physical reservation of a mixed bank. The layout owner must select
    /// initialized entries using the live bounds in this same resident.
    pub fn image_words(&self) -> &[u64] {
        self.tail.words()
    }
}

impl<T: crate::heap::WordPayload> Resident<'_, T>
where
    T::Word: crate::trace::ImageScalar,
{
    /// Serialize a complete, initialized word bank. A mixed or opaque
    /// reservation cannot implement the scalar bound on its word type.
    pub fn write_image_words(&self, dst: &mut [u8]) {
        let words: &[T::Word] = self.tail.words();
        crate::trace::ImageScalar::write_image_scalar(words, dst);
    }
}

impl<'pin, T: SafeTraceable> Resident<'pin, T> {
    /// Start of this cell's trailing data in a payload image. Excludes
    /// the GC header but includes the prefix's final alignment padding.
    #[doc(hidden)]
    #[inline(always)]
    pub const fn image_tail_offset(&self) -> usize {
        crate::page::fixed_bytes::<T>()
    }

    #[inline(always)]
    pub(crate) fn handles(&self) -> &[crate::Gc<()>] {
        let Some(crate::trace::WordTrace(crate::trace::WordWalk::Handles(count))) = T::WORD_TRACE
        else {
            panic!("missing compressed handle layout");
        };
        self.tail.prefix(count(self))
    }

    #[inline(always)]
    pub(crate) fn read_units<W: crate::heap::InlineWord>(&self, count: usize) -> &[W] {
        self.tail.prefix(count)
    }
}

impl<T: SafeTraceable> crate::GcRef<'_, T> {
    /// Bind the fixed body and its physical extent to one callback.
    #[inline(always)]
    pub fn read_resident<R>(&self, visit: impl FnOnce(&Resident<'_, T>) -> R) -> R {
        self.with_current_extent("read_payload", |body, bytes| visit(&body.resident(bytes)))
    }
}

impl<'a, T: crate::heap::WordPayload<Word = u64>, const WRITE: bool>
    crate::heap::publication::InlineGrant<'a, T, WRITE>
{
    /// Reconstruct the pin with the mapping's provenance. A borrow of
    /// the fixed body alone cannot be extended into adjacent storage.
    #[inline(always)]
    fn extent(self) -> (TraceBody<'a>, usize) {
        let address = self.address().wrapping_sub(HEADER_SIZE);
        let offset = address.wrapping_sub(crate::compressed::cage_base().addr());
        assert!(offset <= u32::MAX as usize, "invalid inline bank");
        let body = TraceBody {
            site: NonZeroU32::new(offset as u32).expect("mapped bank"),
            pin: std::marker::PhantomData,
        };
        debug_assert_eq!(body.header().type_tag(), T::TYPE_TAG);
        // The fixed body is already borrowed from this exact allocation.
        let bytes = body
            .header()
            .pinned_tail_bytes::<T>()
            .expect("short inline bank");
        (body, bytes)
    }

    #[inline(always)]
    fn with_slot<R>(
        self,
        index: usize,
        visit: impl FnOnce(&std::sync::atomic::AtomicU64) -> R,
    ) -> R {
        let (body, bytes) = self.extent();
        visit(body.atomic_word::<T>(bytes, index))
    }
}

impl<'a, T: crate::heap::WordPayload<Word = u64>>
    crate::heap::publication::InlineGrant<'a, T, false>
{
    #[inline(always)]
    pub(crate) fn load(self, index: usize) -> u64 {
        self.with_slot(index, |slot| {
            slot.load(std::sync::atomic::Ordering::Acquire)
        })
    }
}

impl<T: crate::heap::WordPayload<Word = u64>> crate::heap::publication::InlineGrant<'_, T, true> {
    #[inline(always)]
    pub(crate) fn store(self, index: usize, value: u64) {
        self.with_slot(index, |slot| {
            slot.store(value, std::sync::atomic::Ordering::Release)
        })
    }
}

impl TraceBody<'_> {
    /// Only a published, fully initialized word layout can select a slot.
    #[inline(always)]
    fn atomic_word<T: crate::heap::WordPayload<Word = u64>>(
        &self,
        bytes: usize,
        index: usize,
    ) -> &std::sync::atomic::AtomicU64 {
        const {
            assert!(size_of::<T>().is_multiple_of(align_of::<std::sync::atomic::AtomicU64>()));
        }
        self.tail::<T>(bytes).slot(index)
    }
}

/// Whole-bank borrows require explicit layout permission. A marker or
/// independent alias may otherwise sample a word while the mutator writes.
const fn check_mutable_bank<T: crate::heap::WordPayload<Word = u64>>() {
    assert!(T::MUTABLE_BANK);
    assert!(!T::CONCURRENT_MARKING && !T::LAYOUT_LOCKED);
    assert!(size_of::<T>().is_multiple_of(align_of::<u64>()));
}

impl<T: crate::heap::WordPayload<Word = u64>> Resident<'_, T> {
    /// Acquire one initialized word without sharing the rest of a mutable bank.
    /// Bounds come from the same pin as the fixed fields.
    #[inline(always)]
    pub fn load_word(&self, index: usize) -> u64 {
        self.tail
            .slot::<std::sync::atomic::AtomicU64>(index)
            .load(std::sync::atomic::Ordering::Acquire)
    }
}

impl<T: crate::heap::WordPayload<Word = u64>> crate::GcRef<'_, T> {
    /// A validated extent already excludes the fixed header. No second
    /// capacity load or shared reference to a changing bank is required.
    #[inline(always)]
    pub(crate) fn load_suffix(self, index: usize) -> u64 {
        const {
            assert!(T::LAYOUT_LOCKED);
        }
        self.with_current_extent("load_suffix", |body, bytes| {
            body.atomic_word::<T>(bytes, index)
                .load(std::sync::atomic::Ordering::Acquire)
        })
    }
}

impl<T: crate::heap::WordPayload<Word = u64>> crate::heap::WritePin<'_, T> {
    /// Only a barrier-covered installation can publish a tagged value.
    #[inline(always)]
    pub(crate) fn store_word(&mut self, index: usize, bits: u64) {
        let bytes = self.tail_bytes();
        self.body()
            .atomic_word::<T>(bytes, index)
            .store(bits, std::sync::atomic::Ordering::Release);
    }
}

impl<T: SafeTraceable> crate::heap::WritePin<'_, T> {
    /// A selector can inspect the fixed body without taking exclusive
    /// access to it or the trailing slots.
    #[inline(always)]
    pub(crate) fn fixed(&mut self) -> &T {
        self.body().read_typed()
    }
}

#[inline(always)]
fn check_units<T, W: crate::heap::InlineWord>(count: usize, bytes: usize) {
    const {
        assert!(size_of::<T>().is_multiple_of(align_of::<W>()));
    }
    assert!(count <= bytes / size_of::<W>(), "short inline sequence");
}

impl<'h> crate::LivePayload<'h> {
    /// Borrow a live body only if its registered Rust type is exactly T.
    #[must_use]
    pub fn downcast<T: SafeTraceable>(self) -> Option<&'h T> {
        Some(self.checked_body::<T>()?.read_typed::<T>())
    }
}

#[inline(always)]
fn handle_bytes<T: SafeTraceable>(header: &GcHeader, n: usize) -> usize {
    assert!(matches!(
        T::WORD_TRACE,
        Some(crate::trace::WordTrace(crate::trace::WordWalk::Handles(_)))
    ));
    let bytes = header
        .pinned_tail_bytes::<T>()
        .expect("short handle payload");
    assert!(n <= bytes / size_of::<u32>(), "short handle prefix");
    bytes
}

impl<'pin> TraceBody<'pin> {
    #[inline(always)]
    fn word_tail<T>(&self) -> Tail<'pin, T> {
        self.tail::<T>(
            self.header()
                .pinned_tail_bytes::<T>()
                .expect("undersized word payload"),
        )
    }

    #[inline(always)]
    pub(in crate::trace) fn word_count<T>(&self) -> usize {
        self.word_tail::<T>().bytes() / size_of::<u64>()
    }

    /// The birth barrier only observes these initialized handles.
    #[inline(always)]
    pub(in crate::trace) fn handle_prefix<T: SafeTraceable>(&self, n: usize) -> &'pin [u32] {
        self.tail::<T>(handle_bytes::<T>(self.header(), n))
            .prefix(n)
    }

    /// Only the initialized birth walk can view a fully written slab as
    /// plain words. Borrow the tail alone while the fixed body is pinned.
    #[inline(always)]
    pub(in crate::trace) fn initialized_tail<T: SafeTraceable>(&self) -> &'pin [u64] {
        assert!(matches!(
            T::WORD_TRACE,
            Some(crate::trace::WordTrace(
                crate::trace::WordWalk::Initialized(_)
            ))
        ));
        let tail = self.word_tail::<T>();
        let count = tail.bytes() / size_of::<u64>();
        tail.prefix(count)
    }

    /// Only the registered shared walk calls this with a matching pin.
    #[inline(always)]
    pub(in crate::trace) fn shared_tail<T>(&self) -> &'pin [std::cell::Cell<u64>] {
        debug_assert!(size_of::<T>().is_multiple_of(align_of::<u64>()));
        let tail = self.word_tail::<T>();
        let count = tail.bytes() / size_of::<u64>();
        tail.prefix(count)
    }

    /// The fixed body and trailing words share one authenticated extent.
    #[inline(always)]
    fn words<T: crate::heap::WordPayload>(self) -> (&'pin T, &'pin [T::Word]) {
        const {
            assert!(size_of::<T>().is_multiple_of(align_of::<T::Word>()));
        }
        let words = self.word_tail::<T>().words();
        (self.read_typed(), words)
    }
}

impl<'h> crate::LivePayload<'h> {
    pub(crate) fn live_units<T: SafeTraceable, W: crate::heap::InlineWord>(
        self,
        layout: crate::heap::publication::UnitLayout<T, W>,
    ) -> Option<(&'h T, &'h [W])> {
        let cell = self.checked_body::<T>()?;
        let bytes = cell.header().pinned_tail_bytes::<T>()?;
        let body = cell.read_typed();
        let n = layout.count(body);
        Some((body, cell.tail::<T>(bytes).prefix(n)))
    }

    /// Inspect the registered word layout under the live page's borrow.
    #[must_use]
    pub fn downcast_words<T: crate::heap::WordPayload>(self) -> Option<(&'h T, &'h [T::Word])> {
        Some(self.checked_body::<T>()?.words::<T>())
    }
}

impl<T: crate::heap::WordPayload<Word = crate::heap::SharedWord>> crate::GcRef<'_, T> {
    /// The root keeps this tenured allocation alive. Only the interior
    /// mutable words are borrowed across reentry, never the fixed body.
    #[inline(always)]
    pub(crate) fn with_shared_window<R>(
        &self,
        length: fn(&T) -> usize,
        visit: impl FnOnce(&[crate::heap::SharedWord]) -> R,
    ) -> R {
        const {
            assert!(!T::CONCURRENT_MARKING && !T::LAYOUT_LOCKED);
            assert!(matches!(
                T::WORD_TRACE,
                Some(crate::trace::WordTrace(crate::trace::WordWalk::Shared(_)))
            ));
        }
        self.with_current_extent("shared window", |body, tail| {
            assert!(body.header().is_old(), "native captures must be tenured");
            let count = tail / size_of::<u64>();
            assert_eq!(
                length(body.read_typed::<T>()),
                count,
                "partial native capture slab"
            );
            visit(body.tail::<T>(tail).words())
        })
    }
}

impl<T: crate::heap::WordPayload> crate::GcRef<'_, T> {
    /// Borrow the fixed payload and complete aligned word capacity
    /// under a single heap pin. Both references expire together.
    #[inline(always)]
    pub fn read_words<R>(&self, visit: impl FnOnce(&T, &[T::Word]) -> R) -> R {
        const {
            assert!(size_of::<T>().is_multiple_of(align_of::<T::Word>()));
        }
        self.with_current_extent("read_payload", |body, tail| {
            let words = body.tail::<T>(tail).words();
            visit(body.read_typed::<T>(), words)
        })
    }
}

impl<T: SafeTraceable> crate::GcRef<'_, T> {
    /// Read the same object repeatedly while its heap or compiler input is
    /// borrowed. Each payload borrow ends at the callback boundary.
    #[inline(always)]
    pub fn read<R>(&self, f: impl FnOnce(&T) -> R) -> R {
        self.read_checked::<false, _>(f)
    }

    #[inline(always)]
    pub(crate) fn read_checked<const OLD: bool, R>(&self, f: impl FnOnce(&T) -> R) -> R {
        self.with_read_pin(|body| {
            if OLD {
                assert!(body.header().is_old(), "retained metadata must be tenured");
            }
            f(body.read_typed::<T>())
        })
    }
}
