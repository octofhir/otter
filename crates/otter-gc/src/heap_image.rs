//! Capture and restore the old generation as a page image.
//!
//! A runtime spends most of its startup building a graph that rarely
//! changes: intrinsics, prototypes, shapes, native callables. A typed
//! in-process image can copy that graph into another isolate without
//! rebuilding it.
//!
//! # Why this is cheap here
//!
//! GC handles use 32-bit cage offsets ([`crate::compressed`]). Tagged words
//! may also retain the capture process's cage prefix; their mutable tracers
//! rebase that prefix under the image's exclusive relocation scope. Pages
//! also need *relocation*: the cage hands out pages from a free list
//! and cannot promise the same offsets twice, and a second isolate in the
//! same process could not have them anyway. Relocation is therefore a
//! uniform per-page delta added to every pointer slot, and the trace
//! table already knows where every pointer slot is — one linear pass over
//! the restored objects. Bodies that may cache derived addresses get a
//! second visit through the same bound handler after every edge has moved.
//!
//! # Contents
//!
//! - [`HeapImage`] — the captured pages.
//! - [capture] builds pages from typed headers and registered payload writers.
//! - [PageRestore] initializes an untouched run after overlap checks.
//! - [PlacedPage] keeps the destination with the exact image that initialized it.
//! - [`GcHeap::capture_old_space`] — build one.
//! - [`GcHeap::restore_old_space`] — put one back, relocated.
//! - [`HeapImage::encode`] / [`HeapImage::decode`] — the bytes of an image
//!   carried as its executable's startup image.
//! - [`ImageOffset`] and [`Relocation`] separate inert coordinates from
//!   typed roots in a particular restored heap.
//! - [`ImageError`] — why a restore refused.
//!
//! # Invariants
//!
//! - A capture is only meaningful when the nursery is empty: the image is
//!   ordinary and large old-generation pages. A pointer into a young object would not
//!   survive. [`GcHeap::capture_old_space`] rejects a non-empty nursery
//!   rather than producing an image that restores to a dangling edge.
//! - Every pointer slot reachable by the trace table is relocated exactly
//!   once, a weak table's ephemeron keys and values included. A slot
//!   pointing outside the image is an error, not a silently kept stale
//!   offset. The collector's weak registries are not part of the image: the
//!   VM registers each restored weak body again.
//! - The capture cage base is carried in the one current image format.
//!   Full-address rebasing accepts only that prefix, only during the trace
//!   walks. Ordinary GC and mutator pointer validation stay unchanged.
//! - Each page owns or borrows one record including its hook metadata.
//!   Clones share the immutable directory and all records.
//!   An in-process capture owns its page bytes. A decoded executable image
//!   borrows its static section until restore copies each page into the cage.
//! - Capture runs under the heap's snapshot pause. It writes fresh headers,
//!   leaves retired cells empty and requires a typed writer for every live
//!   cell. Padding and unused capacity start at zero on every platform.
//! - In-process images omit large filler payloads. Captured runs copy only
//!   headers and retained spans. Executable images expand the gaps as zeros.
//! - Relocation indexes terminal hooks on closed ordinary old pages. A sweep
//!   or new finalizer invalidates that index before disposal can use it.
//! - Restored pages are old-generation and unmarked. The image carries no
//!   mark state; a restore starts a fresh collection cycle.
//! - An image never crosses an executable or type-layout boundary. It
//!   crosses a process only as the startup image of the executable that
//!   wrote it ([`HeapImage::encode`] / [`HeapImage::decode`]); static
//!   pointers then move with the executable as one unit, and the VM slides
//!   them by the image anchor's displacement after the page restore.
//! - Each page records only sever hooks. Relocation indexes disposal with the destination registrations.
//!   A body that owns storage outside the heap
//!   would otherwise restore as a second owner. A registered sever hook must
//!   replace such fields without reading or dropping the copied value before
//!   the first trace; the safe VM wrapper then rebuilds semantic side state.
//!
//! # See also
//!
//! - [`crate::census`] — what a runtime actually leaves in old space.
//! - [`crate::external_refs`] — how bodies name non-GC addresses.

mod capture;
pub(crate) use capture::ImagePayload;
use capture::PageBytes;
mod roots;
pub use roots::ImageOffset;

use std::sync::Arc;

use crate::compressed::RawGc;
use crate::header::FREE_TAG;
use crate::heap::GcHeap;
use crate::oom::OutOfMemory;
use crate::page::{PAGE_SIZE, Page, ReservedPage, SpaceKind};

/// Why a capture or restore refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageError {
    /// Capture ran against a heap whose nursery still held objects, so
    /// the old-space image would not have been the whole live graph.
    NurseryNotEmpty {
        /// Live objects found in the nursery.
        objects: u64,
    },
    /// Restore ran against a heap that already owns old-space pages.
    /// An image is a whole generation, not an addition to one.
    OldSpaceNotEmpty {
        /// Pages the heap already held.
        pages: usize,
    },
    /// A relocated slot pointed outside every page in the image.
    DanglingSlot {
        /// The offending cage offset as captured.
        offset: u32,
    },
    /// A body carried a type tag with no trace-table registration, so its
    /// pointer slots could not be found. Register every body type before
    /// restoring.
    UnregisteredTypeTag {
        /// The tag that had no entry.
        type_tag: u8,
    },
    /// The live layout has no typed representation for a heap image.
    MissingImageWriter {
        /// The registered payload type, for diagnosing an incomplete layout.
        type_name: &'static str,
    },
    /// The cage could not supply the pages the image needs.
    OutOfMemory(OutOfMemory),
    /// Accounted retained metadata/code could not be admitted. The original
    /// resource class, requested bytes, usage and limit are preserved.
    Resource(otter_resource::ResourceError),
    /// A live body carries foreign-owned content the opaque image cannot
    /// safely duplicate.
    ForeignPayloadNotCapturable {
        /// The offending body type.
        type_name: &'static str,
    },
    /// The executable has no linker build identity, so nothing could tell
    /// its startup image from another build's.
    NoBuildIdentity,
    /// The heap calls natives that close over host state; no launch can
    /// re-create them from an image.
    DynamicNatives {
        /// How many such natives the heap names.
        count: usize,
    },
}

impl std::fmt::Display for ImageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NurseryNotEmpty { objects } => {
                write!(f, "cannot capture: {objects} live objects in the nursery")
            }
            Self::OldSpaceNotEmpty { pages } => {
                write!(f, "cannot restore into a heap holding {pages} old pages")
            }
            Self::DanglingSlot { offset } => {
                write!(f, "image slot {offset:#x} points outside the image")
            }
            Self::UnregisteredTypeTag { type_tag } => {
                write!(f, "image body has unregistered type tag {type_tag:#04x}")
            }
            Self::MissingImageWriter { type_name } => write!(f, "no image writer for {type_name}"),
            Self::OutOfMemory(err) => write!(f, "heap could not admit the image: {err}"),
            Self::Resource(err) => write!(f, "retained snapshot admission failed: {err}"),
            Self::ForeignPayloadNotCapturable { type_name } => {
                write!(
                    f,
                    "a live `{type_name}` holds content the image cannot capture"
                )
            }
            Self::NoBuildIdentity => {
                write!(f, "the executable carries no linker build identity")
            }
            Self::DynamicNatives { count } => {
                write!(
                    f,
                    "the heap names {count} natives that close over host state; \
                     a launch cannot re-create them"
                )
            }
        }
    }
}

impl std::error::Error for ImageError {}

impl From<OutOfMemory> for ImageError {
    fn from(value: OutOfMemory) -> Self {
        Self::OutOfMemory(value)
    }
}

impl From<otter_resource::ResourceError> for ImageError {
    fn from(value: otter_resource::ResourceError) -> Self {
        Self::Resource(value)
    }
}

/// One captured page: where it lived and the bytes that were live in it.
struct PageImage {
    /// Cage offset of the page base at capture time.
    cage_offset: u32,
    /// Consecutive cage pages the region spans — `1` for an ordinary
    /// page, more for a large-body region. The restore must place the
    /// copy in an equally-sized contiguous region: pouring a spanning
    /// region's bytes into a single page would overflow into whatever
    /// neighbours the cage had handed out.
    span_pages: u32,
    /// Bytes `[0, bump_cursor)` of the region — the image word followed by
    /// every object it had bump-allocated.
    /// Sever offsets follow the payload, even for unaligned executable records.
    bytes: PageBytes<'static>,
}

const _: () = assert!(size_of::<PageImage>() <= 40);

/// Only the trusted restore pass can supply an image to an untouched run.
/// Decode the owner and charge independently of the destination storage.
pub(crate) struct PageRestore<'a>(&'a PageImage);

impl PageRestore<'_> {
    pub(crate) fn prefix_len(&self, pages: u32) -> usize {
        assert_eq!(self.0.span_pages, pages);
        self.0.bytes.len()
    }
    pub(crate) fn install(
        self,
        destination: &mut [std::mem::MaybeUninit<u8>],
    ) -> (SpaceKind, usize) {
        let metadata = self.0.bytes.metadata().expect("validated page metadata");
        self.0.bytes.install(destination);
        metadata
    }
}

fn sever_offsets(bytes: &[u8]) -> impl Iterator<Item = usize> + '_ {
    bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|&word| u32::from_le_bytes(word) as usize)
}

/// An initialized destination, pinned until both relocation passes finish.
/// The source directory cannot be swapped independently of its page.
pub(crate) struct PlacedPage<'image> {
    source: &'image PageImage,
    page: Page,
}

impl PlacedPage<'_> {
    pub(crate) fn page(&self) -> &Page {
        &self.page
    }
}

/// A header start from this destination's strictly increasing hook list.
pub(crate) struct SeverSlot<'a>(&'a PlacedPage<'a>, usize);

impl<'a> SeverSlot<'a> {
    pub(crate) fn into_parts(self) -> (&'a PlacedPage<'a>, usize) {
        (self.0, self.1)
    }
}

/// A single unpublished body and its destination registration. Only the
/// restore walk owns these visits, before any page joins the live heap.
pub(crate) struct RestoreVisit<'table, 'page>(
    &'table crate::trace::TraceTable,
    crate::trace::TraceBody<'page>,
);

impl<'table, 'page> RestoreVisit<'table, 'page> {
    pub(crate) fn into_parts(
        self,
    ) -> (
        &'table crate::trace::TraceTable,
        crate::trace::TraceBody<'page>,
    ) {
        (self.0, self.1)
    }
}

/// Selected in page order by the destination's relocation walk. Only
/// ordinary old pages are indexed, large pages have a dedicated walk.
pub(crate) struct RestoredHooks(Vec<RawGc>);
impl RestoredHooks {
    pub(crate) fn into_bodies(self) -> Vec<RawGc> {
        self.0
    }
}

/// A captured old generation.
#[derive(Clone)]
pub struct HeapImage {
    /// Cage base whose full-width addresses the captured bodies contain.
    source_cage_base: u64,
    // Sorted, disjoint source spans, preserved by encode/decode.
    pages: Arc<[PageImage]>,
    /// Live objects captured, for diagnostics and for sizing a restore.
    object_count: u64,
    /// Live bytes captured.
    live_bytes: u64,
}

impl HeapImage {
    // Only the last span starting before the candidate end can overlap
    // if any do. Use page numbers to include the final page of the cage.
    fn overlaps(&self, offset: u32, span_pages: u32) -> bool {
        let start = offset as usize / PAGE_SIZE;
        let end = start + span_pages as usize;
        let count = self
            .pages
            .partition_point(|p| p.cage_offset as usize / PAGE_SIZE < end);
        self.pages[..count]
            .last()
            .is_some_and(|p| p.cage_offset as usize / PAGE_SIZE + p.span_pages as usize > start)
    }

    /// Pages in the image.
    #[must_use]
    pub fn page_count(&self) -> usize {
        self.pages.len()
    }

    /// Live objects the image holds.
    #[must_use]
    pub fn object_count(&self) -> u64 {
        self.object_count
    }

    /// Live bytes the image holds.
    #[must_use]
    pub fn live_bytes(&self) -> u64 {
        self.live_bytes
    }

    /// Bytes the image occupies at rest.
    #[must_use]
    pub fn byte_len(&self) -> usize {
        self.pages.iter().map(|p| p.bytes.retained_len()).sum()
    }

    /// Append initialized page bytes and their directory to the executable.
    pub fn encode(&self, out: &mut crate::image_codec::ImageWriter) {
        out.u64(self.source_cage_base);
        out.u64(self.object_count);
        out.u64(self.live_bytes);
        out.len(self.pages.len());
        for page in self.pages.iter() {
            out.u32(page.cage_offset);
            out.u32(page.span_pages);
            page.bytes.encode(out);
        }
    }

    /// Decode inert page bytes and validate their directory. No native
    /// object is accessed here. Only [GcHeap::restore_old_space] may
    /// interpret the contents, under its executable and layout contract.
    pub fn decode(input: &mut crate::image_codec::ImageReader<'static>) -> Option<Self> {
        let source_cage_base = input.u64()?;
        if source_cage_base == 0 || source_cage_base & u64::from(u32::MAX) != 0 {
            return None;
        }
        let object_count = input.u64()?;
        let live_bytes = input.u64()?;
        // Four u32 fields per page, including both byte-string lengths.
        let page_count = input.record_count(16 + crate::page::PAGE_HEADER_SIZE)?;
        if page_count as u64 > (1u64 << 32) / PAGE_SIZE as u64 {
            return None;
        }
        let mut pages = Vec::new();
        pages.try_reserve_exact(page_count).ok()?;
        let mut previous_end = 0;
        for _ in 0..page_count {
            let record = read_page(input, previous_end)?;
            previous_end = record.end;
            pages.push(PageImage {
                cage_offset: record.cage_offset,
                span_pages: record.span_pages,
                bytes: record.bytes,
            });
        }
        Some(Self {
            source_cage_base,
            pages: pages.into(),
            object_count,
            live_bytes,
        })
    }
}

// Structural parsing borrows arbitrary bytes and never interprets an
// object body. Only the trusted decoder may publish these as heap pages.
struct PageRecord<'a> {
    cage_offset: u32,
    span_pages: u32,
    bytes: PageBytes<'a>,
    end: u64,
}

fn read_page<'a>(
    input: &mut crate::image_codec::ImageReader<'a>,
    previous_end: u64,
) -> Option<PageRecord<'a>> {
    let cage_offset = input.u32()?;
    let span_pages = input.u32()?;
    let bytes = PageBytes::decode(input)?;
    let end = checked_page_end(previous_end, cage_offset, span_pages, bytes.len())?;
    bytes.metadata()?;
    let offsets = bytes.offsets();
    if !offsets.len().is_multiple_of(4) {
        return None;
    }
    let mut previous = 0;
    for offset in sever_offsets(offsets) {
        if offset <= previous
            || offset < crate::page::PAGE_HEADER_SIZE
            || !offset.is_multiple_of(crate::page::CELL_SIZE)
            || offset.checked_add(size_of::<crate::header::GcHeader>())? > bytes.len()
        {
            return None;
        }
        previous = offset;
    }
    Some(PageRecord {
        cage_offset,
        span_pages,
        bytes,
        end,
    })
}

// Relocation subtracts the first page base from every subsequent base.
// Keep the exclusive end wide enough for a span ending exactly at 4 GiB.
fn checked_page_end(previous_end: u64, base: u32, pages: u32, len: usize) -> Option<u64> {
    let start = u64::from(base);
    let capacity = u64::from(pages) * PAGE_SIZE as u64;
    let end = start + capacity;
    (start >= previous_end
        && start.is_multiple_of(PAGE_SIZE as u64)
        && end <= 1u64 << 32
        && pages != 0
        && len >= crate::page::PAGE_HEADER_SIZE
        && len as u64 <= capacity)
        .then_some(end)
}

/// The mapping a restore produced, so callers can rewrite handles they
/// were holding outside the heap.
#[derive(Debug, Clone)]
pub struct Relocation {
    /// Lowest captured base, in bytes. Each slot names a destination
    /// page number or MISSING. Only region starts can own object headers.
    first: u32,
    destinations: Vec<u16>,
    starts: Option<roots::ObjectStarts>,
}

impl Relocation {
    const MISSING: u16 = u16::MAX;

    fn new(pages: impl DoubleEndedIterator<Item = (u32, u32)> + Clone) -> Self {
        // A 32-bit cage has at most 16K pages. Even maximally sparse
        // placement costs just 32 KiB while the isolate is being restored.
        const { assert!(u32::MAX as usize / PAGE_SIZE < Self::MISSING as usize) };
        let Some((first, _)) = pages.clone().next() else {
            return Self {
                first: 0,
                destinations: Vec::new(),
                starts: None,
            };
        };
        let (last, _) = pages.clone().next_back().unwrap();
        let mut destinations = vec![Self::MISSING; (last - first) as usize / PAGE_SIZE + 1];
        for (from, to) in pages {
            destinations[(from - first) as usize / PAGE_SIZE] = (to as usize / PAGE_SIZE) as u16;
        }
        Self {
            first,
            starts: None,
            destinations,
        }
    }

    /// `true` when `offset` already lies inside a restored page — the
    /// mark of a slot a previous tracer on the same walk relocated.
    /// Object bodies and their backing-store bodies intentionally trace
    /// shared slots (the scavenger's forwarding is idempotent), so the
    /// image walk must tolerate the second visit.
    #[must_use]
    pub fn already_relocated(&self, offset: u32) -> bool {
        let page = (offset as usize / PAGE_SIZE) as u16;
        self.destinations.contains(&page)
    }

    /// Rewrite one captured cage offset to where it now lives.
    ///
    /// `None` for a null offset, and for any offset that did not fall in a
    /// captured page — a caller holding one of those was holding something
    /// the image never described.
    #[must_use]
    #[inline]
    pub fn relocate(&self, offset: u32) -> Option<u32> {
        if offset == 0 {
            return None;
        }
        // Subtraction wraps below the first page into an out-of-range
        // index. Holes and already-relocated offsets must pass unchanged.
        let index = offset.wrapping_sub(self.first) as usize / PAGE_SIZE;
        let &to = self.destinations.get(index)?;
        (to != Self::MISSING).then_some(
            (u32::from(to) << PAGE_SIZE.trailing_zeros()) | (offset & (PAGE_SIZE as u32 - 1)),
        )
    }
}

impl GcHeap {
    /// Exact storage of the next in-process capture. Large dead payloads
    /// contribute only a pair of offsets. Restore still charges live bytes.
    #[must_use]
    pub fn old_space_image_bytes(&self) -> u64 {
        self.image_pages()
            .map(|page| capture::retained_len(&page, self.trace_table()) as u64)
            .sum()
    }

    /// Capture the old generation as a relocatable page image.
    ///
    /// # Errors
    ///
    /// [`ImageError::NurseryNotEmpty`] when live objects sit in the nursery.
    /// The image would then describe only part of the graph.
    /// [ImageError::MissingImageWriter] identifies a live type without a
    /// typed writer. Capture never copies an unknown native representation.
    pub fn capture_old_space(&mut self) -> Result<HeapImage, ImageError> {
        self.with_snapshot_pause(|heap| heap.capture_paused())
    }

    fn capture_paused(&self) -> Result<HeapImage, ImageError> {
        // Count only the young bodies needed for the refusal. The old
        // layout walk supplies exact charges without constructing a census.
        let mut stray = 0;
        let mut page_count = 0;
        for space in self.inspection_spaces() {
            if matches!(space.kind, SpaceKind::Old | SpaceKind::Large) {
                page_count += space.page_count();
            } else {
                space.visit(|_| stray += 1);
            }
        }
        if stray != 0 {
            return Err(ImageError::NurseryNotEmpty { objects: stray });
        }

        let mut pages = Vec::with_capacity(page_count);
        let mut object_count = 0;
        let mut live_bytes = 0;
        for published in self.image_pages() {
            let (page, objects, live) = capture::page(published, self.trace_table())?;
            object_count += objects;
            live_bytes += live;
            pages.push(page);
        }
        pages.sort_by_key(|p| p.cage_offset);
        Ok(HeapImage {
            source_cage_base: crate::cage_base() as u64,
            pages: pages.into(),
            object_count,
            live_bytes,
        })
    }

    /// Restore a captured old generation into this heap, relocating every
    /// pointer slot to wherever the cage placed the pages.
    ///
    /// The heap must already have every body type registered — the relocation
    /// pass finds pointer slots through the trace table.
    ///
    /// # Safety
    ///
    /// `image` must be an unmodified value returned by
    /// [`Self::capture_old_space`] in this process, or decoded by
    /// [`HeapImage::decode`] from this executable's own startup image, with
    /// the same executable,
    /// Rust type layouts, and trace/sever registrations. Every captured body
    /// that owns storage outside its page must have a matching sever hook or
    /// otherwise be safe to duplicate. Violating these requirements can make
    /// the trace walk interpret arbitrary bytes as Rust objects.
    ///
    /// # Errors
    ///
    /// See [`ImageError`].
    #[cfg_attr(
        not(test),
        expect(
            unsafe_code,
            reason = "the caller verifies image provenance and body layouts"
        )
    )]
    pub unsafe fn restore_old_space(
        &mut self,
        image: &HeapImage,
    ) -> Result<Relocation, ImageError> {
        let pages = self.image_pages().count();
        if pages != 0 {
            return Err(ImageError::OldSpaceNotEmpty { pages });
        }
        // Restored cells are ordinary heap usage. Reject the complete image
        // before allocating or copying a page so a failed capped restore has
        // no materialized side effect. `tracked_bytes` also includes any
        // off-slot reservations already owned by this otherwise-empty heap.
        let heap_limit = self.max_heap_bytes();
        if heap_limit != 0 {
            let in_use = self.tracked_bytes();
            if in_use
                .checked_add(image.live_bytes)
                .is_none_or(|projected| projected > heap_limit)
            {
                return Err(OutOfMemory::HeapCapExceeded {
                    requested_bytes: image.live_bytes,
                    heap_limit_bytes: heap_limit,
                }
                .into());
            }
        }
        // 1) Place the pages and record where each one landed. A target
        // page whose offset coincides with any CAPTURED page is held
        // back and returned to the cage afterwards: keeping the two
        // offset sets disjoint is what makes the relocation idempotent —
        // an already-relocated slot value can never look like a captured
        // offset, so a slot shared between an owner and its
        // backing-store body tolerates the second visit.
        let mut held_back = Vec::new();
        let mut placed = Vec::with_capacity(image.pages.len());
        for entry in image.pages.iter() {
            let reservation = loop {
                let candidate =
                    ReservedPage::spanning(entry.span_pages).ok_or(OutOfMemory::CageExhausted)?;
                if image.overlaps(candidate.cage_offset(), entry.span_pages) {
                    held_back.push(candidate);
                    continue;
                }
                break candidate;
            };
            let page = reservation.restore(PageRestore(entry));
            let header = page.header();
            // Preserve the captured space even for single-page large bodies.
            debug_assert!(matches!(header.space(), SpaceKind::Old | SpaceKind::Large));
            debug_assert_eq!(page.span_pages(), entry.span_pages);
            placed.push(PlacedPage {
                source: entry,
                page,
            });
        }
        let mut relocation = Relocation::new(
            placed
                .iter()
                .map(|placed| (placed.source.cage_offset, placed.page.cage_offset())),
        );

        // 2) Sever foreign ownership BEFORE the first trace: a body
        // whose trace impl dereferences capture-process pointers (a
        // host-data vtable, a malloc'd table) would crash the very
        // relocation walk below. Registered hooks overwrite those
        // fields with process-local state, without reading them.
        for placed in &placed {
            for offset in sever_offsets(placed.source.bytes.offsets()) {
                let cell = crate::page::PageCells::sever(SeverSlot(placed, offset));
                let body = crate::trace::TraceBody::from_cell(&cell);
                let type_tag = body.header().type_tag();
                if !RestoreVisit(self.trace_table(), body).sever() {
                    return Err(ImageError::UnregisteredTypeTag { type_tag });
                }
            }
        }

        // 3) Rewrite every pointer slot in the restored objects,
        // inline through each body's own trace. Traces that surface a
        // slot through a stack temporary (a tagged compressed word, a
        // map key) write the relocated value back themselves, so the
        // rewrite must happen inside the visitor — collecting slot
        // addresses for a later pass would write into dead stack
        // frames. Idempotence comes from the disjoint offset sets
        // above: a value the visitor already relocated can never look
        // like a captured offset, so shared slots tolerate a second
        // visit, and a value outside every captured page (a sentinel
        // encoding, an already-relocated handle) passes through
        // verbatim. Done before the pages are adopted so a failure
        // leaves the heap untouched and the pages simply drop back to
        // the cage.
        let cage_scope = crate::image_cage::ImageCageScope::enter(image.source_cage_base);
        let mut disposal = Vec::new();
        // Per type tag: the restored bodies and their bytes, for the heap's
        // statistics, which count allocations and would otherwise miss them.
        // Retain the verified trace binding, never temporary slot pointers.
        // Pages stay pinned and unpublished until the entire queue is drained.
        let mut retrace = Vec::new();
        let mut weak = Vec::new();
        let mut restored = vec![(0usize, 0usize); 256];
        // Keep the root index separate while trace callbacks borrow the
        // page map. Write directly to its final storage, once per live cell.
        let mut starts = roots::ObjectStarts::new(&relocation, &placed);
        for placed in &placed {
            let page_index = (placed.source.cage_offset - relocation.first) as usize / PAGE_SIZE;
            let row_starts = starts.row(page_index);
            let published = crate::heap::walk::PublishedPage::restored(placed);
            let page = placed.page();
            let ordinary = page.header().space() == SpaceKind::Old;
            for cell in published.cells() {
                let tag = cell.header().type_tag();
                if tag == FREE_TAG {
                    continue;
                }
                roots::ObjectStarts::record(row_starts, cell.offset());
                if ordinary && self.trace_table().needs_disposal(tag) {
                    disposal.push(cell.site());
                }
                let row = &mut restored[tag as usize];
                row.0 += 1;
                row.1 += cell.aligned();
                let visit = RestoreVisit(
                    self.trace_table(),
                    crate::trace::TraceBody::from_cell(&cell),
                );
                let binding = visit
                    .relocate(&relocation)
                    .ok_or(ImageError::UnregisteredTypeTag { type_tag: tag })?;
                if let Some(entry) = crate::heap::WeakBirth::restored(&binding) {
                    weak.push(entry);
                }
                if self.trace_table().needs_image_retrace(tag) {
                    retrace.push(binding);
                }
            }
        }
        drop(held_back);

        // 3b) Recompute derived addresses in the original walk order, now
        // that even references reached through another body are relocated.
        for mut cell in retrace {
            cell.trace(&mut crate::trace::body_tracer(&mut |_| {}));
        }

        drop(cage_scope);

        // 4) Adopt the pages and account for what they hold.
        for placed in placed {
            self.adopt_restored_old_page(placed.page);
        }
        self.account_restored_image(image.live_bytes, &restored);
        self.index_restored_disposal(RestoredHooks(disposal));
        for entry in weak {
            entry.publish(self);
        }
        starts.bind(self);
        relocation.starts = Some(starts);
        Ok(relocation)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compressed::{CAGE_TEST_LOCK, Gc};
    use crate::test_support::{OpaqueLeaf, OpaquePair};

    #[test]
    fn page_directory_mutations_never_publish_truncated_or_out_of_range_hooks() {
        use crate::image_codec::{ImageReader, ImageWriter};
        use crate::page::{CELL_SIZE, PAGE_HEADER_SIZE};
        let mut writer = ImageWriter::new();
        writer.u32(PAGE_SIZE as u32);
        writer.u32(1);
        let body_size = PAGE_HEADER_SIZE + 4 * CELL_SIZE;
        let mut body = vec![0; body_size];
        body[..4].copy_from_slice(&(SpaceKind::Old as u32).to_le_bytes());
        writer.bytes(&body);
        let mut hooks = Vec::new();
        for offset in [PAGE_HEADER_SIZE, PAGE_HEADER_SIZE + 2 * CELL_SIZE] {
            hooks.extend_from_slice(&(offset as u32).to_le_bytes());
        }
        writer.bytes(&hooks);
        let mut bytes = writer.into_bytes();
        let parse = |input: &[u8]| {
            let mut reader = ImageReader::new(input);
            let Some(page) = read_page(&mut reader, PAGE_SIZE as u64) else {
                return false;
            };
            if !reader.is_empty() {
                return false;
            }
            assert!(u64::from(page.cage_offset) >= PAGE_SIZE as u64);
            assert!(page.end <= 1u64 << 32);
            assert!(page.bytes.len() >= PAGE_HEADER_SIZE);
            let (space, allocated) = page.bytes.metadata().unwrap();
            assert!(matches!(space, SpaceKind::Old | SpaceKind::Large));
            assert!(allocated.is_multiple_of(CELL_SIZE));
            assert!(allocated <= page.bytes.len() - PAGE_HEADER_SIZE);
            assert_eq!(page.bytes.offsets().len() % 4, 0);
            let mut lower = PAGE_HEADER_SIZE;
            for offset in sever_offsets(page.bytes.offsets()) {
                assert!(offset >= lower && offset.is_multiple_of(CELL_SIZE));
                assert!(offset + size_of::<crate::header::GcHeader>() <= page.bytes.len());
                lower = offset + 1;
            }
            true
        };
        assert!(parse(&bytes));
        for end in 0..bytes.len() {
            assert!(!parse(&bytes[..end]));
        }
        // Exhaust all one-byte substitutions in lengths, addresses, metadata and hooks.
        for index in (0..12 + PAGE_HEADER_SIZE).chain(12 + body_size..bytes.len()) {
            let original = bytes[index];
            for byte in 0..=u8::MAX {
                bytes[index] = byte;
                parse(&bytes);
            }
            bytes[index] = original;
        }
    }

    #[test]
    fn decoded_page_ranges_are_sorted_disjoint_and_inside_the_cage() {
        let size = PAGE_SIZE as u32;
        let first = checked_page_end(0, size, 2, PAGE_SIZE + 1).unwrap();
        assert_eq!(first, u64::from(3 * size));
        assert!(checked_page_end(first, 3 * size, 1, PAGE_SIZE).is_some());
        assert!(checked_page_end(first, 2 * size, 1, PAGE_SIZE).is_none());
        assert!(checked_page_end(first, 3 * size + 1, 1, PAGE_SIZE).is_none());
        assert!(checked_page_end(first, 4 * size, 1, 0).is_none());
        assert!(checked_page_end(first, 4 * size, 1, PAGE_SIZE + 1).is_none());
        let last = u32::MAX - size + 1;
        assert_eq!(
            checked_page_end(first, last, 1, PAGE_SIZE),
            Some(1u64 << 32)
        );
        assert!(checked_page_end(first, last, 2, PAGE_SIZE).is_none());
        assert!(checked_page_end(first, last, u32::MAX, PAGE_SIZE).is_none());
    }

    #[test]
    fn sparse_spans_and_adjacent_pages_keep_relocation_disjoint() {
        let size = PAGE_SIZE as u32;
        let image = HeapImage {
            source_cage_base: 0,
            pages: [(2, 1), (3, 2), (7, 1)]
                .into_iter()
                .map(|(i, span_pages)| PageImage {
                    cage_offset: i * size,
                    span_pages,
                    bytes: PageBytes::Encoded {
                        storage: &[0; 4],
                        len: 0,
                    },
                })
                .collect(),
            object_count: 0,
            live_bytes: 0,
        };
        assert!(Arc::ptr_eq(&image.pages, &image.clone().pages));
        assert!(!image.overlaps(size, 1));
        assert!(image.overlaps(size, 2));
        assert!(image.overlaps(4 * size, 1));
        assert!(!image.overlaps(5 * size, 2));
        assert!(image.overlaps(5 * size, 3));
        assert!(!image.overlaps(8 * size, 1));
        let pages = [
            (2 * size, 10 * size),
            (3 * size, 12 * size),
            (7 * size, 9 * size),
        ];
        let map = Relocation::new(pages.into_iter());
        for (from, to) in &pages {
            assert_eq!(map.relocate(from + 16), Some(to + 16));
            assert_eq!(map.relocate(to + 16), None);
        }
        assert_eq!(map.relocate(5 * size), None);
        assert_eq!(map.relocate(size), None);
    }

    #[test]
    fn relocation_handles_top_of_cage_gaps_and_empty_images() {
        let page = PAGE_SIZE as u32;
        let last = u32::MAX - (page - 1);
        let map = Relocation::new([(page, 2 * page), (last, 3 * page)].into_iter());
        assert_eq!(map.relocate(0), None);
        assert_eq!(map.relocate(page - 1), None);
        assert_eq!(map.relocate(last - 1), None);
        assert_eq!(map.relocate(u32::MAX), Some(4 * page - 1));
        assert!(map.already_relocated(4 * page - 1));
        assert!(!map.already_relocated(last));
        assert_eq!(Relocation::new(std::iter::empty()).relocate(1), None);
    }

    /// Build a heap holding a small pointer-bearing graph in old space.
    fn tenured_heap() -> (GcHeap, Gc<OpaquePair>) {
        let mut heap = GcHeap::new().expect("heap");
        heap.set_tenure_all(true);
        let leaf = heap.alloc(OpaqueLeaf { payload: 7 }).expect("leaf");
        let other = heap.alloc(OpaqueLeaf { payload: 9 }).expect("leaf");
        let pair = heap
            .alloc(OpaquePair {
                first: leaf.erase(),
                second: other.erase(),
            })
            .expect("pair");
        heap.set_tenure_all(false);
        (heap, pair)
    }

    #[test]
    fn capture_refuses_a_non_empty_nursery() {
        let _guard = CAGE_TEST_LOCK.lock().expect("cage test lock");
        let mut heap = GcHeap::new().expect("heap");
        heap.alloc(OpaqueLeaf { payload: 1 }).expect("young leaf");
        assert!(matches!(
            heap.capture_old_space(),
            Err(ImageError::NurseryNotEmpty { .. })
        ));
    }

    #[test]
    fn refuses_unregistered_image_layout_without_touching_live_payloads() {
        struct Unwritten(u64);
        impl crate::SafeTraceable for Unwritten {
            const TYPE_TAG: u8 = 0xe7;
            fn trace_slots_safe(&mut self, _: &mut crate::BodyTracer<'_>) {}
        }
        let _guard = CAGE_TEST_LOCK.lock().unwrap();
        let mut heap = GcHeap::new().unwrap();
        heap.alloc_old(OpaqueLeaf { payload: 123 }).unwrap();
        let live = heap.alloc_old(Unwritten(73)).unwrap();
        assert!(
            matches!(heap.capture_old_space(), Err(ImageError::MissingImageWriter { type_name }) if type_name == std::any::type_name::<Unwritten>())
        );
        heap.borrow_current(live)
            .read(|cell| assert_eq!(cell.0, 73));
    }

    #[test]
    fn typed_writers_zero_skipped_fields_on_mixed_pages() {
        #[repr(C)]
        struct Mixed {
            word: u64,
            donor: usize,
        }
        impl crate::SafeTraceable for Mixed {
            crate::image_scalars!(word; skip donor; |_body, tail| { tail.fill(0x55); });
            const TYPE_TAG: u8 = 0xe7;
            fn trace_slots_safe(&mut self, _: &mut crate::BodyTracer<'_>) {}
        }
        let _guard = CAGE_TEST_LOCK.lock().unwrap();
        let mut heap = GcHeap::new().unwrap();
        for extra in [0, 32, 2048, 1536] {
            if extra == 32 {
                heap.alloc_old(OpaqueLeaf { payload: 123 }).unwrap();
            }
            heap.alloc_old_trailing_no_collect(
                Mixed {
                    word: 42,
                    donor: usize::MAX,
                },
                extra,
                |_, _| {},
            )
            .unwrap();
        }
        let image = heap.capture_old_space().unwrap();
        assert_eq!(image.page_count(), 1);
        let mut writer = crate::image_codec::ImageWriter::new();
        image.pages[0].bytes.encode(&mut writer);
        let bytes = writer.into_bytes();
        let mut at = 4 + crate::page::PAGE_HEADER_SIZE;
        for extra in [0, 32, 2048, 1536] {
            if extra == 32 {
                at += crate::header::HEADER_SIZE + size_of::<OpaqueLeaf>();
            }
            at += crate::header::HEADER_SIZE;
            assert_eq!(&bytes[at..at + 8], &42_u64.to_ne_bytes());
            assert_eq!(&bytes[at + 8..at + 16], &[0; 8]);
            at += size_of::<Mixed>();
            assert!(bytes[at..at + extra].iter().all(|&b| b == 0x55));
            at += extra;
        }
    }

    #[test]
    fn capture_preserves_fields_on_both_sides_of_padding() {
        #[repr(C)]
        struct Padded {
            flag: u8,
            word: u64,
        }
        impl crate::SafeTraceable for Padded {
            crate::image_scalars!(flag, word; |_body, _tail| {});
            const TYPE_TAG: u8 = 0xe7;
            fn trace_slots_safe(&mut self, _: &mut crate::BodyTracer<'_>) {}
        }
        let _guard = CAGE_TEST_LOCK.lock().unwrap();
        const WORD: u64 = 0x1020_3040_5060_7080;
        for extra in [0, PAGE_SIZE + 19] {
            let mut heap = GcHeap::new().unwrap();
            let offset = heap
                .alloc_old_trailing_no_collect(
                    Padded {
                        flag: 5,
                        word: WORD,
                    },
                    extra,
                    |_, _| {},
                )
                .unwrap()
                .offset();
            let image = heap.capture_old_space().unwrap();
            drop(heap);
            {
                let mut writer = crate::image_codec::ImageWriter::new();
                image.pages[0].bytes.encode(&mut writer);
                let bytes = writer.into_bytes();
                let start =
                    4 + (offset - image.pages[0].cage_offset) as usize + crate::header::HEADER_SIZE;
                assert_eq!(bytes[start], 5);
                assert_eq!(&bytes[start + 1..start + 8], &[0; 7]);
                assert_eq!(&bytes[start + 8..start + 16], &WORD.to_ne_bytes());
            }
            let mut target = GcHeap::new().unwrap();
            target.register_traceable::<Padded>();
            // SAFETY: the destination registers the same self-contained layout.
            let map = unsafe { target.restore_old_space(&image) }.unwrap();
            let restored = map.handle::<Padded>(&target, ImageOffset(offset)).unwrap();
            target
                .borrow_current(restored)
                .read(|v| assert_eq!((v.flag, v.word), (5, WORD)));
        }
    }

    #[test]
    fn round_trip_preserves_the_graph_through_relocation() {
        let _guard = CAGE_TEST_LOCK.lock().expect("cage test lock");
        let (mut source, pair) = tenured_heap();
        let image = source.capture_old_space().expect("capture");
        assert_eq!(image.object_count(), 3);
        assert!(image.page_count() >= 1);

        let mut target = GcHeap::new().expect("target heap");
        // The target must know the body types before pointer slots can be
        // found; allocating one of each is the same registration the
        // interpreter performs at construction.
        target.register_traceable::<OpaqueLeaf>();
        target.register_traceable::<OpaquePair>();
        // SAFETY: `image` was captured above in this process from the same
        // registered test body layouts.
        let relocation = unsafe { target.restore_old_space(&image) }.expect("restore");

        let index = relocation.starts.as_ref().unwrap();
        assert!(index.bitmap_bytes() < PAGE_SIZE / crate::page::CELL_SIZE / 8);
        let key = ImageOffset(pair.offset());
        let restored: Gc<OpaquePair> = relocation.handle(&target, key).unwrap();
        assert!(relocation.handle::<OpaqueLeaf>(&target, key).is_err());
        assert!(relocation.resolve(&source, key).is_err());
        for offset in [
            0,
            pair.offset() + 1,
            image.pages[0].cage_offset + (PAGE_SIZE - crate::page::CELL_SIZE) as u32,
            pair.offset() + crate::header::HEADER_SIZE as u32,
            u32::MAX,
        ] {
            assert!(relocation.resolve(&target, ImageOffset(offset)).is_err());
        }
        let (first, second) = target
            .borrow_current(restored)
            .read(|p| (p.first.raw(), p.second.raw()));
        // Both edges must now name the restored copies, not the source
        // heap's offsets.
        let first_leaf: Gc<OpaqueLeaf> = Gc::from_heap(&target, first).unwrap();
        let second_leaf: Gc<OpaqueLeaf> = Gc::from_heap(&target, second).unwrap();
        assert_eq!(target.borrow_current(first_leaf).read(|l| l.payload), 7);
        assert_eq!(target.borrow_current(second_leaf).read(|l| l.payload), 9);
        // And the source heap is untouched.
        let source_first: Gc<OpaqueLeaf> =
            Gc::from_heap(&source, source.borrow_current(pair).read(|p| p.first.raw())).unwrap();
        assert_eq!(source.borrow_current(source_first).read(|l| l.payload), 7);
        target.collect_full(&mut |_| {}).unwrap();
        assert!(relocation.resolve(&target, key).is_err());
    }

    #[test]
    fn sever_index_survives_encoding_and_runs_before_any_trace() {
        use std::sync::Arc;
        struct Owned(u64, Option<Arc<()>>);
        impl crate::SafeTraceable for Owned {
            crate::image_scalars!(0; skip 1; |_body, _tail| {});
            const TYPE_TAG: u8 = 1;
            fn trace_slots_safe(&mut self, _: &mut crate::BodyTracer<'_>) {
                // The donor is never traced with this sentinel until after
                // capture. Every restored visit must see the replacement.
                assert_ne!(self.0, 99);
            }
        }
        impl crate::trace::SeverRestoredPayload for Owned {
            fn sever_restored_payload(mut body: crate::trace::Restoring<'_, Self>) {
                body.write(crate::gc_field!(Self, 0), 0);
                body.write(crate::gc_field!(Self, 1), None);
            }
        }
        let _guard = CAGE_TEST_LOCK.lock().unwrap();
        let mut source = GcHeap::new().unwrap();
        source.register_sever_restored::<Owned>();
        source.set_tenure_all(true);
        let token = Arc::new(());
        let owned = source.alloc(Owned(0, Some(token.clone()))).unwrap();
        let leaf = source.alloc(OpaqueLeaf { payload: 19 }).unwrap();
        let other = source.alloc(Owned(0, Some(token.clone()))).unwrap();
        source.edit_current::<false, _, _>(owned, |body| body.0 = 99);
        source.edit_current::<false, _, _>(other, |body| body.0 = 99);
        let image = source.capture_old_space().unwrap();
        assert_eq!(image.byte_len() as u64, source.old_space_image_bytes());
        let page_bytes: usize = image.pages.iter().map(|p| p.bytes.len()).sum();
        assert_eq!(image.byte_len(), page_bytes + 8);

        let mut out = crate::image_codec::ImageWriter::new();
        image.encode(&mut out);
        let bytes = Box::leak(out.into_bytes().into_boxed_slice());
        let mut reader = crate::image_codec::ImageReader::new(bytes);
        let decoded = HeapImage::decode(&mut reader).unwrap();
        assert!(reader.is_empty());
        for snapshot in [&image, &decoded] {
            let mut target = GcHeap::new().unwrap();
            target.register_traceable::<Owned>();
            target.register_sever_restored::<Owned>();
            target.register_traceable::<OpaqueLeaf>();
            // SAFETY: identical trace and sever registrations on both heaps.
            let map = unsafe { target.restore_old_space(snapshot) }.unwrap();
            for handle in [owned, other] {
                assert_eq!(
                    target
                        .borrow_current(
                            map.handle::<Owned>(&target, ImageOffset(handle.offset()))
                                .unwrap()
                        )
                        .read(|v| (v.0, v.1.is_none())),
                    (0, true)
                );
                assert_eq!(source.borrow_current(handle).read(|v| v.0), 99);
            }
            assert_eq!(
                target
                    .borrow_current(
                        map.handle::<OpaqueLeaf>(&target, ImageOffset(leaf.offset()))
                            .unwrap()
                    )
                    .read(|v| v.payload),
                19
            );
            drop(target);
            assert_eq!(Arc::strong_count(&token), 3);
        }
        drop(source);
        assert_eq!(Arc::strong_count(&token), 1);
    }

    #[test]
    fn restore_retraces_only_bodies_that_may_need_derived_addresses() {
        struct Direct {
            edge: crate::Gc<OpaqueLeaf>,
            visits: u32,
            image_visits: u32,
        }
        impl crate::SafeTraceable for Direct {
            crate::image_scalars!(edge, visits, image_visits; |_body, _tail| {});
            const TYPE_TAG: u8 = 1;
            const IMAGE_TRACE_ONCE: bool = true;
            const IMAGE_SLOTS: Option<fn(&mut Self, &mut crate::BodyTracer<'_>)> =
                Some(|body, visit| {
                    body.image_visits += 1;
                    visit.handle(&mut body.edge);
                });

            fn trace_slots_safe(&mut self, visit: &mut crate::BodyTracer<'_>) {
                self.visits += 1;
                visit.handle(&mut self.edge);
            }
        }
        struct Derived {
            edge: crate::Gc<Direct>,
            cached: RawGc,
        }
        impl crate::SafeTraceable for Derived {
            crate::image_scalars!(edge; skip cached; |_body, _tail| {});
            const TYPE_TAG: u8 = 2;

            fn trace_slots_safe(&mut self, visit: &mut crate::BodyTracer<'_>) {
                // Mirrors an address computed before the visitor rewrites a slot.
                self.cached = self.edge.raw();
                visit.handle(&mut self.edge);
            }
        }

        let _guard = CAGE_TEST_LOCK.lock().unwrap();
        let mut source = GcHeap::new().unwrap();
        source.set_tenure_all(true);
        let leaf = source.alloc(OpaqueLeaf { payload: 42 }).unwrap();
        let direct = source
            .alloc(Direct {
                edge: leaf,
                visits: 0,
                image_visits: 0,
            })
            .unwrap();
        let derived = source
            .alloc(Derived {
                edge: direct,
                cached: RawGc::NULL,
            })
            .unwrap();
        let before = source.borrow_current(direct).read(|body| body.visits);
        let image = source.capture_old_space().unwrap();
        let mut target = GcHeap::new().unwrap();
        target.register_traceable::<OpaqueLeaf>();
        target.register_traceable::<Direct>();
        target.register_traceable::<Derived>();
        // SAFETY: both heaps use the same three self-contained body layouts.
        let map = unsafe { target.restore_old_space(&image) }.unwrap();
        let direct = map
            .handle::<Direct>(&target, ImageOffset(direct.offset()))
            .unwrap();
        let derived = map
            .handle::<Derived>(&target, ImageOffset(derived.offset()))
            .unwrap();
        target.borrow_current(direct).read(|body| {
            assert_eq!(body.visits, before);
            assert_eq!(body.image_visits, 1);
            assert_eq!(
                body.edge.raw(),
                map.resolve(&target, leaf.raw().into()).unwrap()
            );
        });
        target.borrow_current(derived).read(|body| {
            assert_eq!(body.edge.raw(), direct.raw());
            assert_eq!(body.cached, direct.raw());
        });
    }

    #[test]
    fn restore_refuses_a_heap_that_already_holds_old_pages() {
        let _guard = CAGE_TEST_LOCK.lock().expect("cage test lock");
        let (mut source, _pair) = tenured_heap();
        let image = source.capture_old_space().expect("capture");
        let (mut target, _) = tenured_heap();
        target.register_traceable::<OpaqueLeaf>();
        target.register_traceable::<OpaquePair>();
        assert!(matches!(
            // SAFETY: the source and target use the same process-local test
            // body layouts and trace registrations.
            unsafe { target.restore_old_space(&image) },
            Err(ImageError::OldSpaceNotEmpty { .. })
        ));
    }

    #[test]
    fn restore_refuses_an_image_before_exceeding_the_heap_cap() {
        let _guard = CAGE_TEST_LOCK.lock().expect("cage test lock");
        let (mut source, _pair) = tenured_heap();
        let image = source.capture_old_space().expect("capture");
        assert!(image.live_bytes() > 1);
        let cap = image.live_bytes() - 1;
        let mut target = GcHeap::with_max_heap_bytes(cap).expect("target heap");
        target.register_traceable::<OpaqueLeaf>();
        target.register_traceable::<OpaquePair>();

        let error =
            // SAFETY: the source and target use the same process-local test
            // body layouts and trace registrations.
            unsafe { target.restore_old_space(&image) }.expect_err("cap must reject image");
        assert_eq!(target.old_space_page_count(), 0);
        assert_eq!(target.tracked_bytes(), 0);
        assert!(matches!(
            error,
            ImageError::OutOfMemory(OutOfMemory::HeapCapExceeded {
                requested_bytes,
                heap_limit_bytes,
            }) if requested_bytes == image.live_bytes() && heap_limit_bytes == cap
        ));
    }
}

#[cfg(test)]
mod self_contained_tests {
    use super::*;
    use crate::compressed::{CAGE_TEST_LOCK, Gc};
    use crate::test_support::{OpaqueLeaf, OpaqueVector};

    #[test]
    fn sparse_page_restores_live_neighbors_and_encodes_zeroes() {
        let _guard = CAGE_TEST_LOCK.lock().unwrap();
        let mut source = GcHeap::new().unwrap();
        source.set_gc_stress(0, false);
        let mut keep = Vec::new();
        let mut holes = Vec::new();
        // The first two cells straddle the 64-byte packing threshold.
        let leaves = [11, 22, 33, 44];
        for (payload, extra) in leaves.into_iter().zip([40, 48, 16 * 1024, 0]) {
            keep.push(source.alloc_old(OpaqueLeaf { payload }).unwrap());
            if extra != 0 {
                let dead = source
                    .alloc_old_trailing_with_roots(
                        OpaqueLeaf { payload: u64::MAX },
                        extra,
                        &mut |_| {},
                    )
                    .unwrap();
                holes.push((dead.offset(), extra));
            }
        }
        source
            .collect_full(&mut |visitor| {
                for leaf in &mut keep {
                    visitor.handle(leaf);
                }
            })
            .unwrap();
        source.finish_sweeping();
        let image = source.capture_old_space().unwrap();
        assert_eq!(image.page_count(), 1);
        let page = &image.pages[0];
        assert_eq!(image.byte_len() as u64, source.old_space_image_bytes());
        assert_eq!(page.bytes.len() - image.byte_len(), 48 + 16 * 1024);
        {
            let mut writer = crate::image_codec::ImageWriter::new();
            page.bytes.encode(&mut writer);
            let encoded = writer.into_bytes();
            let mut record = crate::image_codec::ImageReader::new(&encoded);
            let encoded = record.bytes().expect("page payload");
            assert_eq!(encoded.len(), page.bytes.len());
            assert!(record.bytes().expect("sever offsets").is_empty());
            assert!(record.is_empty());
            for (offset, extra) in holes {
                let start = (offset - page.cage_offset) as usize;
                assert_eq!(encoded[start], FREE_TAG);
                let body = start + crate::header::HEADER_SIZE;
                assert!(encoded[body..body + extra + 8].iter().all(|&b| b == 0));
            }
        }
        for _ in 0..2 {
            let mut target = GcHeap::new().unwrap();
            target.register_traceable::<OpaqueLeaf>();
            // SAFETY: both heaps use the same self-contained leaf layout.
            let map = unsafe { target.restore_old_space(&image) }.unwrap();
            for (original, expected) in keep.iter().zip(leaves) {
                let leaf = map
                    .handle::<OpaqueLeaf>(&target, original.raw().into())
                    .unwrap();
                assert_eq!(target.borrow_current(leaf).read(|l| l.payload), expected);
                target.edit_current::<false, _, _>(leaf, |l| l.payload = 9);
            }
        }
    }

    /// A body whose references live in trailing storage inside its own
    /// cell restores completely: the array travels with the object, and
    /// relocation rewrites every element.
    ///
    /// Cover ordinary storage and both single-page and spanning large regions.
    #[test]
    fn a_body_with_trailing_storage_restores_whole() {
        for len in [64, PAGE_SIZE / 5, PAGE_SIZE / 2] {
            check_trailing_storage(len, len, len > 64);
        }
        // Exercise a multi-megabyte copy without allocating a leaf per word.
        check_trailing_storage(1024 * 1024, 3, true);
    }

    fn check_trailing_storage(len: usize, live: usize, large: bool) {
        let _guard = CAGE_TEST_LOCK.lock().expect("cage test lock");
        let mut source = GcHeap::new().expect("heap");
        source.set_tenure_all(true);

        let mut leaves = Vec::with_capacity(live);
        for payload in 0..live as u64 {
            leaves.push(source.alloc(OpaqueLeaf { payload }).expect("leaf"));
        }
        let vector: Gc<OpaqueVector> =
            OpaqueVector::allocate_old(&mut source, len).expect("vector");
        for (index, leaf) in leaves.iter().enumerate() {
            source.set_vector_element(vector, index, leaf.erase());
        }
        source.set_tenure_all(false);

        let image = source.capture_old_space().expect("capture");
        if live < len {
            source.set_vector_element(vector, len / 2, leaves[0].erase());
        }
        let mut target = GcHeap::new().expect("target heap");
        target.register_traceable::<OpaqueLeaf>();
        target.register_traceable::<OpaqueVector>();
        // SAFETY: `image` was captured above in this process from the same
        // registered test body layouts.
        let relocation = unsafe { target.restore_old_space(&image) }.expect("restore");

        assert_eq!(image.byte_len() as u64, source.old_space_image_bytes());
        assert_eq!(image.object_count(), live as u64 + 1);
        assert_eq!(target.census().large.object_count, u64::from(large));
        assert_eq!(
            target.census().large.live_bytes,
            source.census().large.live_bytes
        );
        let restored = relocation
            .handle::<OpaqueVector>(&target, ImageOffset(vector.offset()))
            .expect("vector was captured");
        assert_eq!(target.borrow_current(restored).read(OpaqueVector::len), len);
        if live < len {
            assert!(
                target
                    .borrow_current(restored)
                    .read_resident(|v| v.get(len / 2))
                    .is_null()
            );
            target.set_vector_element(restored, len - 1, restored.erase());
            assert!(
                source
                    .borrow_current(vector)
                    .read_resident(|v| v.get(len - 1))
                    .is_null()
            );
        }
        for (index, source_leaf) in leaves.iter().enumerate() {
            let element = target
                .borrow_current(restored)
                .read_resident(|v| v.get(index));
            let leaf: Gc<OpaqueLeaf> = relocation
                .handle::<OpaqueLeaf>(&target, ImageOffset(source_leaf.offset()))
                .expect("leaf was captured");
            assert_eq!(element, leaf.erase(), "element {index} must be relocated");
            assert_eq!(
                target.borrow_current(leaf).read(|l| l.payload),
                index as u64,
                "and must still name the right object",
            );
        }
    }

    /// Trailing storage starts zeroed, so a body may treat it as empty
    /// slots without writing each one.
    #[test]
    fn trailing_storage_starts_zeroed() {
        let _guard = CAGE_TEST_LOCK.lock().expect("cage test lock");
        let mut heap = GcHeap::new().expect("heap");
        let vector: Gc<OpaqueVector> = OpaqueVector::allocate_old(&mut heap, 16).expect("vector");
        for index in 0..16 {
            assert!(
                heap.borrow_current(vector)
                    .read_resident(|v| v.get(index))
                    .is_null()
            );
        }
    }
}
