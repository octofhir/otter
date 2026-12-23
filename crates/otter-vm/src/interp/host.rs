//! Host-facing configuration and diagnostics surface.
//!
//! # Contents
//! Timer scheduler and dynamic-import loader wiring, console sink,
//! microtask queue accessors, logical/native stack-depth limits,
//! machine-visible generated-call accounting, eval hook, tracer, CPU profiler,
//! IC/shape/heap snapshots, interrupt handle, and `global_this`/`set_global`,
//! plus rooted host-construction scopes.
//!
//! # Invariants
//! - Interpreter services belong to the isolate. A local execution supplies
//!   its guarded stack bounds only while the current entry runs on that stack.
//! - Generated code enforces recursion and native-stack limits through
//!   immutable bounds captured by its outer compiled entry; only host-side
//!   synchronous re-entry mutates `sync_reentry_depth`.
//! - Generated-call depth is derived from canonical native activations. Cold
//!   deoptimization records a temporary materialization transfer so the same
//!   activation is never counted twice.
//! - Live-frame diagnostics belong to [`NativeCtx`](crate::NativeCtx), whose
//!   [`RuntimeTurn`](crate::runtime_cx::RuntimeTurn) carries the explicit
//!   activation-stack borrow.
//! - Snapshot root-slot walks stay VM-private; embedders receive owned snapshot
//!   artifacts rather than raw collector slots.
//!
//! # See also
//! - [`crate::runtime_cx`] — explicit runtime-turn and native binding context.
#![allow(unused_imports)]
use crate::*;

const JIT_NATIVE_STACK_BYTES_LIMIT: usize = 512 * 1024;
/// Native stack kept below the compiled-entry limit for the Rust frames that
/// run between two trampoline checks (host calls, re-entry, unwinding).
const NATIVE_STACK_RESERVE_BYTES: usize = 1024 * 1024;

/// Lowest address of the current thread's stack.
#[cfg(target_os = "macos")]
fn thread_stack_floor() -> Option<usize> {
    // SAFETY: both calls read the calling thread's own descriptor.
    unsafe {
        let thread = libc::pthread_self();
        (libc::pthread_get_stackaddr_np(thread) as usize)
            .checked_sub(libc::pthread_get_stacksize_np(thread))
    }
}

/// Lowest address of the current thread's stack.
#[cfg(target_os = "linux")]
fn thread_stack_floor() -> Option<usize> {
    // SAFETY: the attribute object is initialized by `pthread_getattr_np`
    // before it is read and destroyed exactly once.
    unsafe {
        let mut attr = std::mem::MaybeUninit::<libc::pthread_attr_t>::uninit();
        if libc::pthread_getattr_np(libc::pthread_self(), attr.as_mut_ptr()) != 0 {
            return None;
        }
        let mut address = std::ptr::null_mut();
        let mut size = 0;
        let found = libc::pthread_attr_getstack(attr.as_ptr(), &mut address, &mut size) == 0;
        libc::pthread_attr_destroy(attr.as_mut_ptr());
        found.then_some(address as usize)
    }
}

/// Lowest address of the current thread's stack.
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn thread_stack_floor() -> Option<usize> {
    None
}

struct CaptureRoots(Vec<otter_gc::ImageOffset>);

impl crate::gc_trace::HandlePass for CaptureRoots {
    const INCLUDE_EMPTY: bool = true;

    fn handle<T: otter_gc::SafeTraceable>(&mut self, cell: &std::cell::Cell<otter_gc::Gc<T>>) {
        self.0.push(cell.get().raw().into());
    }
}

impl Interpreter {
    /// Run host/runtime construction work while the complete interpreter root
    /// set is registered with its heap.
    ///
    /// Runtime builders install classes, extensions, and globals after
    /// [`Interpreter::new`] but before the dispatch loop installs its normal
    /// root provider. Any allocation in that interval may collect, so the
    /// interpreter must remain stationary and visible for the entire setup
    /// closure. Keeping the registration internal to this closure makes that
    /// address-stability contract enforceable by the mutable borrow.
    pub fn with_runtime_roots<R>(&mut self, build: impl FnOnce(&mut Self) -> R) -> R {
        // SAFETY: the synchronous builder uses this interpreter's own
        // stationary heap. The callback cannot retain the registration.
        unsafe { otter_gc::GcHeap::with_owner_roots(self, |vm| &mut vm.gc_heap, build) }
    }

    /// Keep this call's operands and frame roots published until the
    /// operation returns or unwinds. Existing owner roots stay visible.
    #[inline]
    pub(crate) fn with_call_roots<S: otter_gc::ExtraRootSource, R>(
        &mut self,
        source: &S,
        body: impl FnOnce(&mut Self) -> R,
    ) -> R {
        otter_gc::GcHeap::with_extra_roots(self, |vm| &mut vm.gc_heap, source, body)
    }

    /// Install the host-side timer scheduler. Called by the
    /// runtime layer at construction time so the JS-visible
    /// `setTimeout` / `setInterval` natives can route through the
    /// event-loop scheduler.
    pub fn set_timer_scheduler(&mut self, scheduler: timers::TimerSchedulerHandle) {
        self.timer_scheduler = Some(scheduler);
    }

    /// Clone the installed timer scheduler, if any. Native-function
    /// implementations of `setTimeout` / `clearTimeout` use this to
    /// schedule and cancel without holding `&mut self` over the
    /// host-side call.
    #[must_use]
    pub fn timer_scheduler(&self) -> Option<timers::TimerSchedulerHandle> {
        self.timer_scheduler.clone()
    }

    /// Install the host completion sink backing async native methods.
    /// Called by the runtime layer at construction time, exactly like
    /// [`Self::set_timer_scheduler`].
    pub fn set_host_completion_sink(
        &mut self,
        sink: std::sync::Arc<dyn crate::host_completion::HostCompletionSink>,
    ) {
        self.host_completion_sink = Some(sink);
    }

    /// Clone the installed host completion sink, if any. The
    /// marshalling layer's pending-promise builders route async
    /// results through it.
    #[must_use]
    pub fn host_completion_sink(
        &self,
    ) -> Option<std::sync::Arc<dyn crate::host_completion::HostCompletionSink>> {
        self.host_completion_sink.clone()
    }

    /// Install a Rust-side Promise rejection observer for this isolate.
    pub fn set_promise_rejection_hook(
        &mut self,
        hook: crate::promise_rejection::PromiseRejectionHookHandle,
    ) {
        self.promise_rejection_hook = Some(hook);
    }

    /// Clone the installed Promise rejection observer, if any.
    #[must_use]
    pub fn promise_rejection_hook(
        &self,
    ) -> Option<crate::promise_rejection::PromiseRejectionHookHandle> {
        self.promise_rejection_hook.clone()
    }

    /// Read-only view of the timer-callback registry.
    #[must_use]
    pub fn timer_callbacks(&self) -> &timers::TimerCallbacks {
        &self.timer_callbacks
    }

    /// Cancel one host deadline and forget its callback.
    ///
    /// The callback is removed first so a late host fire cannot re-enter it.
    /// Returns `true` when either side still knew the token.
    #[doc(hidden)]
    pub fn cancel_timer(&mut self, token: u64) -> bool {
        let removed = self.timer_callbacks.remove(token);
        let host_cancelled = self
            .timer_scheduler()
            .is_some_and(|scheduler| scheduler.cancel(token));
        removed || host_cancelled
    }

    /// Cancel and forget every timer owned by a disposed realm.
    #[doc(hidden)]
    pub fn cancel_timers_for_realm(&mut self, realm_id: u32) -> usize {
        let scheduler = self.timer_scheduler();
        let tokens = self.timer_callbacks.remove_realm(realm_id);
        if let Some(scheduler) = scheduler {
            for token in &tokens {
                let _ = scheduler.cancel(*token);
            }
        }
        tokens.len()
    }

    /// Cancel and forget every timer callback owned by this interpreter.
    ///
    /// Callback entries are drained before their host deadlines are cancelled,
    /// making late fires harmless during process or isolate teardown. Returns
    /// the number of callbacks detached from the interpreter.
    #[doc(hidden)]
    pub fn cancel_all_timers(&mut self) -> usize {
        let scheduler = self.timer_scheduler();
        let mut cancelled = 0usize;
        for token in self.timer_callbacks.drain_tokens() {
            cancelled += 1;
            if let Some(scheduler) = &scheduler {
                let _ = scheduler.cancel(token);
            }
        }
        cancelled
    }

    /// Insert a generic persistent root and return its id.
    pub fn persistent_root_insert(&mut self, value: Value) -> persistent_roots::PersistentRootId {
        self.gc_heap
            .isolate_roots_mut::<crate::gc_trace::HeapRoots>()
            .persistent
            .insert(value)
    }

    /// Read a generic persistent root.
    #[must_use]
    pub fn persistent_root_get(&self, id: persistent_roots::PersistentRootId) -> Option<Value> {
        self.persistent_roots().get(id, &self.gc_heap)
    }

    /// Insert a collector-managed weak cell into the persistent root table.
    pub(crate) fn persistent_root_insert_weak(
        &mut self,
        weak_ref: crate::JsWeakRef,
    ) -> persistent_roots::PersistentRootId {
        self.gc_heap
            .isolate_roots_mut::<crate::gc_trace::HeapRoots>()
            .persistent
            .insert_weak(weak_ref)
    }

    /// Remove a generic persistent root.
    pub fn persistent_root_remove(
        &mut self,
        id: persistent_roots::PersistentRootId,
    ) -> Option<Value> {
        self.gc_heap
            .isolate_roots_mut::<crate::gc_trace::HeapRoots>()
            .persistent
            .remove(id)?
            .resolve(&self.gc_heap)
    }

    /// The heap retains host roots even outside an active interpreter turn.
    #[must_use]
    pub(crate) fn persistent_roots(&self) -> &persistent_roots::PersistentRoots {
        &crate::gc_trace::HeapRoots::of(&self.gc_heap).persistent
    }

    /// Install the host-side dynamic-import scheduler.
    pub fn set_dynamic_import_loader(&mut self, loader: dynamic_import::DynamicImportLoaderHandle) {
        self.dynamic_import_loader = Some(loader);
    }

    /// Clone the installed dynamic-import scheduler, if any.
    #[must_use]
    pub fn dynamic_import_loader(&self) -> Option<dynamic_import::DynamicImportLoaderHandle> {
        self.dynamic_import_loader.clone()
    }

    /// Read-only view of the dynamic-import registry.
    #[must_use]
    pub fn dynamic_import_registry(&self) -> &dynamic_import::DynamicImportRegistry {
        &self.dynamic_import_registry
    }

    /// Mutable handle to the dynamic-import registry.
    pub fn dynamic_import_registry_mut(&mut self) -> &mut dynamic_import::DynamicImportRegistry {
        &mut self.dynamic_import_registry
    }

    /// Scalar realm identity for a pending dynamic-import token.
    #[doc(hidden)]
    #[must_use]
    pub fn dynamic_import_realm_id(&self, token: u64) -> Option<u32> {
        self.dynamic_import_registry.realm_id(token)
    }

    /// Origin execution context of one pending dynamic import, cloned.
    #[must_use]
    pub fn dynamic_import_context(&self, token: u64) -> Option<ExecutionContext> {
        self.dynamic_import_registry.context(token)
    }

    /// Remove one pending dynamic-import registry entry without settling it.
    /// Hosts use this only when process exit or a fatal infrastructure error
    /// makes JavaScript delivery impossible; taking the entry releases the
    /// registry's GC root deterministically.
    #[doc(hidden)]
    pub fn cancel_dynamic_import(&mut self, token: u64) -> bool {
        self.dynamic_import_registry.take(token).is_some()
    }

    /// Forget pending dynamic imports owned by a disposed realm.
    #[doc(hidden)]
    pub fn remove_dynamic_imports_for_realm(&mut self, realm_id: u32) -> usize {
        self.dynamic_import_registry.remove_realm(realm_id)
    }
}

impl Interpreter {
    /// Install one host service natives read by type. See
    /// [`crate::host_services::HostServices`].
    pub fn insert_host_service<T: std::any::Any + Send + Sync>(&mut self, service: T) {
        self.host_services.insert(service);
    }

    /// Declare that the host's run services give a bootstrap host object
    /// whose payload is a `T` a fresh payload after a restore. A snapshot
    /// refuses a host object whose payload type is not declared.
    pub fn declare_restorable_host_data<T: std::any::Any>(&mut self) {
        self.host_services.declare_restorable_host_data::<T>();
    }

    /// Replace the sink used by `console.*` methods.
    pub fn set_console_sink(&mut self, sink: console::ConsoleSinkHandle) {
        self.console_sink = sink;
    }

    /// Clone the sink used by `console.*` methods.
    #[must_use]
    pub fn console_sink(&self) -> console::ConsoleSinkHandle {
        self.console_sink.clone()
    }
}

impl Interpreter {
    /// Mutable handle to the isolate-local microtask queue.
    /// Host-side async callbacks must re-enter the isolate before
    /// enqueueing GC-bearing [`Microtask`] values.
    pub fn microtasks_mut(&mut self) -> &mut MicrotaskQueue {
        &mut self.microtasks
    }

    /// Read-only view of the microtask queue.
    #[must_use]
    pub fn microtasks(&self) -> &MicrotaskQueue {
        &self.microtasks
    }

    /// Override the stack-depth limit. `0` is treated as the
    /// configured default (foundation slice rejects an explicit
    /// `0` limit at the `RuntimeBuilder` boundary, so this
    /// fall-through is defensive).
    pub fn set_max_stack_depth(&mut self, depth: u32) {
        self.max_stack_depth = if depth == 0 {
            DEFAULT_MAX_STACK_DEPTH
        } else {
            depth
        };
    }

    pub(crate) fn enter_sync_reentry(&mut self) -> Result<(), VmError> {
        let limit = self.jit_sync_reentry_limit();
        if self.sync_reentry_depth >= limit {
            return Err(VmError::StackOverflow { limit });
        }
        self.sync_reentry_depth += 1;
        Ok(())
    }

    pub(crate) fn leave_sync_reentry(&mut self) {
        debug_assert!(self.sync_reentry_depth > 0);
        self.sync_reentry_depth = self.sync_reentry_depth.saturating_sub(1);
    }

    /// Address of the active realm's rooted `globalThis` compressed offset.
    ///
    /// `JsObject` is a transparent four-byte `Gc<ObjectBody>`. The collector
    /// and realm-switch machinery both rewrite this exact interpreter field,
    /// so generated sloppy-call linkage always reads the current rooted handle
    /// immediately before publishing the callee frame.
    pub fn jit_global_this_offset_addr(&self) -> *const u32 {
        const _: [(); std::mem::size_of::<u32>()] = [(); std::mem::size_of::<crate::JsObject>()];
        const _: [(); std::mem::align_of::<u32>()] = [(); std::mem::align_of::<crate::JsObject>()];
        self.global_this.as_mut_ptr().cast()
    }

    /// Address of the global declarative record's monotonic name-set epoch.
    ///
    /// Generated object-record global loads read this cell immediately before
    /// their shape guard. The interpreter is exclusively borrowed and cannot
    /// move for the complete compiled activation.
    pub fn jit_global_lexical_epoch_addr(&self) -> *const u64 {
        self.compile_shared
            .global_lexical_epoch
            .as_ptr()
            .cast_const()
    }

    /// Stable address of the array-index accessor protector byte.
    ///
    /// Generated code tests it before a leaf entry that creates an array
    /// index. The interpreter is exclusively borrowed and cannot move for the
    /// complete compiled activation.
    pub fn jit_array_index_protector_addr(&self) -> *const bool {
        std::ptr::addr_of!(self.array_index_accessor_protector)
    }

    /// Stable address of the ArrayBuffer detach protector byte (non-zero once
    /// any buffer was detached). Generated typed-array access trusts a view's
    /// cached element base only while it reads zero.
    #[must_use]
    pub fn jit_array_buffer_detach_protector_addr(&self) -> *const bool {
        std::ptr::addr_of!(self.array_buffer_detach_protector)
    }

    /// Stable address of the typed-array length protector byte (non-zero
    /// once some view's `length` may resolve elsewhere). Generated `.length`
    /// reads a view's count only while it reads zero.
    #[must_use]
    pub fn jit_typed_array_length_protector_addr(&self) -> *const bool {
        std::ptr::addr_of!(self.typed_array_length_protector)
    }

    /// Latch the typed-array length protector; it never resets.
    pub(crate) fn activate_typed_array_length_protector(&mut self) {
        self.typed_array_length_protector = true;
    }

    /// Detach `buffer` (§25.1.3.5 DetachArrayBuffer), first invalidating the
    /// detach protector so no generated access reads a view's cached base.
    pub fn detach_array_buffer(&mut self, buffer: crate::binary::array_buffer::JsArrayBuffer) {
        if !buffer.is_shared() && !self.array_buffer_detach_protector {
            self.array_buffer_detach_protector = true;
            let affected = self.jit_code_registry.invalidate_dependents(
                crate::native_abi::CodeDependencyKind::Protector,
                crate::native_abi::ARRAY_BUFFER_DETACH_PROTECTOR_IDENTITY,
                1,
            );
            self.discard_invalidated_jit_state(&affected);
        }
        buffer.detach(&mut self.gc_heap);
    }

    /// Stable address of the active realm id.
    ///
    /// Generated proofs that resolve a prototype in the active realm compare
    /// it before trusting their baked prototype. The interpreter is exclusively
    /// borrowed and cannot move for the complete compiled activation.
    pub fn jit_active_realm_addr(&self) -> *const u32 {
        std::ptr::addr_of!(self.active_realm_id)
    }

    /// Maximum synchronous JavaScript re-entry depth accepted by generated
    /// calls and [`Self::enter_sync_reentry`].
    #[must_use]
    pub fn jit_sync_reentry_limit(&self) -> u32 {
        // With the thread's stack floor known, every re-entry's trampoline
        // checks the real stack pointer against it; no re-entry count is
        // needed.
        if self.native_stack_floor.is_some_and(|floor| floor != 0) {
            u32::MAX
        } else {
            self.max_stack_depth.min(DEFAULT_MAX_SYNC_REENTRY_DEPTH)
        }
    }

    /// Lowest native-stack address a compiled entry may reserve down to.
    ///
    /// Stacks grow downward. The limit is one absolute address per thread —
    /// its stack floor plus a reserve for Rust frames — and a nested entry
    /// inherits its enclosing entry's limit, so re-entry through native code
    /// can never slide it lower. A platform that cannot report its floor
    /// bounds each outer entry below its own `outer_stack_marker`.
    #[must_use]
    pub fn jit_native_stack_limit(&mut self, outer_stack_marker: usize) -> usize {
        if let Some(enclosing) = self.jit_context {
            // SAFETY: the enclosing entry's context outlives this nested one.
            return unsafe { enclosing.as_ref().native_stack_limit };
        }
        // An alternate stack has its own guard. Never cache this bound on
        // the interpreter, which returns to its original stack after the run.
        if let Some(floor) = crate::local_execution::stack_floor(outer_stack_marker) {
            return floor.saturating_add(NATIVE_STACK_RESERVE_BYTES);
        }
        let floor = *self
            .native_stack_floor
            .get_or_insert_with(|| thread_stack_floor().unwrap_or(0));
        if floor == 0 {
            outer_stack_marker.saturating_sub(JIT_NATIVE_STACK_BYTES_LIMIT)
        } else {
            floor.saturating_add(NATIVE_STACK_RESERVE_BYTES)
        }
    }

    /// Copy host controls at capture time, including progress through a seeded stream.
    #[must_use]
    pub fn guest_inputs(&self) -> (Option<i64>, Option<u64>) {
        (self.local_time_zone.fixed_millis, self.math_random_state)
    }

    /// Pin guest wall time to an epoch in the ECMAScript Date range.
    /// An invalid value returns false without changing the current clock.
    pub fn set_guest_time_millis(&mut self, millis: Option<i64>) -> bool {
        if millis.is_some_and(|ms| ms.unsigned_abs() > 8_640_000_000_000_000) {
            return false;
        }
        self.local_time_zone.fixed_millis = millis;
        true
    }

    /// Start a repeatable guest Math.random stream, or return to host defaults.
    pub fn set_math_random_seed(&mut self, seed: Option<u64>) {
        self.math_random_state = seed;
    }

    /// Install the parse + compile callback used by eval and native dynamic
    /// Function constructors. Without a hook dynamic code raises SyntaxError.
    pub fn set_eval_hook(&mut self, hook: Option<EvalHook>) {
        self.eval_hook = hook;
    }

    /// Install (or clear) the per-instruction step tracer.
    ///
    /// When `Some`, every dispatched instruction routes through the
    /// observer. When `None` (the default), the dispatch loop pays a
    /// single `Option` discriminant check per instruction and never
    /// touches the tracer slot. The trace format is documented at
    /// [`crate::inspect`] and `docs/book/src/engine/step-trace.md`.
    pub fn set_tracer(&mut self, tracer: Option<Box<dyn inspect::StepTracer>>) {
        self.tracer = tracer;
    }

    /// Install the shared ledger charged for VM-retained allocations:
    /// synthesized sources, linked code-space chunks, installed generated
    /// code, and the heap's outstanding external backing-store bytes.
    /// Chunks linked after installation charge this account; earlier
    /// bootstrap chunks keep their construction-time charge.
    ///
    /// # Errors
    /// Returns the ledger refusal when the account cannot admit the heap's
    /// already-outstanding `ExternalBytes`; the previous account remains
    /// installed everywhere.
    pub fn set_resource_account(
        &mut self,
        account: otter_resource::ResourceAccount,
    ) -> Result<(), otter_resource::ResourceError> {
        self.gc_heap.set_external_bytes_account(&account)?;
        self.resource_account = account.clone();
        self.jit_code_registry.set_account(account);
        Ok(())
    }

    /// The isolate ledger used to admit source, code and external storage.
    #[must_use]
    pub fn resource_account(&self) -> otter_resource::ResourceAccount {
        self.resource_account.clone()
    }

    /// Read the live `Error.stackTraceLimit` and translate it to a frame
    /// cap: a finite `>= 1` number caps the count, `+Infinity` keeps
    /// every frame, a missing property falls back to the default 10, and
    /// anything else (`<= 0`, `NaN`, a non-number) disables capture.
    pub(crate) fn current_stack_trace_limit(&self) -> usize {
        let ctor = self
            .error_classes
            .constructor(error_classes::ErrorKind::Error);
        match crate::object::get(ctor, &self.gc_heap, "stackTraceLimit") {
            None => error_classes::DEFAULT_STACK_TRACE_LIMIT,
            Some(v) => match v.as_f64() {
                Some(n) if n.is_infinite() && n > 0.0 => usize::MAX,
                Some(n) if n.is_finite() && n >= 1.0 => n as usize,
                _ => 0,
            },
        }
    }

    /// Enable the VM stack profiler, retaining at most one sample per
    /// `interval` wall-clock microseconds. Samples fire from bytecode
    /// dispatch and compiled back-edge polls, so native JIT execution is
    /// covered.
    pub fn enable_cpu_profiler(&mut self, interval: u64) {
        self.cpu_profiler = Some(cpu_profile::CpuProfiler::new(interval));
    }

    /// Disable the VM stack profiler without returning its samples.
    pub fn disable_cpu_profiler(&mut self) {
        self.cpu_profiler = None;
    }

    /// Take the samples collected so far, leaving the profiler installed.
    #[must_use]
    pub fn drain_cpu_profile(&mut self) -> Option<CpuProfile> {
        self.cpu_profiler
            .as_mut()
            .map(cpu_profile::CpuProfiler::drain)
    }

    /// Take and clear the current CPU profile, if profiling was enabled.
    #[must_use]
    pub fn take_cpu_profile(&mut self) -> Option<CpuProfile> {
        self.cpu_profiler
            .take()
            .map(cpu_profile::CpuProfiler::finish)
    }

    /// Whether a step tracer is installed.
    #[must_use]
    pub fn has_tracer(&self) -> bool {
        self.tracer.is_some()
    }

    /// Install (or clear) the shape-transition observer. The
    /// observer fires on every hidden-class transition the VM
    /// takes — both fresh allocations and cached lookups. See
    /// [`inspect::ShapeTransitionEvent`].
    pub fn set_shape_transition_observer(
        &mut self,
        observer: Option<Box<dyn inspect::ShapeTransitionObserver>>,
    ) {
        self.shape_runtime.set_observer(observer);
    }

    /// Snapshot every property inline-cache site in dense site-id
    /// order. The snapshot is built without disturbing the live IC
    /// state and can be called from anywhere with a `&self`
    /// borrow.
    #[must_use]
    pub fn ic_snapshot(&self) -> Vec<inspect::IcSiteSnapshot> {
        self.code_space.property_ic_snapshots()
    }

    /// Snapshot the active hidden-class transition tree. Nodes
    /// appear in deterministic order: root first, then transitions
    /// sorted by `(parent_shape_id, transition_key)`.
    #[must_use]
    pub fn shape_transition_snapshot(&self) -> inspect::ShapeTransitionSnapshot {
        inspect::build_shape_transition_snapshot(&self.shape_runtime, &self.gc_heap)
    }

    /// Type-count summary of every live GC body. Walks the heap
    /// without holding allocator paths open — safe to call from
    /// any mutator-turn boundary.
    #[must_use]
    pub fn heap_snapshot_summary(&mut self) -> inspect::HeapSnapshotSummary {
        self.gc_heap.finish_sweeping();
        let census = self.gc_heap.census();
        inspect::HeapSnapshotSummary::from_census(&census)
    }

    /// Per-space, per-type-tag census of the live heap. Cheaper than
    /// [`Self::heap_snapshot_summary`] — a linear page walk with no
    /// edge graph — and it separates old space from the nursery, which
    /// lets the opaque in-process snapshot path size its retained image.
    #[must_use]
    pub fn heap_census(&mut self) -> otter_gc::HeapCensus {
        self.gc_heap.finish_sweeping();
        self.gc_heap.census()
    }

    /// Census of every live native callable by dispatch storage. See
    /// [`crate::native_census`].
    #[must_use]
    pub fn native_census(&mut self) -> crate::native_census::NativeCensus {
        self.gc_heap.finish_sweeping();
        crate::native_census::native_census(&self.gc_heap)
    }

    /// Which live bodies still hold GC references outside their own
    /// cell, and so cannot survive a page image. See
    /// [`otter_gc::SelfContainmentAudit`].
    #[must_use]
    pub fn self_containment_audit(&mut self) -> otter_gc::SelfContainmentAudit {
        self.gc_heap.audit_self_containment()
    }

    /// Capture this isolate's old generation as an opaque relocatable image.
    ///
    /// # Errors
    /// Propagates [`otter_gc::ImageError`]; a build leaves the nursery
    /// empty, so a capture taken right after one succeeds.
    pub(crate) fn capture_heap_image(&self) -> Result<otter_gc::HeapImage, otter_gc::ImageError> {
        self.gc_heap.capture_old_space()
    }

    /// Fixed-shape walk over the root slots a snapshot has to carry.
    ///
    /// Unlike the collector's root walk this visits every slot whether or
    /// not it is filled, so the sequence has the same length and order on
    /// a built isolate and on an empty one. That is what lets a capture
    /// collect the slots into a list and a restore write them back.
    pub(crate) fn visit_snapshot_roots(
        &self,
        heap_roots: &mut crate::gc_trace::FixedRoots,
        visitor: &mut impl crate::gc_trace::HandlePass,
    ) {
        self.global_this.trace_handle(visitor);
        self.realm_intrinsics.trace_roots(visitor);
        // The well-known symbol set is fixed by the spec, so its entry
        // order is identical on every isolate. Only the body handle is
        // walked — one slot per symbol, state-independent; the wrapper's
        // description cache is re-read from the restored body.
        self.well_known_symbols.visit_handles(visitor);
        // The error class registry's sixteen prototype/constructor
        // handles are realm-authoritative, fixed in count and order.
        self.error_classes.trace_gc_roots(visitor);
        heap_roots.visit_snapshot(visitor);
    }

    /// Frozen code directory with empty feedback for an isolate snapshot.
    pub(crate) fn snapshot_code_space(
        &self,
    ) -> Result<crate::code_space::snapshot::CodeSpaceSnapshot, otter_resource::ResourceError> {
        self.code_space.capture(&self.resource_account)
    }

    /// Global lexical bindings: name, cell, `is_const`. Unordered; the
    /// snapshot layer sorts.
    #[must_use]
    pub fn snapshot_global_lexicals(&self) -> Vec<(Box<str>, crate::UpvalueCell, bool)> {
        self.global_lexicals()
            .iter()
            .map(|(name, (cell, is_const))| (name.clone(), cell.get(), *is_const))
            .collect()
    }

    /// Collect the snapshot root slots in walk order.
    #[must_use]
    pub(crate) fn capture_snapshot_roots(&self) -> Vec<otter_gc::ImageOffset> {
        let mut capture = CaptureRoots(Vec::new());
        let mut heap_roots = crate::gc_trace::HeapRoots::of(&self.gc_heap).fixed;
        self.visit_snapshot_roots(&mut heap_roots, &mut capture);
        capture.0
    }

    /// Write a Chrome DevTools `.heapsnapshot` JSON document for the
    /// current heap state. The output matches the format documented
    /// at
    /// <https://developer.chrome.com/docs/devtools/memory-problems/heap-snapshots>
    /// and can be loaded straight into the DevTools "Memory" panel.
    ///
    /// # Errors
    /// Propagates I/O errors from `writer`.
    pub fn write_chrome_heap_snapshot<W: std::io::Write>(
        &mut self,
        writer: &mut W,
    ) -> std::io::Result<()> {
        self.gc_heap.finish_sweeping();
        otter_gc::devtools_snapshot::write_heap_snapshot(&self.gc_heap, &mut *writer)?;
        writer.write_all(b"\n")?;
        Ok(())
    }

    /// Cloneable handle for cooperative cancellation.
    #[must_use]
    pub fn interrupt_handle(&self) -> InterruptFlag {
        self.interrupt.clone()
    }

    /// Cloneable lifecycle handle for this isolate's `Atomics.wait` agent.
    ///
    /// Unlike [`Self::interrupt_handle`], cancellation through this handle is
    /// permanent for the interpreter lifetime and wakes only waits registered
    /// by this isolate.
    #[must_use]
    pub fn atomics_wait_agent_handle(&self) -> atomics_wait::WaitAgentHandle {
        self.atomics_wait_agent.handle()
    }

    /// Configure whether this isolate may block in `Atomics.wait`.
    ///
    /// Main/direct runtimes keep this disabled so an infinite wait cannot
    /// stall the host thread. Worker runtimes enable it because their owning
    /// host can interrupt and terminate the isolate thread.
    pub fn set_allow_blocking_atomics_wait(&mut self, allow: bool) {
        self.allow_blocking_atomics_wait = allow;
    }

    /// Whether this isolate may block in `Atomics.wait`.
    #[must_use]
    pub fn allow_blocking_atomics_wait(&self) -> bool {
        self.allow_blocking_atomics_wait
    }

    /// Clone-out the error-class registry. Used by native closures
    /// (e.g. `Promise.any`) that need to build error instances from
    /// a deferred microtask.
    #[must_use]
    pub fn error_classes_clone(&self) -> ErrorClassRegistry {
        self.error_classes.clone()
    }

    /// Current global object. Reload after collection or keep it in a handle scope.
    #[must_use]
    pub fn global_this(&self) -> JsObject {
        self.global_this.get()
    }

    /// Allocate and publish a callable in this realm without exposing an
    /// unrooted intermediate value to the host.
    pub fn install_native_global(
        &mut self,
        name: &'static str,
        length: u8,
        call: NativeCall,
    ) -> Result<(), VmError> {
        self.with_runtime_roots(|vm| {
            let native = NativeFunction::from_call(&mut vm.gc_heap, name, length, call)?;
            let value = vm.stamp_native_creation_realm(Value::native_function(native));
            vm.define_global_data(name, value)
        })
    }

    /// Install a native global that also accepts `new`.
    pub fn install_native_constructor_global(
        &mut self,
        name: &'static str,
        length: u8,
        call: NativeCall,
    ) -> Result<(), VmError> {
        self.with_runtime_roots(|vm| {
            let native =
                NativeFunction::from_constructor_call(&mut vm.gc_heap, name, length, call)?;
            let value = vm.stamp_native_creation_realm(Value::native_function(native));
            vm.define_global_data(name, value)
        })
    }

    /// Install `value` as the `name` property on `globalThis` with
    /// the standard `{ writable: true, enumerable: false,
    /// configurable: true }` data-descriptor attributes used by
    /// every default-global binding (§17 + §19). Public entry for
    /// embedders that need to inject a runtime-side value into
    /// scripts (e.g. host-bound promises, capability tokens).
    pub fn set_global(&mut self, name: &str, value: Value) -> Result<(), VmError> {
        self.with_runtime_roots(|vm| vm.define_global_data(name, value))
    }

    fn define_global_data(&mut self, name: &str, value: Value) -> Result<(), VmError> {
        let descriptor = crate::object::PropertyDescriptor::data(value, true, false, true);
        if !crate::object::define_own_property_in_place(
            &mut self.global_this(),
            &mut self.gc_heap,
            name,
            descriptor,
        )? {
            return Err(self.err_type(format!("Cannot define global property {name}").into()));
        }
        Ok(())
    }
}
