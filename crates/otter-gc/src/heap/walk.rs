//! Read-only inspection of initialized heap pages.
//!
//! # Contents
//! - [`SpaceView`] classifies fillers and live bodies once for all consumers.
//! - [`LivePayload`] checks type identity before typed access.
//!
//! # Invariants
//! Views originate only from a synchronized heap. The borrow of each payload
//! ends with the visitor call. Forwarded and swept bodies are never exposed.
//!
//! # See also
//! - [`crate::census`] aggregates these observations.

use super::GcHeap;
use crate::compressed::{Gc, RawGc, cage_base_addr};
use crate::header::{FREE_TAG, GcHeader};
use crate::page::{Page, SpaceKind};
use crate::trace::{SafeTraceable, TraceTable};

pub(crate) struct SpaceView<'h> {
    pages: &'h [Page],
    table: &'h TraceTable,
    pub(crate) kind: SpaceKind,
}

impl GcHeap {
    pub(crate) fn inspection_spaces(&self) -> [SpaceView<'_>; 4] {
        self.census_spaces().map(|(kind, pages)| SpaceView {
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
            allocated += page.header().allocated_bytes as u64;
            // SAFETY: census_spaces synchronized the allocation buffers. The
            // borrowed heap owns all headers up to the published bump cursor
            // and cannot move or reclaim them during the callback.
            unsafe {
                page.for_each_object(|ptr, _| {
                    let header = &*ptr;
                    if header.type_tag() == FREE_TAG {
                        fillers += u64::from(header.size_bytes());
                    } else if !header.is_swept() && !header.is_forwarded() {
                        visit(LivePayload {
                            header,
                            payload: ptr.add(1).cast(),
                            table: self.table,
                        });
                    }
                });
            }
        }
        (allocated, fillers)
    }
}

/// A live cell borrowed for one [`GcHeap::for_each_live_body`] callback.
#[derive(Clone, Copy)]
pub struct LivePayload<'h> {
    header: &'h GcHeader,
    payload: *const u8,
    table: &'h TraceTable,
}

impl<'h> LivePayload<'h> {
    /// Registered tag of the live body.
    #[must_use]
    pub fn type_tag(self) -> u8 {
        self.header.type_tag()
    }

    pub(crate) fn size_bytes(self) -> u64 {
        u64::from(self.header.size_bytes())
    }

    /// Compressed header offset.
    #[must_use]
    pub fn raw(self) -> RawGc {
        RawGc((std::ptr::from_ref(self.header).addr() - cage_base_addr()) as u32)
    }

    /// The body's typed handle, when it is a `T`.
    #[must_use]
    pub fn handle<T: SafeTraceable>(self) -> Option<Gc<T>> {
        if self.type_tag() != T::TYPE_TAG || !self.table.registered_as::<T>() {
            return None;
        }
        // SAFETY: the offset identifies the live header checked above.
        Some(unsafe { Gc::from_offset(self.raw().0) })
    }

    /// Borrow the body only if its registered Rust type is exactly `T`.
    #[must_use]
    pub fn downcast<T: SafeTraceable>(self) -> Option<&'h T> {
        self.handle::<T>()?;
        // SAFETY: the walk supplies the initialized payload following this
        // header. The registration proves its type for the visitor's borrow.
        Some(unsafe { &*self.payload.cast::<T>() })
    }
}
