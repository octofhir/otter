//! Safe write-barrier child enumeration for contributor-facing
//! mutation APIs.
//!
//! VM and builtin authors should not call raw barrier entry points or
//! manufacture slot pointers. Instead, values that may contain GC
//! edges implement [`GcStore`], and mutation helpers call
//! [`crate::Local::store_field`] to publish a field. The heap owns the
//! remembered set and the insertion barrier.
//!
//! # Contents
//!
//! - [`GcEdge`] — opaque outgoing GC edge reported by a stored value.
//! - [`GcStore`] — safe trait for enumerating edges in a stored value.
//!
//! # Invariants
//!
//! - [`GcEdge`] does not expose the raw compressed pointer to
//!   downstream crates.
//! - Implementing [`GcStore`] is safe Rust: implementations may only
//!   report already-owned [`crate::Gc`] handles as outgoing edges.
//! - Only the collector can turn erased slot metadata into a strong
//!   edge. A weak observation alone cannot establish a strong edge.
//! - The remembered set records the owner independently of slot location.
//!
//! # See also
//!
//! - [GC API](../../../docs/book/src/engine/gc-api.md)

use crate::compressed::{Gc, RawGc};
use std::num::NonZeroU32;

/// Opaque outgoing edge reported by a value being stored in a
/// GC-managed parent object.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GcEdge {
    offset: NonZeroU32,
    // Erasure must not make a mutator handle transferable.
    local: std::marker::PhantomData<Gc<()>>,
}

static_assertions::assert_not_impl_any!(GcEdge: Send, Sync);
static_assertions::assert_eq_size!(Option<GcEdge>, u32);

impl GcEdge {
    /// Build an edge from a typed GC handle.
    #[must_use]
    pub fn from_gc<T: ?Sized>(gc: Gc<T>) -> Option<Self> {
        Self::from_raw(gc.raw())
    }

    /// An initialized strong slot reported by the collector's own visitors.
    #[must_use]
    pub(crate) fn from_raw(raw: RawGc) -> Option<Self> {
        NonZeroU32::new(raw.offset()).map(|offset| Self {
            offset,
            local: std::marker::PhantomData,
        })
    }

    pub(crate) fn raw(self) -> RawGc {
        RawGc(self.offset.get())
    }
}

/// Safe trait for values that can be stored into a GC-managed parent.
///
/// Implementations report the outgoing GC edges owned by `self`. They
/// do not receive raw slot pointers and do not call barriers
/// themselves.
pub trait GcStore {
    /// A word with zero or one outgoing edge can be decoded before binding
    /// the parent barrier. Aggregates default to testing the parent first
    /// so an inactive barrier need not walk an entire payload. This only
    /// selects traversal order. Both paths process every reported edge
    /// while marking, even if a type overstates this guarantee.
    const SINGLE_SLOT: bool = false;

    /// Visit every outgoing edge owned by this stored value.
    fn visit_gc_edges(&self, visitor: &mut (impl FnMut(GcEdge) + ?Sized));
}

// A compound write may install just the rooted source.
impl GcStore for () {
    const SINGLE_SLOT: bool = true;

    #[inline]
    fn visit_gc_edges(&self, _: &mut (impl FnMut(GcEdge) + ?Sized)) {}
}

impl<T: ?Sized> GcStore for Gc<T> {
    const SINGLE_SLOT: bool = true;

    #[inline]
    fn visit_gc_edges(&self, visitor: &mut (impl FnMut(GcEdge) + ?Sized)) {
        if let Some(edge) = GcEdge::from_gc(*self) {
            visitor(edge);
        }
    }
}

impl<T: GcStore> GcStore for Option<T> {
    const SINGLE_SLOT: bool = T::SINGLE_SLOT;

    #[inline]
    fn visit_gc_edges(&self, visitor: &mut (impl FnMut(GcEdge) + ?Sized)) {
        if let Some(value) = self {
            value.visit_gc_edges(visitor);
        }
    }
}

impl<T: GcStore> GcStore for [T] {
    fn visit_gc_edges(&self, visitor: &mut (impl FnMut(GcEdge) + ?Sized)) {
        for value in self {
            value.visit_gc_edges(visitor);
        }
    }
}

impl<T: GcStore + ?Sized> GcStore for &T {
    const SINGLE_SLOT: bool = T::SINGLE_SLOT;

    #[inline]
    fn visit_gc_edges(&self, visitor: &mut (impl FnMut(GcEdge) + ?Sized)) {
        T::visit_gc_edges(*self, visitor);
    }
}

impl<A: GcStore, B: GcStore> GcStore for (A, B) {
    #[inline]
    fn visit_gc_edges(&self, visitor: &mut (impl FnMut(GcEdge) + ?Sized)) {
        self.0.visit_gc_edges(visitor);
        self.1.visit_gc_edges(visitor);
    }
}
