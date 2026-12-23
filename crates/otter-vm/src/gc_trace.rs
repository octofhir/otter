//! Root storage and tracing for values owned by the VM.
//!
//! # Contents
//! - [RootCell] stores collector-writable words behind a shared borrow.
//! - [GcRootVisitor] receives slots for marking and relocation.
//!
//! # Invariants
//! - Root walks run with the mutator stopped. A moving collection must see
//!   the actual storage that dispatch reads after resuming.
//! - Root cells expose values by copy. Their storage stays in place for the
//!   duration of the collector visit.
//!
//! # See also
//! - [crate::runtime_state::RuntimeState::trace_roots].
//! - [otter_gc::heap::RootSlotVisitor].

#![forbid(unsafe_code)]

use crate::native_function::NativeFunction;
use otter_gc::raw::RawGc;

/// Visitor passed by the GC root walker. Receives the **slot
/// pointer** (`*mut RawGc`), not the value, so the scavenger
/// can rewrite the slot in place when an object moves.
pub(crate) type GcRootVisitor<'a> = dyn FnMut(*mut RawGc) + 'a;

/// A single mutable root word owned by an interpreter, arena or call.
#[repr(transparent)]
#[derive(Debug, Clone)]
pub(crate) struct RootCell<T: Copy>(std::cell::Cell<T>);

impl<T: Copy> RootCell<T> {
    pub(crate) const fn new(value: T) -> Self {
        Self(std::cell::Cell::new(value))
    }

    #[inline]
    pub(crate) fn get(&self) -> T {
        self.0.get()
    }

    #[inline]
    pub(crate) fn set(&self, value: T) {
        self.0.set(value);
    }

    pub(crate) fn as_mut_ptr(&self) -> *mut T {
        self.0.as_ptr()
    }
}

impl RootCell<NativeFunction> {
    /// NativeFunction is transparent over the compressed body handle.
    pub(crate) fn trace_native(&self, visitor: &mut GcRootVisitor<'_>) {
        visitor(self.as_mut_ptr().cast());
    }
}

impl<T> RootCell<otter_gc::Gc<T>> {
    pub(crate) fn trace_extra(&self, trace: &mut otter_gc::RootTrace<'_>) {
        trace.handle(&self.0);
    }

    pub(crate) fn get_handle(&self) -> Option<otter_gc::Gc<T>> {
        let handle = self.get();
        (!handle.is_null()).then_some(handle)
    }

    /// Only the Cell supplies writable storage, including when restoring
    /// an initially null compressed handle from a snapshot.
    pub(crate) fn trace_handle(&self, visitor: &mut GcRootVisitor<'_>) {
        visitor(self.as_mut_ptr().cast());
    }
}

impl RootCell<otter_gc::Gc<crate::promise::PurePromiseBody>> {
    pub(crate) fn get_promise(&self) -> crate::JsPromiseHandle {
        crate::JsPromiseHandle::from_pure(crate::promise::PurePromise::from_gc(self.get()))
    }
}

/// A tagged root has a writable home only during relocation.
pub(crate) fn trace_value_cell(
    cell: &std::cell::Cell<crate::Value>,
    trace: &mut otter_gc::RootTrace<'_>,
) {
    use otter_gc::{GcStore, RootTrace};
    match trace {
        RootTrace::Mark(visit) => cell.get().visit_gc_edges(*visit),
        RootTrace::Relocate(pass) => {
            let before = cell.get();
            let mut value = before;
            value.relocate_root(pass);
            if value.to_bits() != before.to_bits() {
                cell.set(value);
            }
        }
    }
}

impl RootCell<crate::Value> {
    pub(crate) fn trace_extra(&self, trace: &mut otter_gc::RootTrace<'_>) {
        trace_value_cell(&self.0, trace);
    }

    pub(crate) fn trace(&self, visitor: &mut GcRootVisitor<'_>) {
        crate::Value::trace_root_cell(&self.0, visitor);
    }
}
