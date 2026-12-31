//! Present own dense-slot eligibility and receiver-family classification.
//!
//! # Contents
//! - [ArrayBody::with_indexed_read] follows the traced slab from its pinned owner.
//! - The cached body byte shared by interpreter and native element access.
//! - Sidecar admission for state that leaves indexed slots ordinary, and
//!   conservative rejection of everything that reaches them.
//!
//! # Invariants
//! - A clear exotic bit proves default own data semantics only for a present
//!   slot. It never permits a hole to bypass a prototype lookup.
//! - The shared bit marks copy-on-write storage: reads only test the exotic
//!   bit, while every in-place write requires the whole byte to be zero.
//! - Managed named state never aliases an index, so the expando leaves the
//!   byte zero. A RegExp match
//!   result (`index`, `input`, `groups`) keeps native element access.
//! - Sidecar edits and indexed metadata restore recompute the byte before
//!   control returns to the interpreter or generated code.
//!   Relocation preserves indexed semantics and the published guard byte.
//! - Holey numeric access still requires no sidecar, because its hole result
//!   may use the realm prototype protector to answer `undefined`.
//!
//! # See also
//! - [`super`] owns layout changes and the traced slab handle.
//! - [`crate::jit::JitElementAccess`] owns the typed native guard offsets.

use super::{ArrayBody, ArrayExoticSlots, DenseElementKind, JsArray};
use crate::heap_read::CurrentPayload as _;
use crate::jit::JitElementFamily;

/// Own-guard bit: an indexed slot may lack default own data semantics.
/// Every native element access requires it clear.
pub(crate) const DENSE_OWN_GUARD_EXOTIC: u8 = 1;
/// Own-guard bit: the dense storage is a literal site's shared boilerplate.
/// Native reads ignore it; native writes require the whole byte clear.
pub(crate) const DENSE_OWN_GUARD_SHARED: u8 = 2;

impl ArrayExoticSlots {
    /// Whether every present dense slot still has default own data
    /// semantics: no sparse state, extensible, and no accessor
    /// or descriptor on an index key.
    fn leaves_dense_slots_ordinary(&self) -> bool {
        self.sparse_elements.is_none()
            && self.integrity.extensible()
            && self
                .accessors
                .as_ref()
                .is_none_or(|accessors| accessors.is_empty())
            && self
                .property_flags
                .as_ref()
                .is_none_or(|flags| flags.is_empty())
        // `prototype_override` cannot affect a proved present own element.
        // The managed expando never aliases an index.
    }
}

impl ArrayBody {
    /// Replacing a slab changes only its sharing bit.
    #[inline]
    pub(super) fn guard_for_storage(&self, shared: bool) -> u8 {
        (self.dense_own_guard.get() & DENSE_OWN_GUARD_EXOTIC)
            | (u8::from(shared) * DENSE_OWN_GUARD_SHARED)
    }

    #[inline]
    pub(super) fn mark_indexed_exotic(&self) {
        self.dense_own_guard
            .set(self.dense_own_guard.get() | DENSE_OWN_GUARD_EXOTIC);
    }

    pub(super) fn checked_guard(&self, heap: &otter_gc::GcHeap, shared: bool) -> u8 {
        let exotic = self.with_exotic(heap, |slots| {
            !slots.is_none_or(ArrayExoticSlots::leaves_dense_slots_ordinary)
        });
        u8::from(exotic) * DENSE_OWN_GUARD_EXOTIC + u8::from(shared) * DENSE_OWN_GUARD_SHARED
    }

    pub(crate) fn refresh_dense_own_guard(&self, heap: &otter_gc::GcHeap) {
        self.dense_own_guard
            .set(self.checked_guard(heap, self.shared_slab()));
    }
}

/// The immutable native family this receiver can actually satisfy.
/// Exotic indexed semantics stay generic instead of repeatedly failing a
/// guard that their own feedback selected.
pub(crate) fn element_family(array: JsArray, heap: &otter_gc::GcHeap) -> JitElementFamily {
    heap.read_payload(array, |body| body.element_family(heap))
}

impl ArrayBody {
    /// The slab edge comes directly from this shell under a noncollecting read.
    /// A rejected shell returns None. A missing slab has an empty live prefix.
    #[inline(always)]
    pub(crate) fn with_indexed_read<R>(
        array: JsArray,
        heap: &otter_gc::GcHeap,
        feedback: Option<crate::feedback::InstructionFeedbackRecorder<'_>>,
        visit: impl FnOnce(&super::elements::SlabRead<'_>, bool) -> R,
    ) -> Option<R> {
        use super::elements::SlabRead;
        crate::heap_read::inspect(heap, array, |parent| {
            #[cfg(debug_assertions)]
            debug_assert!(parent.read(|body| body.element_cache_is_current(heap)));
            let ((own, plain, kind), [slab]) =
                crate::heap_read::children(parent, (), |body, ()| {
                    (
                        (
                            body.permits_dense_own(),
                            body.exotic.is_null(),
                            body.dense_kind(),
                        ),
                        [body.slab],
                    )
                });
            if let Some(site) = feedback {
                site.record_element_family(Self::family(kind, own, plain));
            }
            if !own {
                return None;
            }
            Some(match slab {
                Some(pin) => SlabRead::with_pin(pin, |slots| visit(slots, plain)),
                None => visit(&SlabRead::EMPTY, plain),
            })
        })
    }

    /// Named expandos and prototype changes alone cannot shadow an existing
    /// own element. Absence still requires a separate prototype proof.
    #[inline]
    pub(crate) fn permits_dense_own(&self) -> bool {
        self.dense_own_guard.get() & DENSE_OWN_GUARD_EXOTIC == 0
    }

    /// Inspect the shell already pinned by an indexed probe.
    #[inline]
    pub(crate) fn element_family(&self, heap: &otter_gc::GcHeap) -> JitElementFamily {
        self.family_for_access(heap, self.permits_dense_own())
    }

    /// Observe the pre-operation family using the same guard as the access.
    #[inline]
    pub(crate) fn observe_dense_access(
        &self,
        heap: &otter_gc::GcHeap,
        feedback: Option<crate::feedback::InstructionFeedbackRecorder<'_>>,
    ) -> bool {
        let own = self.permits_dense_own();
        if let Some(site) = feedback {
            site.record_element_family(self.family_for_access(heap, own));
        }
        own
    }

    #[inline]
    fn family_for_access(&self, heap: &otter_gc::GcHeap, own: bool) -> JitElementFamily {
        debug_assert_eq!(
            self.dense_own_guard.get(),
            self.checked_guard(heap, self.shared_slab())
        );
        Self::family(self.dense_kind(), own, self.exotic.is_null())
    }

    #[inline]
    fn family(kind: DenseElementKind, own: bool, plain: bool) -> JitElementFamily {
        // Shared storage reads like any present dense prefix; a store at the
        // same site copies it out before writing.
        if !own {
            return JitElementFamily::Generic;
        }
        match kind {
            DenseElementKind::PackedInt32 => JitElementFamily::DenseInt32,
            DenseElementKind::HoleyInt32 if plain => JitElementFamily::DenseHoleyInt32,
            DenseElementKind::PackedDouble => JitElementFamily::DenseFloat64,
            DenseElementKind::Tagged => JitElementFamily::DenseTagged,
            DenseElementKind::HoleyDouble if plain => JitElementFamily::DenseHoleyFloat64,
            DenseElementKind::HoleyInt32 | DenseElementKind::HoleyDouble => {
                JitElementFamily::Generic
            }
            DenseElementKind::Empty => JitElementFamily::Unseen,
        }
    }
}

#[cfg(test)]
mod tests;
