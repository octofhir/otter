//! Read-only inspection and exclusive tracing of initialized heap pages.
//!
//! # Contents
//! - [PublishedPage] pins one initialized interval for header traversal.
//! - Sorted snapshots visit each indexed page once in cage order.
//! - [Terminal] binds each terminal hook to the table and body that own it.
//! - [LargeSweep] applies the same terminal claim to both large generations.
//! - [StoppedPage] pairs each published interval with its own registrations.
//! - [StoppedPages] serializes payload walks after sweeping and marker joins.
//! - [`SpaceView`] classifies fillers and live bodies once for all consumers.
//! - [`LivePayload`] checks type identity before typed access.
//!
//! # Invariants
//! Views originate only from a synchronized heap. The borrow of each payload
//! ends with the visitor call. Forwarded and swept bodies are never exposed.
//!
//! # See also
//! - [`crate::census`] aggregates these observations.

mod cleanup;
pub(crate) use cleanup::CleanupTarget;

use super::{GcHeap, sweep::SweepTotals};
use crate::compressed::RawGc;
use crate::header::{FREE_TAG, GcHeader};
use crate::host_refs::HostRefTable;
use crate::page::{Page, PageCell, PageCells, SpaceKind};
use crate::trace::{SafeTraceable, TraceBody, TraceCell, TraceTable};

/// Only synchronized heap walks construct this view. A raw Page alone
/// cannot prove its published interval contains initialized headers.
pub(crate) struct PublishedPage<'h>(&'h Page);

impl<'h> PublishedPage<'h> {
    pub(crate) fn restored(placed: &'h crate::heap_image::PlacedPage<'_>) -> Self {
        Self(placed.page())
    }

    pub(crate) fn page(&self) -> &'h Page {
        self.0
    }

    /// Inspect cell extents before consuming this page for a typed copy.
    /// The callback receives only header data and cannot retain a cell.
    pub(crate) fn visit_headers(&self, mut visit: impl FnMut(&GcHeader, usize)) {
        for cell in PublishedPage(self.0).cells() {
            visit(cell.header(), cell.aligned());
        }
    }

    #[inline]
    pub(crate) fn cells(self) -> PageCells<'h> {
        PageCells::published(self)
    }
}

impl GcHeap {
    /// The census synchronizes outstanding buffers before issuing any view.
    pub(crate) fn image_pages(&self) -> impl Iterator<Item = PublishedPage<'_>> {
        self.census_spaces()
            .into_iter()
            .filter(|(kind, _)| matches!(kind, SpaceKind::Old | SpaceKind::Large))
            .flat_map(|(_, pages)| pages)
            .map(PublishedPage)
    }
}

pub(crate) struct SpaceView<'h> {
    heap: &'h GcHeap,
    pages: &'h [Page],
    table: &'h TraceTable,
    pub(crate) kind: SpaceKind,
}

impl GcHeap {
    pub(crate) fn inspection_spaces(&self) -> [SpaceView<'_>; 4] {
        self.census_spaces().map(|(kind, pages)| SpaceView {
            heap: self,
            pages,
            kind,
            table: self.trace_table(),
        })
    }
}

impl SpaceView<'_> {
    pub(crate) fn page_count(&self) -> usize {
        self.pages.len()
    }

    /// Return (allocated bytes, filler bytes) including all pages.
    pub(crate) fn visit(&self, mut visit: impl FnMut(LivePayload<'_>)) -> (u64, u64) {
        let mut allocated = 0;
        let mut fillers = 0;
        for page in self.pages {
            allocated += page.header().allocated_bytes() as u64;
            for cell in PublishedPage(page).cells() {
                let header = cell.header();
                if header.type_tag() == FREE_TAG {
                    fillers += u64::from(header.size_bytes());
                } else if !header.is_swept() && !header.is_forwarded() {
                    visit(LivePayload {
                        heap: self.heap,
                        cell: &cell,
                        table: self.table,
                    });
                }
            }
        }
        (allocated, fillers)
    }
}

/// A live cell borrowed for one [`GcHeap::for_each_live_body`] callback.
#[derive(Clone, Copy)]
pub struct LivePayload<'h> {
    heap: &'h GcHeap,
    cell: &'h PageCell<'h>,
    table: &'h TraceTable,
}

impl<'h> LivePayload<'h> {
    pub(super) fn heap(self) -> &'h GcHeap {
        self.heap
    }

    /// Registered tag of the live body.
    #[must_use]
    pub fn type_tag(self) -> u8 {
        self.cell.header().type_tag()
    }

    pub(crate) fn size_bytes(self) -> u64 {
        u64::from(self.cell.header().size_bytes())
    }

    /// Compressed header offset.
    #[must_use]
    pub fn raw(self) -> RawGc {
        self.cell.site()
    }

    /// Save a typed observation without letting a naked handle escape the walk.
    #[must_use]
    pub fn observe<T: SafeTraceable>(self) -> Option<super::Observed<T>> {
        super::Observed::from_live(self)
    }

    #[inline]
    pub(crate) fn is<T: SafeTraceable>(self) -> bool {
        self.type_tag() == T::TYPE_TAG
            && self.table.registered_as::<T>()
            && self.cell.header().payload_size() as usize >= size_of::<T>()
    }

    /// Supply a pin only for the checked registration, never a raw address.
    pub(crate) fn checked_body<T: SafeTraceable>(self) -> Option<crate::trace::TraceBody<'h>> {
        if !self.is::<T>() {
            return None;
        }
        Some(crate::trace::TraceBody::from_cell(self.cell))
    }
}

/// An exclusive heap borrow pins the entire index across successive passes.
/// Headers may be indexed for the pause. Each mutable cell stays local to
/// one invocation, so a subsequent pass cannot alias the first one's payload.
pub(crate) struct StoppedPages<'h, const N: usize = 4> {
    spaces: [(SpaceKind, &'h [Page]); N],
    table: &'h TraceTable,
}

impl GcHeap {
    pub(crate) fn stopped_pages(&mut self) -> StoppedPages<'_> {
        assert!(
            !self.marking.is_concurrent(),
            "join marker workers before tracing"
        );
        StoppedPages {
            spaces: self.census_spaces(),
            table: &self.trace_table,
        }
    }
}

/// A single-use grant from a stopped walk. Only this module can pair
/// the published range and its owning registrations. The trace layer
/// consumes both together and never accepts an arbitrary page iterator.
pub(crate) struct StoppedPage<'h> {
    page: PublishedPage<'h>,
    table: &'h TraceTable,
}

impl<'h> StoppedPage<'h> {
    fn new(page: &'h Page, table: &'h TraceTable) -> Self {
        Self {
            page: PublishedPage(page),
            table,
        }
    }

    pub(crate) fn into_parts(self) -> (&'h TraceTable, PageCells<'h>) {
        (self.table, self.page.cells())
    }
}

impl GcHeap {
    /// Follow the sorted snapshot index one page at a time. Offsets only
    /// select pages and verify traversal order. They never form pointers.
    pub(crate) fn visit_snapshot_cells(
        &mut self,
        offsets: &[u32],
        mut visit: impl FnMut(usize, &mut TraceCell<'_>) -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        assert!(!self.marking.is_concurrent() && self.sweeping.is_none());
        let invalid = || std::io::Error::other("snapshot index disagrees with live pages");
        let mut next = 0;
        while let Some(&offset) = offsets.get(next) {
            let page = self
                .old_space
                .region_page(offset)
                .or_else(|| self.large_space.region_page(offset))
                .or_else(|| self.young_large_space.region_page(offset))
                .or_else(|| self.new_space.region_page(offset))
                .ok_or_else(invalid)?;
            let start = next;
            for mut cell in StoppedPage::new(page, &self.trace_table).live_cells() {
                if offsets.get(next) != Some(&cell.raw().offset()) {
                    return Err(invalid());
                }
                visit(next, &mut cell)?;
                next += 1;
            }
            if next == start {
                return Err(invalid());
            }
        }
        Ok(())
    }
}

impl<'h, const N: usize> StoppedPages<'h, N> {
    pub(crate) fn visit(
        &mut self,
        include: impl Fn(SpaceKind) -> bool,
        mut visit: impl FnMut(SpaceKind, &mut TraceCell<'h>),
    ) {
        for (kind, pages) in self.spaces {
            if !include(kind) {
                continue;
            }
            for page in pages {
                for mut cell in StoppedPage::new(page, self.table).live_cells() {
                    visit(kind, &mut cell);
                }
            }
        }
    }
}

/// Both large spaces dedicate a region to one object. The young pass
/// keeps a promoted body, the old pass keeps a marked body. Only this
/// walk can consume a dead payload and run its hooks before page release.
struct LargeSweep<'h> {
    table: &'h TraceTable,
    hosts: &'h mut crate::host_refs::HostRefTable,
}

impl LargeSweep<'_> {
    #[inline]
    fn retain(&mut self, page: &Page, mut keep: impl FnMut(&GcHeader) -> bool) -> bool {
        let mut retained = false;
        for cell in PublishedPage(page).cells() {
            let header = cell.header();
            if header.type_tag() == FREE_TAG || header.is_swept() {
                continue;
            }
            if keep(header) {
                retained = true;
                continue;
            }
            // Dedicated pages never forward. Only this stopped walk owns
            // the unswept body and its associated host table.
            Terminal {
                table: self.table,
                body: TraceBody::from_cell(&cell),
                hosts: Some(self.hosts),
            }
            .finish();
        }
        retained
    }
}

impl GcHeap {
    /// An unswept cycle or a restored image may still have marked headers.
    pub(super) fn clear_old_marks(&mut self) {
        for view in self.inspection_spaces() {
            if matches!(view.kind, SpaceKind::Old | SpaceKind::Large) {
                for page in view.pages {
                    for cell in PublishedPage(page).cells() {
                        cell.header().clear_mark();
                    }
                }
            }
        }
    }

    /// The finishing scavenge leaves the nursery with only survivors.
    /// Their old targets are roots. Split the borrow to feed the marker
    /// without exposing the heap during an exclusive trace.
    pub(super) fn shade_young_edges(&mut self) {
        assert!(!self.marking.is_concurrent() && self.sweeping.is_none());
        debug_assert_eq!(self.lab_start, 0);
        let mut nursery = StoppedPages {
            spaces: [(SpaceKind::NewFrom, self.new_space.from_pages())],
            table: &self.trace_table,
        };
        nursery.visit(
            |_| true,
            |_, cell| {
                cell.edges(|raw| {
                    if let Some(edge) = crate::GcEdge::from_raw(raw) {
                        edge.mark(&mut self.marking);
                    }
                });
            },
        );
    }

    /// After evacuation, promote dedicated regions in place and release
    /// the rest. Return their released allocation bytes.
    pub(super) fn finish_young_large(&mut self) -> usize {
        assert!(!self.marking.is_concurrent() && self.sweeping.is_none());
        let mut sweep = LargeSweep {
            table: &self.trace_table,
            hosts: &mut self.host_refs,
        };
        self.young_large_space
            .promote_or_release(&mut self.large_space, |page| {
                sweep.retain(page, |header| !header.is_young())
            })
    }

    /// Only live dedicated regions and the entire post-flip nursery
    /// contribute to retained bytes. Nursery fillers have no live tag.
    pub(super) fn sweep_large_and_count_nursery(&mut self) -> SweepTotals {
        self.marking.assert_ready_to_sweep();
        let mut totals = SweepTotals::default();
        let track_cap = self.max_heap_bytes != 0;
        let mut sweep = LargeSweep {
            table: &self.trace_table,
            hosts: &mut self.host_refs,
        };
        for page in self.large_space.pages() {
            sweep.retain(page, |header| {
                let size = header.size_bytes() as usize;
                if !header.is_marked() {
                    totals.reclaimed += size;
                    return false;
                }
                header.clear_mark();
                totals.record_live(header.type_tag(), size);
                true
            });
            if track_cap && page.header().live_bytes() != 0 {
                totals.retained = totals
                    .retained
                    .saturating_add(page.header().allocated_bytes() as u64);
            }
        }
        for page in self.new_space.from_pages() {
            if track_cap {
                totals.retained = totals
                    .retained
                    .saturating_add(page.header().allocated_bytes() as u64);
            }
            for cell in PublishedPage(page).cells() {
                let header = cell.header();
                if header.type_tag() != FREE_TAG {
                    totals.record_live(header.type_tag(), header.size_bytes() as usize);
                }
            }
        }
        let _ = self.large_space.reap_dead_pages();
        totals
    }
}

/// Only a completed evacuation, a sweep or the heap destructor owns these cells.
/// The latter releases host storage as a whole after the page walk.
pub(crate) struct Terminal<'table, 'page> {
    table: &'table TraceTable,
    body: TraceBody<'page>,
    hosts: Option<&'table mut HostRefTable>,
}

impl<'table, 'page> Terminal<'table, 'page> {
    fn dispose(table: &'table TraceTable, body: TraceBody<'page>) {
        let header = body.header();
        let tag = header.type_tag();
        if tag != FREE_TAG
            && table.needs_disposal(tag)
            && !header.is_swept()
            && !header.is_forwarded()
        {
            Self {
                table,
                body,
                hosts: None,
            }
            .finish();
        }
    }

    pub(crate) fn into_parts(
        self,
    ) -> (
        &'table TraceTable,
        TraceBody<'page>,
        Option<&'table mut HostRefTable>,
    ) {
        (self.table, self.body, self.hosts)
    }
}
