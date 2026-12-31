//! Descriptor-proof retirement and in-place object integrity changes.
//!
//! # Contents
//! - [`DescriptorChanges`] aggregates single-slot and bulk descriptor changes.
//! - [`IntegrityLevel`] supplies sealed/frozen property flags.
//! - [`apply_integrity_level`] retires proofs before publishing integrity flags.
//!
//! # Invariants
//! - A changed dictionary descriptor set handled here receives one fresh
//!   structural identity. Its watched-slot layout epoch advances once only if
//!   a changed string slot was watched; a saturated epoch remains unprovable.
//! - Equal descriptors preserve identities and watched slots, including when
//!   their data values change. A changed slot stops carrying its retired watch.
//! - Retirement precedes descriptor/value publication and never allocates.
//!   The caller prepares non-extensible immutable state before this owner.
//! - Integrity changes skip Private Names and preserve accessor semantics.
//!   All metadata tables are reserved before entering this noncollecting owner.
//!
//! # See also
//! - `super::ObjectBody::set_slot` uses the same single-slot retirement owner.
//! - `super::watch_dictionary_slot` owns the direct-slot proof premise.
//! - `crate::interp::shapes` prepares immutable shaped integrity transitions.

use super::{ObjectBody, PropertyFlags, SlotMeta, next_shape_id};
use crate::heap_read::{CurrentMutation as _, CurrentPayload as _};

/// Aggregate proof domains invalidated by one descriptor mutation.
#[derive(Clone, Copy, Default)]
pub(super) struct DescriptorChanges {
    changed: bool,
    watched_layout: bool,
}

impl DescriptorChanges {
    pub(super) fn for_slot(previous: SlotMeta, next: SlotMeta) -> Self {
        let mut changes = Self::default();
        changes.note_slot(previous, next.flags, next.is_accessor);
        changes
    }

    fn note_slot(&mut self, previous: SlotMeta, flags: PropertyFlags, is_accessor: bool) {
        let changed = previous.flags != flags || previous.is_accessor != is_accessor;
        self.changed |= changed;
        self.watched_layout |= changed && previous.watched;
    }

    pub(super) fn changed(self) -> bool {
        self.changed
    }

    /// Retire the affected proof domains before the caller publishes any slot.
    pub(super) fn retire(self, body: &mut ObjectBody) {
        if !self.changed {
            return;
        }
        body.invalidate_prototype_proofs();
        if body.is_dictionary() {
            body.edit_exotic(|exotic| exotic.dictionary_shape_id = next_shape_id());
            if self.watched_layout {
                body.advance_dictionary_layout();
            }
        }
    }
}

/// The two ordinary-object integrity levels.
#[derive(Clone, Copy)]
pub(super) enum IntegrityLevel {
    Sealed,
    Frozen,
}

impl IntegrityLevel {
    pub(super) fn flags(self, flags: PropertyFlags, is_accessor: bool) -> PropertyFlags {
        let flags = flags.with_configurable(false);
        match self {
            Self::Frozen if !is_accessor => flags.with_writable(false),
            _ => flags,
        }
    }
}

/// Update materialized descriptors and symbols after retiring their old proof.
pub(super) fn apply_integrity_level(
    obj: super::JsObject,
    heap: &mut otter_gc::GcHeap,
    level: IntegrityLevel,
) {
    // This sequence cannot collect. Check flags first, retire once on the
    // owner, then edit the table through its own exclusive heap borrow.
    let table = heap
        .read_payload(obj, |body| body.symbol_table(heap))
        .filter(|&table| {
            super::symbol_table::read(heap, table, |symbols| {
                !symbols.all_public(|flags, accessor| flags == level.flags(flags, accessor))
            })
        });
    heap.edit_current(
        obj,
        (level, table.is_some()),
        |body, (level, symbols_changed)| {
            let mut changes = DescriptorChanges {
                changed: symbols_changed,
                watched_layout: false,
            };
            let has_slots = body
                .with_slots(|slots| {
                    for slot in slots.iter() {
                        changes.note_slot(
                            slot,
                            level.flags(slot.flags, slot.is_accessor),
                            slot.is_accessor,
                        );
                    }
                    !slots.is_empty()
                })
                .unwrap_or(false);
            changes.retire(body);

            if has_slots {
                body.edit_slots(|table, bytes| {
                    table.update_all(bytes, |slot| {
                        let flags = level.flags(slot.flags, slot.is_accessor);
                        if slot.flags != flags {
                            slot.watched = false;
                            slot.flags = flags;
                        }
                    })
                });
            }
        },
    );
    if let Some(table) = table {
        super::symbol_table::apply_integrity(heap, table, level);
    }
}

#[cfg(test)]
mod tests;
