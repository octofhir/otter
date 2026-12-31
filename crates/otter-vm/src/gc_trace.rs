//! Root storage and tracing for values owned by the VM.
//!
//! # Contents
//! - [HeapRoots] owns fixed, local, persistent and pending roots independently of dispatch.
//!   It traces parked realms, queued jobs, cold records and shared compilation tables
//!   outside a published stack. Native frames, installed code and pending jobs
//!   are traced here regardless of dispatch depth or interpreter address.
//! - [TurnRoots] keeps exceptions, completions, async context and iterator values
//!   alive across re-entry, including while no interpreter address is published.
//! - [caches] traces the active realm and isolate-wide caches.
//! - [FixedRoots] defines the shape and unit-string snapshot order.
//! - [RootCell] stores collector-writable words behind a shared borrow.
//! - [HandlePass] walks typed handles for collection and fixed snapshot roots.
//!
//! # Invariants
//! - Root walks run with the mutator stopped. A moving collection must see
//!   the actual storage that dispatch reads after resuming.
//! - Local publication writes the current handle directly into the root word.
//! - Root cells expose values by copy. Their storage stays in place for the
//!   duration of the collector visit.
//!
//! # See also
//! - [crate::interp::NativeFrames] for the live machine stack.
//! - [otter_gc::heap::PendingRoots].

#![forbid(unsafe_code)]

mod caches;
mod turn;
use crate::native_function::NativeFunction;
pub(crate) use caches::RealmCache;
use otter_gc::raw::LocalTransfer as _;
use otter_gc::{Gc, GcStore, RootTrace, SafeTraceable};
use turn::TurnRoots;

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
#[derive(Default, Clone)]
pub(crate) struct FixedRoots {
    pub(crate) null_shape: Gc<crate::object::ShapeBody>,
    pub(crate) unit_strings: otter_gc::page::RootPage<
        crate::string::gc_body::JsStringBody,
        { crate::string::EMPTY_STRING_INDEX + 1 },
    >,
}

impl FixedRoots {
    pub(crate) fn visit_snapshot(&mut self, pass: &mut impl HandlePass) {
        pass.handle(std::cell::Cell::from_mut(&mut self.null_shape));
        for slot in self.unit_strings.slots_mut() {
            pass.handle(std::cell::Cell::from_mut(slot));
        }
    }
}

/// One isolate's compiler-visible tables and the shape index that resolves
/// cached layout ids. Their identities stay fixed when adopting a different
/// bytecode registry.
pub(crate) struct CompilerRoots {
    /// The adopted bytecode registry owns weak property ICs for every linked chunk.
    pub(crate) code_space: std::sync::Arc<crate::code_space::CodeSpace>,
    pub(crate) installed: crate::jit_registry::InstalledRoots,
    pub(crate) shared: std::sync::Arc<crate::compile_shared::CompileShared>,
    pub(crate) shapes: std::sync::Arc<
        crate::mutator_owned::MutatorCell<crate::object::shape_interner::WeakShapeTables>,
    >,
}

/// Dynamic host roots belong to one live heap. They are never copied into
/// the fixed startup image or shared with an isolate restored from it.
#[derive(Default)]
pub(crate) struct HeapRoots {
    /// Join outstanding readers before dropping any of their inputs.
    pub(crate) jit_compile_queue: crate::jit_compile_queue::OptimizingCompileQueue,
    /// The same token governs table access by dispatch and stop-the-world GC.
    pub(crate) mutator: crate::mutator_owned::MutatorToken,
    /// Absent on standalone heaps and during bootstrap before registry installation.
    pub(crate) compiler: Option<CompilerRoots>,
    /// Contains every inactive realm, including the default realm during a switch.
    pub(crate) parked_realms: Vec<crate::RealmState>,
    /// Native execution and detached Rust frames share this publication point.
    pub(crate) native_frames: crate::interp::NativeFrames,
    pub(crate) cold_frames: crate::cold_frame::ColdFramePool,
    pub(crate) microtasks: crate::MicrotaskQueue,
    pub(crate) number_strings:
        std::cell::OnceCell<Box<crate::string::number_strings::NumberStrings>>,
    /// Weak, generation-checked hint. Only sidecars own stack records.
    pub(crate) last_error_stack: Option<crate::object::ErrorStackHandle>,
    pub(crate) fixed: FixedRoots,
    pub(crate) turn: TurnRoots,
    pub(crate) cached: caches::CachedRoots,
    pub(crate) locals: Option<otter_gc::RootPublication>,
    pub(crate) persistent: crate::persistent_roots::PersistentRoots,
    pub(crate) pending: Vec<otter_gc::root_arena::RootArena<crate::Value>>,
}

impl HeapRoots {
    #[inline]
    pub(crate) fn code_space(&self) -> &std::sync::Arc<crate::code_space::CodeSpace> {
        &self
            .compiler
            .as_ref()
            .expect("installed code space")
            .code_space
    }

    fn trace_dynamic(&self, trace: &mut RootTrace<'_>) {
        if let Some(CompilerRoots {
            shared, installed, ..
        }) = &self.compiler
        {
            self.native_frames.trace(installed, trace);
            installed.trace_roots(trace);
            shared.trace_lexicals(&self.mutator, trace);
            shared.literal_cells.get(&self.mutator).trace_roots(
                trace.root_set(),
                &self.mutator,
                trace,
            );
        }
        self.jit_compile_queue.trace_roots(trace);
        for realm in &self.parked_realms {
            realm.trace_roots(trace);
        }
        self.cold_frames.trace_roots(trace);
        self.microtasks.trace_roots(trace);
        if let Some(table) = self.number_strings.get() {
            for value in table.strings() {
                value.trace_extra(trace);
            }
        }
    }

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
    fn prepare_collection(&self, heap: &otter_gc::GcHeap) {
        if let Some(CompilerRoots { shared, .. }) = &self.compiler {
            shared
                .literal_cells
                .get(&self.mutator)
                .prepare_collection(&self.mutator, heap);
        }
    }

    fn process_weak(
        &self,
        resolve: &mut dyn FnMut(otter_gc::raw::RawGc) -> Option<otter_gc::raw::RawGc>,
    ) {
        if let Some(compiler) = &self.compiler {
            compiler.installed.process_weak(resolve);
        }
        self.jit_compile_queue.process_weak(resolve);
    }

    fn sweep_weak(&self, heap: &otter_gc::GcHeap) {
        self.cached.property_cache.sweep_dead_holders(heap);
        if let Some(CompilerRoots {
            shared, code_space, ..
        }) = &self.compiler
        {
            shared.constructor_families.sweep_dead(heap);
            code_space.sweep_property_ics(heap);
        }
    }

    fn mark(&self, visit: &mut dyn FnMut(otter_gc::GcEdge)) {
        if let Some(CompilerRoots { shared, shapes, .. }) = &self.compiler {
            shared.mark_pinned(&self.mutator, visit);
            let ids = self.cached.object_layout_cache.shape_ids();
            shapes.borrow().mark_layouts(ids, visit);
        }
        self.trace_dynamic(&mut RootTrace::Mark(visit));
        self.cached.mark(visit);
        self.fixed.null_shape.mark(visit);
        self.fixed.unit_strings.mark(visit);
        if let Some(locals) = &self.locals {
            locals.mark(visit);
        }
        for value in self.turn.values() {
            value.mark(visit);
        }
        self.persistent.mark(visit);
        for table in &self.pending {
            table.mark(visit);
        }
    }

    fn relocate(&mut self, pass: &mut otter_gc::RootRelocator<'_>) {
        self.trace_dynamic(&mut RootTrace::Relocate(pass.reborrow()));
        self.cached.relocate(pass);
        self.fixed.null_shape.relocate_root(pass);
        // Unit strings are allocated directly in old space or restored from
        // an old-space image. No entry can point into the nursery.
        if let Some(locals) = &mut self.locals {
            locals.relocate(pass);
        }
        self.turn.relocate(pass);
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

impl<T: SafeTraceable> RootCell<Gc<T>> {
    /// Populate a root during a noncollecting publication step. The owner
    /// must join the root walk before the next safepoint.
    pub(crate) fn from_local(heap: &otter_gc::GcHeap, source: &otter_gc::Local<'_, T>) -> Self {
        let mut slot = Self::new(Gc::null());
        source.store_into(heap, slot.0.get_mut());
        slot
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

impl RootCell<otter_gc::Gc<crate::promise::PromiseBody>> {
    pub(crate) fn get_promise(&self) -> crate::JsPromiseHandle {
        crate::JsPromiseHandle::from_gc(self.get())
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
