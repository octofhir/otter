//! Strong root cells owned by the heap.
//!
//! # Contents
//! - [StrongRoots] enumerates locals, persistent handles and embedder slots.
//!
//! # Invariants
//! - Marking consumes copies. Only relocation borrows writable cells.
//! - A visitor cannot retain a cell beyond its callback or grow the stack.
//! - Weak handles are resolved separately after the ephemeron fixpoint.
//!
//! # See also
//! - [super::HandleStack] and [crate::scavenger].

#![forbid(unsafe_code)]

use super::{Cell, GlobalHandleTable, HandleStack, INLINE, RawGc};

pub(crate) struct StrongRoots<'a> {
    pub(crate) locals: &'a HandleStack,
    pub(crate) globals: &'a GlobalHandleTable,
    pub(crate) embedder: &'a [Cell<RawGc>],
}

impl StrongRoots<'_> {
    pub(crate) fn mark(&self, mark: &mut impl FnMut(RawGc)) {
        self.for_each(|cell| mark(cell.get()));
    }

    pub(crate) fn relocate(&self, visit: impl FnMut(&Cell<RawGc>)) {
        self.for_each(visit);
    }

    fn for_each(&self, mut visit: impl FnMut(&Cell<RawGc>)) {
        let count = self.locals.len();
        let stack = &self.locals.0;
        for cell in &stack.words[..count.min(INLINE)] {
            visit(cell);
        }
        if count > INLINE {
            for cell in &stack.overflow.borrow()[..count - INLINE] {
                visit(cell);
            }
        }
        if let Some(slots) = self.globals.strong.get() {
            for cell in slots.borrow().values() {
                if !cell.get().is_null() {
                    visit(cell);
                }
            }
        }
        for cell in self.embedder {
            if !cell.get().is_null() {
                visit(cell);
            }
        }
    }
}
