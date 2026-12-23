//! Capture and restore the old generation as a page image.
//!
//! A runtime spends most of its startup building a graph that rarely
//! changes: intrinsics, prototypes, shapes, native callables. An opaque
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
//! second visit after every edge has moved.
//!
//! # Contents
//!
//! - [`HeapImage`] — the captured pages.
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
//! - Clones share immutable page buffers and hook metadata.
//!   An in-process capture owns its page bytes. A decoded executable image
//!   borrows its static section until restore copies each page into the cage.
//! - Large in-process regions on macOS can use private copy-on-write pages
//!   during both capture and restore.
//!   All restores own independent writable bytes and pay full logical usage.
//! - Relocation indexes terminal hooks on closed ordinary old pages. A sweep
//!   or new finalizer invalidates that index before disposal can use it.
//! - Restored pages are old-generation and unmarked. The image carries no
//!   mark state; a restore starts a fresh collection cycle.
//! - An image never crosses an executable or type-layout boundary. It
//!   crosses a process only as the startup image of the executable that
//!   wrote it ([`HeapImage::encode`] / [`HeapImage::decode`]); static
//!   pointers then move with the executable as one unit, and the VM slides
//!   them by the image anchor's displacement after the page restore.
//! - Each page records offsets of bodies with sever or disposal hooks in walk order.
//!   A body that owns storage outside the heap
//!   would otherwise restore as a second owner. A registered sever hook must
//!   replace such fields without reading or dropping the copied value before
//!   the first trace; the safe VM wrapper then rebuilds semantic side state.
//!
//! # See also
//!
//! - [`crate::census`] — what a runtime actually leaves in old space.
//! - [`crate::external_refs`] — how bodies name non-GC addresses.

#[cfg(all(target_os = "macos", not(miri)))]
mod darwin;
mod roots;
pub use roots::ImageOffset;

use std::borrow::Cow;
use std::sync::Arc;

use crate::compressed::RawGc;
use crate::header::FREE_TAG;
use crate::heap::GcHeap;
use crate::oom::OutOfMemory;
use crate::page::{PAGE_SIZE, Page, SpaceKind};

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
    /// Bytes `[0, bump_cursor)` of the region — its header followed by
    /// every object it had bump-allocated.
    bytes: Cow<'static, [u8]>,
    /// Page-relative u32 byte offsets, with bit zero marking a required sever
    /// hook. Ordinary header alignment leaves this bit available. Startup images
    /// borrow these bytes directly even if the section is unaligned.
    hook_offsets: Cow<'static, [u8]>,
}

fn hook_offsets(bytes: &[u8]) -> impl Iterator<Item = (usize, bool)> + '_ {
    bytes.as_chunks::<4>().0.iter().map(|&word| {
        let packed = u32::from_le_bytes(word);
        ((packed & !1) as usize, packed & 1 != 0)
    })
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
        self.pages
            .iter()
            .map(|p| p.bytes.len() + p.hook_offsets.len())
            .sum()
    }

    /// Append the image's pages and counts to `out`.
    pub fn encode(&self, out: &mut crate::image_codec::ImageWriter) {
        out.u64(self.source_cage_base);
        out.u64(self.object_count);
        out.u64(self.live_bytes);
        out.len(self.pages.len());
        for page in self.pages.iter() {
            out.u32(page.cage_offset);
            out.u32(page.span_pages);
            out.bytes(&page.bytes);
            out.bytes(&page.hook_offsets);
        }
    }

    /// Read back an image [`Self::encode`] wrote, or `None` for a stream
    /// that does not hold one.
    ///
    /// # Safety
    /// The bytes must be an image this same executable encoded: restoring
    /// them trusts every page byte as a body this build laid out.
    pub unsafe fn decode(input: &mut crate::image_codec::ImageReader<'static>) -> Option<Self> {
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
            let PageRecord {
                cage_offset,
                span_pages,
                bytes,
                offsets,
                ..
            } = record;
            pages.push(PageImage {
                hook_offsets: Cow::Borrowed(offsets),
                cage_offset,
                span_pages,
                bytes: Cow::Borrowed(bytes),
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
    bytes: &'a [u8],
    offsets: &'a [u8],
    end: u64,
}

fn read_page<'a>(
    input: &mut crate::image_codec::ImageReader<'a>,
    previous_end: u64,
) -> Option<PageRecord<'a>> {
    let cage_offset = input.u32()?;
    let span_pages = input.u32()?;
    let bytes = input.bytes()?;
    let end = checked_page_end(previous_end, cage_offset, span_pages, bytes.len())?;
    let offsets = input.bytes()?;
    if !offsets.len().is_multiple_of(4) {
        return None;
    }
    let mut previous = 0;
    for (offset, _) in hook_offsets(offsets) {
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
        offsets,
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
    starts: roots::ObjectStarts,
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
                starts: roots::ObjectStarts::new(&[]),
            };
        };
        let (last, _) = pages.clone().next_back().unwrap();
        let mut destinations = vec![Self::MISSING; (last - first) as usize / PAGE_SIZE + 1];
        for (from, to) in pages {
            destinations[(from - first) as usize / PAGE_SIZE] = (to as usize / PAGE_SIZE) as u16;
        }
        Self {
            first,
            starts: roots::ObjectStarts::new(&destinations),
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
    // Both capture and admission visit exactly the same tenured regions.
    fn image_pages(&self) -> impl Iterator<Item = &Page> {
        self.census_spaces()
            .into_iter()
            .filter(|(kind, _)| matches!(kind, SpaceKind::Old | SpaceKind::Large))
            .flat_map(|(_, pages)| pages)
    }

    // Use the same selector for exact admission and capture. The captured
    // trace registrations are part of the unsafe restore contract.
    fn visit_hook_offsets(&self, page: &Page, mut visit: impl FnMut(u32)) {
        // SAFETY: capture visits initialized headers in quiescent old space.
        unsafe {
            page.for_each_object(|header, offset| {
                let tag = (*header).type_tag();
                let sever = self.trace_table().get_sever_restored(tag).is_some();
                if tag != FREE_TAG && (sever || self.trace_table().needs_disposal(tag)) {
                    let offset = u32::try_from(offset).expect("page offset fits the cage");
                    debug_assert_eq!(offset & 1, 0);
                    visit(offset | u32::from(sever));
                }
            });
        }
    }

    /// Exact byte length of the page buffers and hook lists for the next capture,
    /// provided the heap is unchanged. Includes headers and bump-space gaps.
    #[must_use]
    pub fn old_space_image_bytes(&self) -> u64 {
        self.image_pages()
            .map(|page| {
                let mut bytes = page.header().bump_cursor as u64;
                self.visit_hook_offsets(page, |_| bytes += 4);
                bytes
            })
            .sum()
    }

    /// Capture the old generation as a relocatable page image.
    ///
    /// # Errors
    ///
    /// [`ImageError::NurseryNotEmpty`] when live objects sit in the nursery.
    /// The image would then describe only part of the graph.
    pub fn capture_old_space(&self) -> Result<HeapImage, ImageError> {
        let census = self.census();
        let stray = census.young.object_count + census.young_large.object_count;
        if stray != 0 {
            return Err(ImageError::NurseryNotEmpty { objects: stray });
        }
        let mut pages = Vec::new();
        for page in self.image_pages() {
            let header = page.header();
            let len = header.bump_cursor;
            // SAFETY: `[0, bump_cursor)` is initialised page memory — the
            // header plus every object bump-allocated into it.
            let source = unsafe { std::slice::from_raw_parts(page.base_ptr(), len) };
            #[cfg(all(target_os = "macos", not(miri)))]
            let bytes = darwin::capture(source, header.span_pages);
            #[cfg(not(all(target_os = "macos", not(miri))))]
            let bytes = source.to_vec();
            let mut offsets = Vec::new();
            self.visit_hook_offsets(page, |offset| {
                offsets.extend_from_slice(&offset.to_le_bytes())
            });
            pages.push(PageImage {
                hook_offsets: Cow::Owned(offsets.into_boxed_slice().into_vec()),
                cage_offset: page.cage_offset(),
                span_pages: header.span_pages,
                bytes: Cow::Owned(bytes),
            });
        }
        pages.sort_by_key(|p| p.cage_offset);
        Ok(HeapImage {
            source_cage_base: crate::cage_base() as u64,
            pages: pages.into(),
            object_count: census.old.object_count + census.large.object_count,
            live_bytes: census.old.live_bytes + census.large.live_bytes,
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
        let mut held_back: Vec<Page> = Vec::new();
        let mut placed: Vec<(u32, Page)> = Vec::with_capacity(image.pages.len());
        for entry in image.pages.iter() {
            let mut page = loop {
                let candidate = Page::new_spanning(SpaceKind::Old, entry.span_pages)
                    .ok_or(OutOfMemory::CageExhausted)?;
                if image.overlaps(candidate.cage_offset(), entry.span_pages) {
                    held_back.push(candidate);
                    continue;
                }
                break candidate;
            };
            // SAFETY: `page` is a live region of `span_pages * PAGE_SIZE` bytes and
            // `entry.bytes` is at most that long; the two never overlap.
            unsafe {
                #[cfg(all(target_os = "macos", not(miri)))]
                let copied = darwin::restore(entry, page.base_ptr());
                #[cfg(not(all(target_os = "macos", not(miri))))]
                let copied = 0;
                let tail = &entry.bytes[copied..];
                std::ptr::copy_nonoverlapping(
                    tail.as_ptr(),
                    page.base_ptr().add(copied),
                    tail.len(),
                );
            }
            // The copied header still names the capturing page. The span
            // width is identical by construction (the placement above
            // allocated the same number of consecutive pages).
            let offset = page.cage_offset();
            let header = page.header_mut();
            header.cage_offset = offset;
            // Preserve the captured space even for single-page large bodies.
            debug_assert!(matches!(header.space, SpaceKind::Old | SpaceKind::Large));
            debug_assert_eq!(header.span_pages, entry.span_pages);
            placed.push((entry.cage_offset, page));
        }
        let mut relocation = Relocation::new(
            placed
                .iter()
                .map(|(from, page)| (*from, page.cage_offset())),
        );

        // 2) Sever foreign ownership BEFORE the first trace: a body
        // whose trace impl dereferences capture-process pointers (a
        // host-data vtable, a malloc'd table) would crash the very
        // relocation walk below. Registered hooks overwrite those
        // fields with process-local state, without reading them.
        let mut disposal = Vec::new();
        let mut indexed = 0;
        for (entry, (_, page)) in image.pages.iter().zip(&placed) {
            for (offset, sever_required) in hook_offsets(&entry.hook_offsets) {
                // SAFETY: capture recorded only live registered headers at
                // these offsets. Placement preserves the entire page prefix,
                // and the restore contract requires identical registrations.
                unsafe {
                    let header = page
                        .base_ptr()
                        .add(offset)
                        .cast::<crate::header::GcHeader>();
                    let tag = (*header).type_tag();
                    if sever_required {
                        let sever = self
                            .trace_table()
                            .get_sever_restored(tag)
                            .ok_or(ImageError::UnregisteredTypeTag { type_tag: tag })?;
                        sever(header);
                    }
                    if self.trace_table().needs_disposal(tag) {
                        indexed += 1;
                        if page.header().space == SpaceKind::Old {
                            disposal.push(RawGc(page.cage_offset() + offset as u32));
                        }
                    }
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
        let mut failure: Option<ImageError> = None;
        // Per type tag: the restored bodies and their bytes, for the heap's
        // statistics, which count allocations and would otherwise miss them.
        // Keep only headers, never slot pointers (which may be temporary).
        // Pages stay pinned and unpublished until the entire queue is drained.
        let mut retrace = Vec::new();
        let mut restored = vec![(0usize, 0usize); 256];
        for (from, page) in &placed {
            let page_index = (*from - relocation.first) as usize / PAGE_SIZE;
            // The tracer needs the page map for forward references. Accumulate
            // starts separately until that immutable borrow has ended.
            let mut starts = [0u64; PAGE_SIZE / crate::page::CELL_SIZE / 64];
            // SAFETY: the copied bytes are a faithful page prefix, so every
            // header up to `bump_cursor` is one this heap's trace table can
            // describe.
            unsafe {
                page.for_each_object(|header, _| {
                    if failure.is_some() {
                        return;
                    }
                    let tag = (*header).type_tag();
                    if tag == FREE_TAG {
                        return;
                    }
                    if !(*header).is_swept() && !(*header).is_forwarded() {
                        roots::ObjectStarts::record(
                            &mut starts,
                            header.addr() - page.base_ptr().addr(),
                        );
                    }
                    let row = &mut restored[tag as usize];
                    row.0 += 1;
                    row.1 += crate::page::align_up(
                        (*header).size_bytes() as usize,
                        crate::page::CELL_SIZE,
                    );
                    // A restored generation starts a fresh cycle.
                    if (*header).is_marked() {
                        (*header).clear_mark();
                    }
                    let Some(trace) = self.trace_table().image_trace(tag) else {
                        failure = Some(ImageError::UnregisteredTypeTag { type_tag: tag });
                        return;
                    };
                    trace(header, &relocation);
                    if self.trace_table().needs_image_retrace(tag) {
                        retrace.push(header);
                    }
                });
            }
            relocation.starts.row(page_index).copy_from_slice(&starts);
        }
        if let Some(err) = failure {
            return Err(err);
        }
        drop(held_back);

        // 3b) Recompute derived addresses in the original walk order, now
        // that even references reached through another body are relocated.
        for header in retrace {
            // SAFETY: each header is in a still-owned placed page and was
            // successfully traced above. No collection or tag change intervenes.
            unsafe {
                let trace = self
                    .trace_table()
                    .get((*header).type_tag())
                    .expect("registered image body");
                trace(header, &mut crate::trace::body_tracer(&mut |_| {}));
            }
        }

        drop(cage_scope);

        // 4) Adopt the pages and account for what they hold.
        for (_, page) in placed {
            self.adopt_restored_old_page(page);
        }
        // A destination-only finalizer may require more hooks than the
        // captured list contains. Count all regions on both sides, including
        // large ones, and retain the ordinary full walk on any mismatch.
        let expected = self.account_restored_image(image.live_bytes, &restored);
        if indexed == expected {
            // SAFETY: the captured offsets are unique and in page order.
            // Every indexed body requires disposal under the target table,
            // so equal counts prove coverage. Large pages are walked separately.
            unsafe { self.index_restored_disposal(disposal) };
        }
        relocation.starts.bind(self);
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
        writer.bytes(&vec![0; body_size]);
        let mut hooks = Vec::new();
        for offset in [PAGE_HEADER_SIZE, PAGE_HEADER_SIZE + 2 * CELL_SIZE + 1] {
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
            assert_eq!(page.offsets.len() % 4, 0);
            let mut lower = PAGE_HEADER_SIZE;
            for (offset, _) in hook_offsets(page.offsets) {
                assert!(offset >= lower && offset.is_multiple_of(CELL_SIZE));
                assert!(
                    page.bytes
                        .get(offset..)
                        .is_some_and(|tail| tail.len() >= size_of::<crate::header::GcHeader>())
                );
                lower = offset + 1;
            }
            true
        };
        assert!(parse(&bytes));
        for end in 0..bytes.len() {
            assert!(!parse(&bytes[..end]));
        }
        // Exhaust all one-byte substitutions in lengths, addresses and hooks.
        for index in (0..12).chain(12 + body_size..bytes.len()) {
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
                    bytes: Cow::Borrowed(&[]),
                    hook_offsets: Cow::Borrowed(&[]),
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
                first: leaf.raw(),
                second: other.raw(),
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
    fn round_trip_preserves_the_graph_through_relocation() {
        let _guard = CAGE_TEST_LOCK.lock().expect("cage test lock");
        let (source, pair) = tenured_heap();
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

        let key = ImageOffset(pair.offset());
        let restored: Gc<OpaquePair> = relocation.handle(&target, key).unwrap();
        assert!(relocation.handle::<OpaqueLeaf>(&target, key).is_err());
        assert!(relocation.resolve(&source, key).is_err());
        for offset in [
            0,
            pair.offset() + 1,
            pair.offset() + crate::header::HEADER_SIZE as u32,
            u32::MAX,
        ] {
            assert!(relocation.resolve(&target, ImageOffset(offset)).is_err());
        }
        let (first, second) = target.read_payload(restored, |p| (p.first, p.second));
        // Both edges must now name the restored copies, not the source
        // heap's offsets.
        let first_leaf: Gc<OpaqueLeaf> = target.cast_raw_if_type(first).unwrap();
        let second_leaf: Gc<OpaqueLeaf> = target.cast_raw_if_type(second).unwrap();
        assert_eq!(target.read_payload(first_leaf, |l| l.payload), 7);
        assert_eq!(target.read_payload(second_leaf, |l| l.payload), 9);
        // And the source heap is untouched.
        let source_first: Gc<OpaqueLeaf> = source
            .cast_raw_if_type(source.read_payload(pair, |p| p.first))
            .unwrap();
        assert_eq!(source.read_payload(source_first, |l| l.payload), 7);
        target.collect_full(&mut |_| {}).unwrap();
        assert!(relocation.resolve(&target, key).is_err());
    }

    #[test]
    fn sever_index_survives_encoding_and_runs_before_any_trace() {
        struct Owned(u64);
        impl crate::SafeTraceable for Owned {
            const TYPE_TAG: u8 = 1;
            fn trace_slots_safe(&mut self, _: &mut crate::BodyTracer<'_>) {
                // The donor is never traced with this sentinel until after
                // capture. Every restored visit must see the replacement.
                assert_ne!(self.0, 99);
            }
        }
        impl crate::trace::SeverRestoredPayload for Owned {
            fn sever_restored_payload(&mut self) {
                self.0 = 0;
            }
        }
        let _guard = CAGE_TEST_LOCK.lock().unwrap();
        let mut source = GcHeap::new().unwrap();
        source.register_sever_restored::<Owned>();
        source.set_tenure_all(true);
        let owned = source.alloc(Owned(0)).unwrap();
        let leaf = source.alloc(OpaqueLeaf { payload: 19 }).unwrap();
        let other = source.alloc(Owned(0)).unwrap();
        source.with_payload(owned, |body| body.0 = 99);
        source.with_payload(other, |body| body.0 = 99);
        let image = source.capture_old_space().unwrap();
        assert_eq!(image.byte_len() as u64, source.old_space_image_bytes());
        let page_bytes: usize = image.pages.iter().map(|p| p.bytes.len()).sum();
        assert_eq!(image.byte_len(), page_bytes + 8);

        let mut out = crate::image_codec::ImageWriter::new();
        image.encode(&mut out);
        let bytes = Box::leak(out.into_bytes().into_boxed_slice());
        let mut reader = crate::image_codec::ImageReader::new(bytes);
        // SAFETY: encoded above with this executable and identical layouts.
        let decoded = unsafe { HeapImage::decode(&mut reader) }.unwrap();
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
                    target.read_payload(
                        map.handle::<Owned>(&target, ImageOffset(handle.offset()))
                            .unwrap(),
                        |v| v.0
                    ),
                    0
                );
                assert_eq!(source.read_payload(handle, |v| v.0), 99);
            }
            assert_eq!(
                target.read_payload(
                    map.handle::<OpaqueLeaf>(&target, ImageOffset(leaf.offset()))
                        .unwrap(),
                    |v| v.payload
                ),
                19
            );
        }
    }

    #[test]
    fn restore_retraces_only_bodies_that_may_need_derived_addresses() {
        struct Direct {
            edge: crate::Gc<OpaqueLeaf>,
            visits: u32,
            image_visits: u32,
        }
        impl crate::SafeTraceable for Direct {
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
        let before = source.read_payload(direct, |body| body.visits);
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
        target.read_payload(direct, |body| {
            assert_eq!(body.visits, before);
            assert_eq!(body.image_visits, 1);
            assert_eq!(
                body.edge.raw(),
                map.resolve(&target, leaf.raw().into()).unwrap()
            );
        });
        target.read_payload(derived, |body| {
            assert_eq!(body.edge.raw(), direct.raw());
            assert_eq!(body.cached, direct.raw());
        });
    }

    #[test]
    fn restore_refuses_a_heap_that_already_holds_old_pages() {
        let _guard = CAGE_TEST_LOCK.lock().expect("cage test lock");
        let (source, _pair) = tenured_heap();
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
        let (source, _pair) = tenured_heap();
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

    /// A body whose references live in trailing storage inside its own
    /// cell restores completely: the array travels with the object, and
    /// relocation rewrites every element.
    ///
    /// Cover ordinary storage and both single-page and spanning large regions.
    #[test]
    fn a_body_with_trailing_storage_restores_whole() {
        check_trailing_storage::<64>(false);
        check_trailing_storage::<{ PAGE_SIZE / 5 }>(true);
        check_trailing_storage::<{ PAGE_SIZE / 2 }>(true);
    }

    fn check_trailing_storage<const LEN: usize>(large: bool) {
        let _guard = CAGE_TEST_LOCK.lock().expect("cage test lock");
        let mut source = GcHeap::new().expect("heap");
        source.set_tenure_all(true);

        let mut leaves = Vec::with_capacity(LEN);
        for payload in 0..LEN as u64 {
            leaves.push(source.alloc(OpaqueLeaf { payload }).expect("leaf"));
        }
        let vector: Gc<OpaqueVector> =
            OpaqueVector::allocate_old(&mut source, LEN).expect("vector");
        for (index, leaf) in leaves.iter().enumerate() {
            source.with_payload(vector, |v| {
                v.set(index, leaf.raw());
                true
            });
        }
        source.set_tenure_all(false);

        let image = source.capture_old_space().expect("capture");
        let mut target = GcHeap::new().expect("target heap");
        target.register_traceable::<OpaqueLeaf>();
        target.register_traceable::<OpaqueVector>();
        // SAFETY: `image` was captured above in this process from the same
        // registered test body layouts.
        let relocation = unsafe { target.restore_old_space(&image) }.expect("restore");

        assert_eq!(image.byte_len() as u64, source.old_space_image_bytes());
        assert_eq!(image.object_count(), LEN as u64 + 1);
        assert_eq!(target.census().large.object_count, u64::from(large));
        assert_eq!(
            target.census().large.live_bytes,
            source.census().large.live_bytes
        );
        let restored = relocation
            .handle::<OpaqueVector>(&target, ImageOffset(vector.offset()))
            .expect("vector was captured");
        assert_eq!(target.read_payload(restored, OpaqueVector::len), LEN);
        for (index, source_leaf) in leaves.iter().enumerate() {
            let element = target.read_payload(restored, |v| v.get(index));
            let leaf: Gc<OpaqueLeaf> = relocation
                .handle::<OpaqueLeaf>(&target, ImageOffset(source_leaf.offset()))
                .expect("leaf was captured");
            assert_eq!(element, leaf.raw(), "element {index} must be relocated");
            assert_eq!(
                target.read_payload(leaf, |l| l.payload),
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
            assert!(heap.read_payload(vector, |v| v.get(index)).is_null());
        }
    }
}
