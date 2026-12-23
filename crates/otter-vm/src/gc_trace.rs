//! Root storage and tracing for values owned by the VM.
//!
//! # Contents
//! - [RootCell] stores collector-writable words behind a shared borrow.
//! - [GcTrace] enumerates the outgoing slots of a root owner.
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

use crate::dynamic_import::DynamicImportRegistry;
use crate::error_classes::ErrorClassRegistry;
use crate::microtask::MicrotaskQueue;
use crate::native_function::NativeFunction;
use crate::persistent_roots::PersistentRoots;
use crate::symbol::{JsSymbol, SymbolRegistry, WellKnownSymbols};
use crate::timers::TimerCallbacks;
use otter_gc::raw::RawGc;

/// Visitor passed by the GC root walker. Receives the **slot
/// pointer** (`*mut RawGc`), not the value, so the scavenger
/// can rewrite the slot in place when an object moves.
pub type GcRootVisitor<'a> = dyn FnMut(*mut RawGc) + 'a;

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
            let mut value = cell.get();
            value.relocate_root(pass);
            cell.set(value);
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

/// Walked by the GC during full collection. Implementations
/// emit one slot pointer per outgoing `Gc<…>` reference held
/// by `self`.
///
/// # Implementation contract
///
/// - Must not allocate against the GC heap.
/// - Must not retain `visitor`.
/// - Must visit every `Gc<…>` slot reachable from `self`,
///   transitively for any `Rc<…>` subgraph that holds GC
///   handles (post-migration).
pub trait GcTrace {
    /// Walk every outgoing GC reference owned by `self`.
    fn trace_gc_roots(&self, visitor: &mut GcRootVisitor<'_>);
}

// ---------------------------------------------------------------------------
// Root adapters.

// `UpvalueCell` (global-lexical cells) and context bodies are foreign
// `otter_gc::Gc` types: their outgoing references are walked by the GC's own
// [`otter_gc::Traceable`] dispatch, not by `GcTrace`.

impl GcTrace for MicrotaskQueue {
    /// Trace every queued microtask payload.
    fn trace_gc_roots(&self, visitor: &mut GcRootVisitor<'_>) {
        self.trace_gc_slots(visitor);
    }
}

impl GcTrace for TimerCallbacks {
    /// Trace every registered timer-callback payload so the JS
    /// callback + extra arguments survive any GC that occurs
    /// between scheduling and firing.
    fn trace_gc_roots(&self, visitor: &mut GcRootVisitor<'_>) {
        self.trace_gc_slots(visitor);
    }
}

impl GcTrace for PersistentRoots {
    /// Trace every host-resource persistent root.
    fn trace_gc_roots(&self, visitor: &mut GcRootVisitor<'_>) {
        self.trace_gc_slots(visitor);
    }
}

impl GcTrace for DynamicImportRegistry {
    /// Trace every pending dynamic-import promise so it survives
    /// any GC between scheduling and settlement.
    fn trace_gc_roots(&self, visitor: &mut GcRootVisitor<'_>) {
        self.trace_gc_slots(visitor);
    }
}

impl GcTrace for JsSymbol {
    /// Emit the storage address of the embedded `SymbolHandle` so the
    /// scavenger can rewrite the compressed offset if the body moves.
    fn trace_gc_roots(&self, visitor: &mut GcRootVisitor<'_>) {
        self.trace_value_slots(visitor);
    }
}

impl GcTrace for WellKnownSymbols {
    /// Visit each well-known singleton so its body stays live.
    fn trace_gc_roots(&self, visitor: &mut GcRootVisitor<'_>) {
        for sym in self.entries() {
            sym.trace_gc_roots(visitor);
        }
    }
}

impl GcTrace for SymbolRegistry {
    /// Visit every registered symbol so `Symbol.for(k)` survivors stay
    /// live across collections.
    fn trace_gc_roots(&self, visitor: &mut GcRootVisitor<'_>) {
        self.for_each_entry(|sym| sym.trace_gc_roots(visitor));
    }
}

impl GcTrace for ErrorClassRegistry {
    /// Trace constructor/prototype objects owned by the registry.
    fn trace_gc_roots(&self, visitor: &mut GcRootVisitor<'_>) {
        ErrorClassRegistry::trace_gc_roots(self, visitor);
    }
}
