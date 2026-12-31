//! Shared descriptor restrictions for the indexed part of an Array.
//!
//! # Contents
//! - [IndexedIntegrity] stores extensibility and the common descriptor policy.
//! - [ArrayExoticSlots::highest_blocker] implements descending length checks.
//! - Sealing, freezing and their observational tests.
//!
//! # Invariants
//! - Sealing forbids new properties, so the default applies only to present
//!   indices. A hole still has no descriptor and can be deleted.
//! - Explicit entries preserve non-default attributes. Accessors never gain
//!   a writable bit, and freezing leaves their setters intact.
//! - An array can also satisfy an integrity level through individual descriptor
//!   definitions. A stored policy is a sufficient proof, never a prerequisite.
//!
//! # See also
//! - [super::indexed_snapshot] restores descriptor exceptions.
//! - [super::dense_guard] controls fast indexed access.

#![forbid(unsafe_code)]

use super::{ArrayBody, ArrayExoticSlots, JsArray, PropertyFlags, ensure_exotic, remove_entry};
use crate::heap_read::{CurrentMutation as _, CurrentPayload as _};
use hashbrown::HashMap;
use otter_gc::GcHeap;
use std::ops::Range;

/// Ordered by increasing restriction. A later seal or preventExtensions
/// cannot weaken an earlier freeze. Length writability remains independent.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub(super) enum IndexedIntegrity {
    #[default]
    Extensible,
    NonExtensible,
    Sealed,
    Frozen,
}

impl otter_gc::trace::ImageScalar for IndexedIntegrity {
    fn write_image_scalar(&self, dst: &mut [u8]) {
        dst[0] = *self as u8;
    }
}

impl IndexedIntegrity {
    fn target(frozen: bool) -> Self {
        if frozen { Self::Frozen } else { Self::Sealed }
    }

    pub(super) fn extensible(self) -> bool {
        self == Self::Extensible
    }

    pub(super) fn sealed(self) -> bool {
        self >= Self::Sealed
    }

    fn default_flags(self, accessor: bool) -> PropertyFlags {
        debug_assert!(self.sealed());
        PropertyFlags::new(self != Self::Frozen && !accessor, true, false)
    }

    /// Clamp the two mutable attributes and retain only actual exceptions.
    fn exception(self, flags: PropertyFlags, accessor: bool) -> Option<PropertyFlags> {
        let default = self.default_flags(accessor);
        let flags = PropertyFlags::new(
            default.writable() && flags.writable(),
            flags.enumerable(),
            false,
        );
        (flags != default).then_some(flags)
    }
}

impl ArrayExoticSlots {
    fn is_accessor(&self, key: u32) -> bool {
        self.accessors
            .as_ref()
            .is_some_and(|map| map.contains_key(&key))
    }

    #[inline]
    pub(super) fn can_write(&self, key: u32) -> bool {
        self.integrity != IndexedIntegrity::Frozen
            && !self.is_accessor(key)
            && self
                .property_flags
                .as_ref()
                .and_then(|map| map.get(&key))
                .is_none_or(|flags| flags.writable())
    }

    pub(super) fn present(&self, body: &ArrayBody, heap: &GcHeap, key: u32) -> bool {
        let idx = key as usize;
        self.is_accessor(key)
            || self
                .sparse_elements
                .as_ref()
                .is_some_and(|map| map.contains_key(&idx))
            || body
                .dense_value(heap, idx)
                .is_some_and(|value| !value.is_hole())
    }

    /// The caller proves presence before inheriting the shared policy.
    pub(super) fn index_flags(&self, key: u32) -> Option<PropertyFlags> {
        self.property_flags
            .as_ref()
            .and_then(|map| map.get(&key))
            .copied()
            .or_else(|| {
                self.integrity
                    .sealed()
                    .then(|| self.integrity.default_flags(self.is_accessor(key)))
            })
    }

    pub(super) fn store_index_flags(&mut self, key: u32, mut flags: PropertyFlags) {
        if self.integrity.sealed() {
            let Some(exception) = self.integrity.exception(flags, self.is_accessor(key)) else {
                remove_entry(&mut self.property_flags, key);
                return;
            };
            flags = exception;
        }
        self.property_flags
            .get_or_insert_with(HashMap::new)
            .insert(key, flags);
    }

    /// Only existing exceptions need adjusting. No dense, sparse or accessor
    /// enumeration is needed to seal a default array of any length.
    fn tighten(&mut self, frozen: bool) {
        let next = IndexedIntegrity::target(frozen);
        if self.integrity >= next {
            return;
        }
        self.integrity = next;
        self.length_nonwritable |= frozen;
        if let Some(entries) = &mut self.property_flags {
            entries.retain(|key, flags| {
                let accessor = self
                    .accessors
                    .as_ref()
                    .is_some_and(|map| map.contains_key(key));
                let Some(exception) = next.exception(*flags, accessor) else {
                    return false;
                };
                *flags = exception;
                true
            });
            if entries.is_empty() {
                self.property_flags = None;
            } else if entries.len() < entries.capacity() / 4 {
                entries.shrink_to_fit();
            }
        }
    }

    pub(super) fn highest_blocker(
        &self,
        body: &ArrayBody,
        heap: &GcHeap,
        range: Range<usize>,
    ) -> Option<usize> {
        if !self.integrity.sealed() {
            return self
                .property_flags
                .as_ref()?
                .iter()
                .filter_map(|(&key, flags)| {
                    let idx = key as usize;
                    (!flags.configurable() && range.contains(&idx) && self.present(body, heap, key))
                        .then_some(idx)
                })
                .max();
        }
        // Every present own index is now non-configurable. Skip the dense
        // scan if a higher sparse or accessor key already blocks deletion.
        let rare = self
            .rare_indices()
            .map(|key| key as usize)
            .filter(|idx| range.contains(idx))
            .max();
        let lower = rare.map_or(range.start, |idx| idx + 1);
        let upper = body.dense_len().min(range.end);
        if lower >= upper {
            return rare;
        }
        body.with_dense(heap, |slab| slab?.last_present(lower, upper))
            .or(rare)
    }
}

/// Clamp indexed descriptors and length. The semantic owner also clamps
/// the expando. Only the initial sidecar allocation can collect.
pub(crate) fn set_indexed_integrity_level(
    mut arr: JsArray,
    heap: &mut GcHeap,
    frozen: bool,
) -> Result<(), otter_gc::OutOfMemory> {
    let sidecar = ensure_exotic(&mut arr, heap, &mut |_| {})?;
    heap.edit_current(sidecar, frozen, ArrayExoticSlots::tighten);
    heap.read_payload(arr, ArrayBody::mark_indexed_exotic);
    Ok(())
}

pub(crate) fn test_indexed_integrity_level(arr: JsArray, heap: &GcHeap, frozen: bool) -> bool {
    heap.read_payload(arr, |body| {
        body.with_exotic(heap, |slots| {
            let Some(slots) = slots else { return false };
            if slots.integrity.extensible() || (frozen && !slots.length_nonwritable) {
                return false;
            }
            if slots.integrity >= IndexedIntegrity::target(frozen) {
                return true;
            }
            let check = |index| {
                slots.index_flags(index).is_some_and(|flags| {
                    !flags.configurable()
                        && (!frozen || !flags.writable() || slots.is_accessor(index))
                })
            };
            slots.rare_indices().all(check)
                && body.with_dense(heap, |slab| {
                    slab.is_none_or(|slab| slab.present_indices().all(check))
                })
        })
    })
}
