//! Root storage and tracing for values owned by the VM.
//!
//! # Contents
//! - [HeapRoots] owns fixed, local, persistent and pending roots independently of dispatch.
//! - [FixedRoots] defines the shape and unit-string snapshot order.
//! - [RootCell] stores collector-writable words behind a shared borrow.
//! - [HandlePass] walks typed handles for collection and fixed snapshot roots.
//!
//! # Invariants
//! - Root walks run with the mutator stopped. A moving collection must see
//!   the actual storage that dispatch reads after resuming.
//! - Root cells expose values by copy. Their storage stays in place for the
//!   duration of the collector visit.
//!
//! # See also
//! - [crate::runtime_state::RuntimeState::trace_roots].
//! - [otter_gc::heap::PendingRoots].

#![forbid(unsafe_code)]

use crate::native_function::NativeFunction;
use otter_gc::{Gc, GcStore, RootTrace, SafeTraceable};

/// Fixed snapshot positions include empty handles. A collector visits only
/// populated positions. Implementations can only replace a handle with one
/// of the same body type.
pub(crate) trait HandlePass {
    const INCLUDE_EMPTY: bool;
    fn handle<T: SafeTraceable>(&mut self, cell: &std::cell::Cell<Gc<T>>);
}

impl HandlePass for RootTrace<'_> {
    const INCLUDE_EMPTY: bool = false;
    fn handle<T: SafeTraceable>(&mut self, cell: &std::cell::Cell<Gc<T>>) {
        RootTrace::handle(self, cell);
    }
}

/// Heap-only roots. Snapshots visit both fields even for an empty shell.
#[derive(Default, Clone, Copy)]
pub(crate) struct FixedRoots {
    pub(crate) null_shape: Gc<crate::object::ShapeBody>,
    pub(crate) unit_strings: Gc<crate::value_slab::ValueSlabBody>,
}

impl FixedRoots {
    pub(crate) fn visit_snapshot(&mut self, pass: &mut impl HandlePass) {
        pass.handle(std::cell::Cell::from_mut(&mut self.null_shape));
        pass.handle(std::cell::Cell::from_mut(&mut self.unit_strings));
    }
}

/// Dynamic host roots belong to one live heap. They are never copied into
/// the fixed startup image or shared with an isolate restored from it.
#[derive(Default)]
pub(crate) struct HeapRoots {
    pub(crate) fixed: FixedRoots,
    pub(crate) locals: Option<otter_gc::RootPublication>,
    pub(crate) persistent: crate::persistent_roots::PersistentRoots,
    pub(crate) pending: Vec<otter_gc::root_arena::RootArena<crate::Value>>,
}

impl HeapRoots {
    pub(crate) fn of(heap: &otter_gc::GcHeap) -> &Self {
        heap.isolate_roots::<Self>()
            .expect("initialized VM heap roots")
    }
}

impl otter_gc::RootStorage for crate::Value {
    fn mark(&self, visit: &mut dyn FnMut(otter_gc::GcEdge)) {
        self.visit_gc_edges(visit);
    }

    fn relocate(&mut self, pass: &mut otter_gc::RootRelocator<'_>) {
        self.relocate_root(pass);
    }
}

impl otter_gc::RootStorage for HeapRoots {
    fn mark(&self, visit: &mut dyn FnMut(otter_gc::GcEdge)) {
        self.fixed.null_shape.mark(visit);
        self.fixed.unit_strings.mark(visit);
        if let Some(locals) = &self.locals {
            locals.mark(visit);
        }
        self.persistent.mark(visit);
        for table in &self.pending {
            table.mark(visit);
        }
    }

    fn relocate(&mut self, pass: &mut otter_gc::RootRelocator<'_>) {
        self.fixed.null_shape.relocate_root(pass);
        self.fixed.unit_strings.relocate_root(pass);
        if let Some(locals) = &mut self.locals {
            locals.relocate(pass);
        }
        self.persistent.relocate(pass);
        for table in &mut self.pending {
            table.relocate(pass);
        }
    }
}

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
    pub(crate) fn trace_native(&self, visitor: &mut impl HandlePass) {
        let before = self.get().handle();
        let handle = std::cell::Cell::new(before);
        visitor.handle(&handle);
        if before.offset() != handle.get().offset() {
            self.set(NativeFunction::from_gc(handle.get()));
        }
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

    pub(crate) fn trace_handle(&self, visitor: &mut impl HandlePass)
    where
        T: SafeTraceable,
    {
        visitor.handle(&self.0);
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
    pub(crate) fn trace_pending(&self, visitor: &mut otter_gc::BodyTracer<'_>) {
        crate::Value::trace_body_cell(&self.0, visitor);
    }

    pub(crate) fn trace_extra(&self, trace: &mut otter_gc::RootTrace<'_>) {
        trace_value_cell(&self.0, trace);
    }
}
