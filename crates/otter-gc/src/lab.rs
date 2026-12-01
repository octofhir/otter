//! Linear allocation buffers for the mutator's young and old cells.
//!
//! Ordinary young allocation carves cells from a `[top, limit)` window the
//! heap holds directly, so the common case is one add, one compare and one
//! store — no page walk, no heap-cap arithmetic, no stress or major-GC test.
//! Those policies run once per window, when the slow path refills it.
//! Generated code bumps the same two words through
//! [`crate::MachineAllocationWindow::lab`], so compiled and runtime
//! allocation share one cursor.
//!
//! # Contents
//!
//! - [`LinearAllocationArea`] keeps adjacent absolute bounds and the mark
//!   bits of cells born from this window. Empty bounds miss every bump.
//!
//! # Invariants
//!
//! - GC stress and bootstrap tenuring retire both windows. Marking starts
//!   and finishes across pauses that retire both windows. Each old window
//!   therefore has the same birth color for all its allocations. Young
//!   windows never supply mark bits.
//! - A young window owns a from-space tail and an old window owns a
//!   reserved extent of one old page. The heap synchronizes their filled
//!   prefixes before page walks.
//! - With a heap cap configured, the whole window is charged to the cap
//!   when it is taken and the unused tail is refunded when it is retired,
//!   so a bump never has to account.
//! - The cage base is 4 GiB-aligned, so the low 32 bits of `top` are the
//!   cell's cage offset.
//!
//! # See also
//!
//! - [`crate::heap::GcHeap`] — refill, retire and publication.

/// Mutator bump window `[top, limit)` in absolute addresses.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LinearAllocationArea {
    /// Address of the next free byte.
    pub top: usize,
    /// One past the last byte the window may hand out.
    pub limit: usize,
    /// Color bits to merge into the complete header before its first store.
    birth_mask: u64,
}

impl LinearAllocationArea {
    /// The window that serves no allocation.
    pub const EMPTY: Self = Self::new(0, 0);

    /// Window for young cells or for old cells outside a mark phase.
    #[must_use]
    pub const fn new(top: usize, limit: usize) -> Self {
        Self {
            top,
            limit,
            birth_mask: 0,
        }
    }

    /// Old window whose cells all belong to this mutator marking phase.
    #[doc(hidden)]
    #[must_use]
    pub const fn for_old(top: usize, limit: usize, marking: bool) -> Self {
        let mut buffer = Self::new(top, limit);
        if marking {
            buffer.birth_mask = (crate::header::MarkColor::Black as u64)
                << (8 * crate::header::HEADER_FLAGS_BYTE_OFFSET);
        }
        buffer
    }

    /// Whether this old window was reserved during an active mark phase.
    pub(crate) const fn marks_births(self) -> bool {
        self.birth_mask != 0
    }

    /// Carve `size` bytes, returning the cell address.
    #[inline(always)]
    pub fn bump(&mut self, size: usize) -> Option<usize> {
        let top = self.top;
        let next = top.wrapping_add(size);
        if next > self.limit {
            return None;
        }
        self.top = next;
        Some(top)
    }

    /// Bytes the window can still hand out.
    #[must_use]
    pub const fn remaining(&self) -> usize {
        self.limit - self.top
    }
}

/// Byte offset of [`LinearAllocationArea::top`], for generated code.
pub const LAB_TOP_OFFSET: u32 = std::mem::offset_of!(LinearAllocationArea, top) as u32;
/// Byte offset of [`LinearAllocationArea::limit`], for generated code.
pub const LAB_LIMIT_OFFSET: u32 = std::mem::offset_of!(LinearAllocationArea, limit) as u32;
/// Byte offset of the header-sized mark mask, for generated code.
pub const LAB_BIRTH_MASK_OFFSET: u32 =
    std::mem::offset_of!(LinearAllocationArea, birth_mask) as u32;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_window_misses_every_bump() {
        let mut lab = LinearAllocationArea::EMPTY;
        assert_eq!(lab.bump(8), None);
        assert_eq!(lab, LinearAllocationArea::EMPTY);
    }

    #[test]
    fn bump_stops_at_limit() {
        let mut lab = LinearAllocationArea::new(0x1000, 0x1020);
        assert_eq!(lab.bump(16), Some(0x1000));
        assert_eq!(lab.bump(16), Some(0x1010));
        assert_eq!(lab.bump(8), None);
        assert_eq!(lab.remaining(), 0);
    }

    #[test]
    fn generated_code_offsets_are_frozen() {
        assert_eq!(LAB_TOP_OFFSET, 0);
        assert_eq!(LAB_LIMIT_OFFSET, 8);
        assert_eq!(LAB_BIRTH_MASK_OFFSET, 16);
    }
}
