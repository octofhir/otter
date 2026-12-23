//! Strong root cells owned by the heap.
//!
//! # Contents
//! - [HandleStack] enumerates inline and overflow locals.
//!
//! # Invariants
//! - Marking consumes copies. Only relocation borrows writable cells.
//! - A visitor cannot retain a cell beyond its callback or grow the stack.
//! - Weak handles are resolved separately after the ephemeron fixpoint.
//!
//! # See also
//! - [super::HandleStack] and [crate::scavenger].

#![forbid(unsafe_code)]

use super::{Cell, HandleStack, INLINE, RawGc};

impl HandleStack {
    pub(crate) fn mark(&self, mark: &mut impl FnMut(RawGc)) {
        self.for_each(|cell| mark(cell.get()));
    }

    pub(crate) fn relocate(&self, visit: impl FnMut(&Cell<RawGc>)) {
        self.for_each(visit);
    }

    fn for_each(&self, mut visit: impl FnMut(&Cell<RawGc>)) {
        let count = self.len();
        let stack = &self.0;
        for cell in &stack.words[..count.min(INLINE)] {
            visit(cell);
        }
        if count > INLINE {
            for cell in &stack.overflow.borrow()[..count - INLINE] {
                visit(cell);
            }
        }
    }
}
