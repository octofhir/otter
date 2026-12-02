//! Compact insertion-ordered tables while retaining live iterator positions.
//!
//! # Contents
//! - Reservation policy, compaction, and insertion-order cursor lookup.
//! - A table that has compacted stores the original insertion numbers of
//!   its retained prefix in trailing, untraced words after its entries.
//!
//! # Invariants
//! - A cursor names the next insertion number, independent of bucket or slot.
//! - The appended tail has consecutive numbers. A never-compacted table
//!   needs no position array and resolves every cursor in constant time.
//! - Compaction preserves live order, rebuilds buckets, and never reenters JS.
//!
//! # See also
//! - [`super::OrderedTableBody`] owns the record layout and the GC visitor.

use super::{OrderedTableBody, TableEntry};

/// The capacity and optional position storage required by a replacement table.
pub(in crate::collections) struct Reservation {
    pub(in crate::collections) capacity: usize,
    pub(in crate::collections) positions: bool,
}

/// A missing reservation means the pending insert fits the current table,
/// possibly after an in-place compaction.
pub(in crate::collections) fn reservation_for<E: TableEntry>(
    heap: &mut otter_gc::GcHeap,
    table: super::TableHandle<E>,
    target_len: usize,
) -> Option<Reservation> {
    if table.is_null() {
        return Some(Reservation {
            capacity: target_len.max(4),
            positions: false,
        });
    }
    heap.with_payload(table, |table| {
        if target_len <= table.capacity() {
            return None;
        }
        table.reserve_more(target_len - table.len())
    })
}

impl<E: TableEntry> OrderedTableBody<E> {
    fn next_position(&self) -> usize {
        self.tail_start + (self.len() - self.prefix as usize)
    }

    fn positions_ptr(&self) -> *mut usize {
        debug_assert!(self.has_positions);
        // SAFETY: position storage, when requested, starts after the full
        // capacity of word-aligned Map/Set entries and holds capacity words.
        unsafe { self.entries_ptr().add(self.capacity()).cast() }
    }

    fn positions(&self) -> &[usize] {
        if self.prefix == 0 {
            return &[];
        }
        // SAFETY: compaction initialized each of these prefix positions.
        unsafe { std::slice::from_raw_parts(self.positions_ptr(), self.prefix as usize) }
    }

    fn position(&self, index: usize) -> usize {
        if index < self.prefix as usize {
            self.positions()[index]
        } else {
            self.tail_start + (index - self.prefix as usize)
        }
    }

    pub(in crate::collections) fn next_live(&self, cursor: &mut usize) -> Option<&E> {
        let start = if *cursor < self.tail_start {
            self.positions()
                .partition_point(|position| *position < *cursor)
        } else {
            self.prefix as usize + (*cursor - self.tail_start)
        };
        for (i, entry) in self.entries().get(start..)?.iter().enumerate() {
            if entry.live_entry() {
                *cursor = self.position(start + i) + 1;
                return Some(entry);
            }
        }
        None
    }

    /// Called only on a full table before inserting more entries.
    fn reserve_more(&mut self, extra: usize) -> Option<Reservation> {
        let needed = self.live as usize + extra;
        let capacity = self.capacity();
        let compact = needed <= capacity - capacity / 4 && self.live < self.len;
        if compact && self.has_positions {
            self.compact();
            return None;
        }
        Some(Reservation {
            capacity: if compact {
                capacity
            } else {
                (capacity * 2).max(needed)
            },
            positions: self.has_positions || self.live < self.len,
        })
    }

    fn compact(&mut self) {
        let next_position = self.next_position();
        let mut dest = 0;
        for index in 0..self.len() {
            if !self.entries()[index].live_entry() {
                continue;
            }
            let position = self.position(index);
            if dest != index {
                self.entries_mut()[dest] = self.entries()[index].clone();
            }
            // SAFETY: the position belongs to a retained slot. The output
            // index never overtakes a source entry or an unread position.
            unsafe { self.positions_ptr().add(dest).write(position) };
            dest += 1;
        }
        self.len = self.live;
        self.prefix = self.live;
        self.tail_start = next_position;
        self.stale = 1;
        self.refresh_chains();
    }

    pub(in crate::collections) fn copy_live(&mut self, source: &Self) {
        for (i, entry) in source.entries().iter().enumerate() {
            if entry.live_entry() {
                let dest = self.push(entry.clone());
                if self.has_positions {
                    // SAFETY: the new table has a position slot for every entry.
                    unsafe { self.positions_ptr().add(dest).write(source.position(i)) };
                }
            }
        }
        if self.has_positions {
            self.tail_start = source.next_position();
            self.prefix = self.len;
        } else {
            debug_assert_eq!(source.len, source.live);
            self.tail_start = source.tail_start;
        }
    }

    pub(in crate::collections) fn clear_entries(&mut self) {
        self.tail_start = self.next_position();
        self.len = 0;
        self.live = 0;
        self.prefix = 0;
        self.stale = 0;
        self.init_buckets();
    }
}
