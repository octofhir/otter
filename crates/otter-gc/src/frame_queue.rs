//! Owned input queues for active and detached interpreter frames.
//!
//! # Contents
//! - [FrameRoots] lends a queue to staging code and publishes its storage.
//! - [FrameStack] retains distinct queues in outermost-first order.
//!
//! # Invariants
//! - A publication owns the queue independently of the interpreter stack.
//! - Marking borrows shared data. Only evacuation can borrow it for relocation.
//! - A staging callback must finish before a collection can start.
//! - Nested publications unwind in reverse order, including during a panic.
//!
//! # See also
//! - [crate::GcHeap::with_frame_roots] scopes one publication.

#![forbid(unsafe_code)]

use crate::{GcEdge, RootRelocator};
use std::{cell::RefCell, rc::Rc};

/// Strong edges of a queued interpreter call.
pub trait FrameInputs: 'static {
    /// Report copies of every strong target.
    fn mark(&self, visit: &mut dyn FnMut(GcEdge));
    /// Update those same targets in place during a nursery pause.
    fn relocate(&mut self, pass: &mut RootRelocator<'_>);
}

/// The mutator's unique handle to a queue. Borrows end inside the callback.
#[derive(Default, Debug)]
pub struct FrameRoots<T: FrameInputs>(Rc<RefCell<T>>);

impl<T: FrameInputs> FrameRoots<T> {
    /// Inspect staged data without retaining a borrow.
    #[inline]
    pub fn read<R>(&self, f: impl FnOnce(&T) -> R) -> R {
        f(&self.0.borrow())
    }

    /// Stage or consume inputs without entering the collector.
    #[inline]
    pub fn update<R>(&mut self, f: impl FnOnce(&mut T) -> R) -> R {
        f(&mut self.0.borrow_mut())
    }

    /// Retain the queue for a scoped collection source.
    #[inline]
    pub fn publication(&self) -> FramePublication {
        FramePublication(self.0.clone())
    }
}

/// An owned frame queue for [crate::GcHeap::with_frame_roots].
pub struct FramePublication(Rc<RefCell<dyn FrameInputs>>);

#[derive(Clone, Default)]
pub(crate) struct FrameStack {
    entries: Rc<RefCell<Vec<FramePublication>>>,
}

impl FrameStack {
    #[inline]
    pub(crate) fn scoped<R>(self, queue: FramePublication, f: impl FnOnce() -> R) -> R {
        let mut entries = self.entries.borrow_mut();
        if entries.iter().rev().any(|old| Rc::ptr_eq(&old.0, &queue.0)) {
            drop(entries);
            return f();
        }
        entries.push(queue);
        drop(entries);
        struct Pop(FrameStack);
        impl Drop for Pop {
            fn drop(&mut self) {
                let queue = self.0.entries.borrow_mut().pop();
                drop(queue.expect("active frame queue"));
            }
        }
        let _scope = Pop(self);
        f()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.entries.borrow().is_empty()
    }

    pub(crate) fn mark(&self, visit: &mut dyn FnMut(GcEdge)) {
        for queue in self.entries.borrow().iter() {
            queue.0.borrow().mark(visit);
        }
    }

    pub(crate) fn relocate(&self, pass: &mut RootRelocator<'_>) {
        for queue in self.entries.borrow().iter() {
            queue.0.borrow_mut().relocate(pass);
        }
    }
}
