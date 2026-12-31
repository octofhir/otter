//! `Interpreter` construction and introspection accessors.
//!
//! # Contents
//! - `new` / `with_string_heap_cap` bootstrap the heap, realm surfaces,
//!   shape runtime, caches, and JIT state.
//! - All realms build the global and error classes in one typed scope.
//!   The host realm publishes both before populating caches and native tags.
//! - Realm activation swaps the active state directly with a heap-owned parked slot.
//!   This exchanges the complete global, lexical, template, module,
//!   namespace, inline-cache, and evaluation state as one isolate-local unit.
//! - Configuration and introspection accessors expose property-IC, JIT,
//!   protector, and shape epoch state. Compiled post-entry state transitions
//!   remain in the JIT call module rather than this accessor surface.
//!
//! # Invariants
//! - Every partially built GC graph is owned either by an RAII bootstrap root
//!   scope or by the heap's active or parked realm graph.
//! - Bootstrap publishes the current offsets from typed locals without
//!   collecting between the last read and transfer into interpreter state.
//! - A half-built interpreter is never observable outside this module;
//!   canonical construction returns the actual surface or allocation failure.
//! - No realm-owned GC handle remains in an unswapped isolate-global cache.
//! - Linked function realm identity survives disposal; source-global lookup
//!   refuses a disposed realm instead of substituting the active global.
//! - Protector and shape epochs start at zero and are isolate-local plain data,
//!   not GC roots.
#![forbid(unsafe_code)]
use crate::heap_read::RootCurrent as _;
use crate::*;
use otter_gc::raw::LocalTransfer as _;

/// Keep the entire unpublished graph in typed locals. The caller must put
/// both results in traced realm storage before the next heap allocation.
fn bootstrap_global(
    heap: &mut otter_gc::GcHeap,
    symbols: &WellKnownSymbols,
    mark: impl Fn(&str),
) -> Result<(JsObject, ErrorClassRegistry), crate::js_surface::JsSurfaceError> {
    use crate::js_surface::JsSurfaceError;
    let scope = otter_gc::HandleScope::new(heap.handle_stack());
    symbols.root_in(&scope, heap);
    mark("vm_well_known_symbols");
    let classes = ErrorClassRegistry::prepare(heap, &scope)?;
    mark("vm_error_classes");
    let global = scope.local(bootstrap::build_global_this(heap, symbols)?, heap);
    mark("vm_global_this");
    crate::intrinsics::symbol::install_symbol_well_knowns_post_bootstrap(
        heap,
        global.for_store(heap),
        symbols,
    )?;
    let function = scope.local(
        resolve_ctor_prototype(heap, global.for_store(heap), "Function")
            .ok_or(JsSurfaceError::DefinePropertyFailed("Function.prototype"))?,
        heap,
    );
    function_prototype::install_symbol_has_instance(
        heap,
        function.for_store(heap),
        symbols.get(symbol::WellKnown::HasInstance),
    )?;
    let object = resolve_ctor_prototype(heap, global.for_store(heap), "Object")
        .ok_or(JsSurfaceError::DefinePropertyFailed("Object.prototype"))?;
    let registry = classes.finalize_after_bootstrap(
        heap,
        &scope,
        function.for_store(heap),
        object,
        &global,
    )?;
    Ok((global.for_store(heap), registry))
}

impl Interpreter {
    /// The realm's fallback execution context, once a top-level run has
    /// established one. A host driving the loop between turns needs it to
    /// dispatch work that has no context of its own.
    #[must_use]
    pub fn realm_execution_context(&self) -> Option<crate::ExecutionContext> {
        self.realm_context.clone()
    }

    /// Construct a fresh interpreter with its own interrupt flag,
    /// a no-cap string heap, the default stack-depth limit, and a
    /// fresh GC heap.
    pub fn new() -> Result<Self, crate::js_surface::JsSurfaceError> {
        Self::with_string_heap_cap(0)
    }

    /// Current array-index accessor protector epoch.
    ///
    /// This starts at zero and advances exactly once when the one-shot
    /// protector latch first observes an array-index accessor definition.
    #[must_use]
    pub fn array_index_accessor_protector_epoch(&self) -> u64 {
        self.array_index_accessor_protector_epoch
    }

    /// Construct an interpreter with a string heap cap (`0` =
    /// unlimited). The same cap is honoured by the interpreter's
    /// GC heap.
    pub fn with_string_heap_cap(cap_bytes: u64) -> Result<Self, crate::js_surface::JsSurfaceError> {
        let startup_timer = StartupPhaseTimer::from_env();
        let mut gc_heap = otter_gc::GcHeap::with_max_heap_bytes(cap_bytes)?;
        // The builtin surface built below — every intrinsic, prototype,
        // native callable and shape the realm starts with — lives as long as
        // the isolate does. Allocating it young makes the first scavenges
        // copy the whole set and every later one re-trace it, for objects
        // that were never going to die. Tenuring is released at the end of
        // this constructor so an embedder that drives the interpreter
        // directly still gets an ordinary nursery.
        gc_heap.set_tenure_all(true);
        object::register_gc_traceables(&mut gc_heap);
        startup_timer.mark("vm_gc_heap");
        // First: every allocation after this creates objects on the heap's
        // `null`-prototype root, which the shape runtime installs.
        let shape_runtime = object::ShapeRuntime::new(&mut gc_heap)?;
        // Before any string: the empty and one-unit strings are shared.
        crate::JsString::install_unit_strings(&mut gc_heap)?;
        startup_timer.mark("vm_shape_runtime");
        let well_known_symbols =
            WellKnownSymbols::new(&mut gc_heap).map_err(|error| match error {
                crate::symbol::WellKnownInitError::OutOfMemory(error) => {
                    crate::js_surface::JsSurfaceError::OutOfMemory(error)
                }
            })?;
        let (global_this, error_classes) =
            bootstrap_global(&mut gc_heap, &well_known_symbols, |phase| {
                startup_timer.mark(phase)
            })?;
        let caches = &mut gc_heap.isolate_roots_mut::<gc_trace::HeapRoots>().cached;
        caches.well_known_symbols = well_known_symbols;
        let realm = &mut caches.realm;
        realm.global_this.set(global_this);
        realm.error_classes = error_classes;
        let jit_code_registry = crate::jit_registry::JitCodeRegistry::new_boxed();
        let compile_shared = crate::compile_shared::CompileShared::install(
            &mut gc_heap,
            std::sync::Arc::new(code_space::CodeSpace::default()),
            &jit_code_registry,
        );
        let mut interp = Self {
            math_random_state: None,
            local_time_zone: crate::date::LocalTimeZone::default(),
            compile_shared,
            decimal_cache: Default::default(),
            regexp_match_shape: crate::object::ShapeHandle::null(),
            pending_error_detail: std::cell::RefCell::new(None),
            handle_arena: crate::handles::HandleArena::install(&mut gc_heap),
            host_atoms: crate::HostAtomInterner::new(),
            json_stringify_capacity_hint: 0,
            json_member_cache: Default::default(),
            descriptor_inputs: Default::default(),
            external_memory_adjustment: None,
            array_index_accessor_protector: false,
            array_buffer_detach_protector: false,
            typed_array_length_protector: false,
            array_species_default: std::cell::Cell::new(
                crate::array_prototype::ArraySpeciesState::Unknown,
            ),
            preparing_stack_trace: false,
            array_index_accessor_protector_epoch: 0,
            interrupt: {
                let interrupt = InterruptFlag::new();
                interrupt.arm_fuel(Self::JIT_BACKEDGE_POLL_BATCH);
                interrupt
            },
            atomics_wait_agent: crate::atomics_wait::WaitAgent::new(),
            jit_backedge_fuel_window: Self::JIT_BACKEDGE_POLL_BATCH,
            gc_heap,
            code_eviction_high_water_bytes: Self::DEFAULT_CODE_EVICTION_HIGH_WATER_BYTES,
            code_eviction_trigger_bytes: Self::DEFAULT_CODE_EVICTION_HIGH_WATER_BYTES,
            code_eviction_stats: CodeEvictionStats::default(),
            realm_context: None,
            shape_runtime,
            dynamic_functions: Default::default(),
            builtin_tag_atoms: [crate::property_atom::AtomId::NONE;
                crate::object_string_tag::BUILTIN_TAG_COUNT],
            max_stack_depth: DEFAULT_MAX_STACK_DEPTH,
            sync_reentry_depth: 0,
            allow_blocking_atomics_wait: false,
            module_evaluation_depth: 0,
            next_module_async_order: 0,
            jit_hook: None,
            jit_debug: crate::jit_debug::JitDebugState::default(),
            jit_artifacts: crate::jit_artifact::JitArtifactState::default(),
            optimizing_tier_policy: tier_policy::TierPolicy::default(),
            jit_entry_bail_counts: rustc_hash::FxHashMap::default(),
            jit_osr_disabled: rustc_hash::FxHashSet::default(),
            jit_code: rustc_hash::FxHashMap::default(),
            jit_template_osr_fids: rustc_hash::FxHashSet::default(),
            jit_template_compiling: rustc_hash::FxHashSet::default(),
            jit_optimized_code: rustc_hash::FxHashMap::default(),
            jit_optimized_code_cache: None,
            own_slot_cache: crate::object::OwnSlotCache::new(),
            jit_optimized_declined_epoch: rustc_hash::FxHashMap::default(),
            jit_code_cache: None,
            jit_entry_osr_only: rustc_hash::FxHashSet::default(),
            jit_runtime_stats: JitRuntimeStats::default(),
            jit_code_registry,
            caller_source_cache: std::cell::Cell::new(None),
            jit_instanceof_cells: std::cell::RefCell::default(),
            runtime_turn_depth: 0,
            jit_generated_feedback_pending: false,
            jit_next_code_object_id: 1,
            native_stack_floor: std::cell::OnceCell::new(),
            work_budget: WorkBudget::default(),
            work_budget_stats: WorkBudgetStats::default(),
            work_budget_telemetry: WorkBudgetTelemetry::default(),
            work_slice_gate: None,
            work_budget_depth: 0,
            work_budget_slice_started_at: None,
            work_budget_clock_due: 0,
            work_budget_elapsed_nanos: 0,
            work_budget_heap_start: None,
            active_realm_id: 0,
            next_realm_id: 1,
            active_realm_is_extra: false,
            eval_hook: None,
            lazy_compile_hook: None,
            lazy_bodies_compiled: 0,
            lazy_body_store: crate::lazy_body_cache::LazyBodyStore::default(),
            owner_cache: Default::default(),
            uncaught_from_promise_rejection: false,
            pending_throw_provenance: None,
            resource_account: otter_resource::ResourceAccount::default(),
            function_non_extensible: std::collections::HashSet::new(),
            function_deleted_metadata: std::collections::HashSet::new(),
            pending_atomic_waits: Vec::new(),
            console_sink: console::default_console_sink(),
            timer_scheduler: None,
            host_completion_sink: None,
            promise_rejection_hook: None,
            dynamic_import_loader: None,
            regex_scratch: std::cell::Cell::default(),
            regexp_offsets: Vec::new(),
            tracer: None,
            cpu_profiler: None,
            host_services: crate::host_services::HostServices::default(),
        };
        interp.prime_realm_caches()?;
        // The realm is complete; anything allocated from here is mutator work
        // and belongs in the nursery, where most of it dies.
        interp.gc_heap.set_tenure_all(false);
        Ok(interp)
    }

    /// Give every namespace object on a realm's global (`Math`, `JSON`,
    /// `Reflect`, …) its hidden class. Installers build them in dictionary
    /// storage, and an inline-cache miss on an ordinary receiver leaves it a
    /// dictionary. `global` reads the realm's rooted global, which each
    /// migration may relocate.
    fn make_namespaces_fast(&mut self, global: impl Fn(&Self) -> object::JsObject) {
        let names: Vec<String> =
            object::with_properties(global(self), &self.gc_heap, |properties| {
                properties
                    .iter()
                    .filter(|(_, value)| value.as_object().is_some())
                    .map(|(name, _)| name.to_string())
                    .collect()
            });
        for name in names {
            if let Some(mut namespace) =
                object::get(global(self), &self.gc_heap, &name).and_then(|v| v.as_object())
                && object::state(namespace, &self.gc_heap).is_dictionary()
            {
                self.migrate_slow_to_fast(&mut namespace);
            }
        }
    }

    /// Post-bootstrap realm cache priming, shared by the ordinary
    /// constructor: populate the typed
    /// intrinsic slots from the global graph, build the per-kind
    /// iterator prototypes, and install the function-kind prototypes.
    pub(crate) fn prime_realm_caches(&mut self) -> Result<(), crate::js_surface::JsSurfaceError> {
        let interp = self;
        let global_this = interp.global_this();
        // Cache typed handles for the well-known constructors and
        // prototypes. Subsequent runtime lookups read the slots and
        // skip the global → ctor → prototype string walk.
        interp.cached_roots_mut().realm.intrinsics =
            realm_intrinsics::RealmIntrinsics::from_global(&mut interp.gc_heap, global_this);
        // The intrinsic prototypes get their hidden classes now, before any
        // inline cache or generated guard records the shape of one: a later
        // migration would move every receiver class keyed on it at once.
        for slot in crate::realm_intrinsics::Intrinsic::ALL {
            if let Some(mut prototype) = interp.realm_intrinsics().get(slot) {
                interp.migrate_slow_to_fast(&mut prototype);
            }
        }
        // So do the namespace objects the installers built in dictionary
        // storage.
        interp.make_namespaces_fast(Self::global_this);
        // Publish both sets before the next allocating bootstrap step.
        if let Ok(value) = interp.constructor_prototype_value("Iterator")
            && let Some(parent) = value.as_object()
        {
            let symbols = interp.well_known_symbols().for_install();
            let roots =
                crate::intrinsics::iterator::build_builtin_iterator_prototypes_post_bootstrap(
                    &mut interp.gc_heap,
                    parent,
                    &symbols,
                )?;
            let caches = interp.cached_roots_mut();
            caches.default_realm_iterator_prototypes = roots.clone();
            caches.realm.iterator_prototypes = roots;
        }
        interp.install_function_kind_prototypes_post_bootstrap()?;
        Ok(())
    }

    #[inline]
    pub(crate) fn parked_realms(&self) -> &[RealmState] {
        &crate::gc_trace::HeapRoots::of(&self.gc_heap).parked_realms
    }

    #[inline]
    pub(crate) fn parked_realms_mut(&mut self) -> &mut Vec<RealmState> {
        &mut self
            .gc_heap
            .isolate_roots_mut::<crate::gc_trace::HeapRoots>()
            .parked_realms
    }

    fn swap_active_realm_state(&mut self, index: usize, return_slot: bool) -> bool {
        let roots = self
            .gc_heap
            .isolate_roots_mut::<crate::gc_trace::HeapRoots>();
        let state = &mut roots.parked_realms[index];
        // The realm's scalar identity travels with its state, so a parked
        // previously-active realm keeps its own id (the default realm parks
        // as id 0) and a later switch can find it by identity.
        std::mem::swap(&mut self.active_realm_id, &mut state.id);
        std::mem::swap(&mut roots.cached.realm, &mut state.cached);
        std::mem::swap(&mut self.realm_context, &mut state.realm_context);
        self.compile_shared.swap_lexicals(
            &mut roots.mutator,
            &mut state.global_lexicals,
            &mut state.global_lexical_epoch,
        );
        self.active_realm_is_extra = self.active_realm_id != 0;
        std::mem::swap(
            &mut self.module_evaluation_depth,
            &mut state.module_evaluation_depth,
        );
        std::mem::swap(
            &mut self.next_module_async_order,
            &mut state.next_module_async_order,
        );
        std::mem::replace(&mut state.return_slot, return_slot)
    }

    fn bootstrap_surface_error(
        &mut self,
        error: crate::js_surface::JsSurfaceError,
        owner: &'static str,
    ) -> VmError {
        match error {
            crate::js_surface::JsSurfaceError::OutOfMemory(error) => VmError::from(error),
            error => self.err_type(format!("createRealm {owner} bootstrap failed: {error}").into()),
        }
    }

    fn build_realm_state(&mut self, id: u32) -> Result<usize, VmError> {
        let (global_this, error_classes) = {
            let symbols = self.well_known_symbols().for_install();
            bootstrap_global(&mut self.gc_heap, &symbols, |_| {})
        }
        .map_err(|error| self.bootstrap_surface_error(error, "globalThis"))?;
        let state_index = self.parked_realms().len();
        self.parked_realms_mut().push(RealmState {
            id,
            return_slot: false,
            cached: gc_trace::RealmCache::new(global_this, error_classes),
            realm_context: None,
            global_lexicals: Default::default(),
            global_lexical_epoch: 0,
            module_evaluation_depth: 0,
            next_module_async_order: 0,
        });
        let result = self.initialize_realm_state(state_index);
        if result.is_err() {
            self.parked_realms_mut().remove(state_index);
        }
        result.map(|()| state_index)
    }

    fn initialize_realm_state(&mut self, state_index: usize) -> Result<(), VmError> {
        // Registry-only namespace intrinsics are not reachable from the
        // global graph before Web installation. Stamp their canonical native
        // call/construct entry too: an unstamped native selects the default
        // realm even when invoked while this additional realm is active.
        let global = self.parked_realms()[state_index].cached.global_this.get();
        for &kind in ErrorKind::all() {
            let constructor = self.parked_realms()[state_index]
                .cached
                .error_classes
                .constructor(kind);
            self.tag_native_value_realm(Value::object(constructor), global);
        }
        self.parked_realms_mut()[state_index].cached.intrinsics =
            realm_intrinsics::RealmIntrinsics::from_global(&mut self.gc_heap, global);
        self.make_namespaces_fast(|interp| {
            interp.parked_realms()[state_index].cached.global_this.get()
        });
        let global_this = self.parked_realms()[state_index].cached.global_this.get();
        if let Some(iter_proto) = object::get(global_this, &self.gc_heap, "Iterator")
            .and_then(|ctor| {
                if let Some(obj) = ctor.as_object() {
                    object::get(obj, &self.gc_heap, "prototype")
                } else if let Some(native) = ctor.as_native_function() {
                    native
                        .own_property_descriptor(&self.gc_heap, "prototype")
                        .map(|desc| match desc.kind {
                            object::DescriptorKind::Data { value } => value,
                            object::DescriptorKind::Accessor { .. } => Value::undefined(),
                        })
                } else {
                    None
                }
            })
            .and_then(|value| value.as_object())
        {
            let symbols = self.well_known_symbols().for_install();
            let protos =
                crate::intrinsics::iterator::build_builtin_iterator_prototypes_post_bootstrap(
                    &mut self.gc_heap,
                    iter_proto,
                    &symbols,
                )
                .map_err(|err| self.bootstrap_surface_error(err, "Iterator"))?;
            self.parked_realms_mut()[state_index]
                .cached
                .iterator_prototypes = protos;
        }
        let global_this = self.parked_realms()[state_index].cached.global_this.get();
        self.tag_array_realm_natives(global_this);
        self.tag_iterator_realm_natives(global_this);
        self.tag_realm_native_graph(global_this);
        Ok(())
    }

    /// Stamp the natives a host installed into the active additional realm
    /// after it was built (extension classes and namespaces) with that realm,
    /// as [`Self::tag_realm_native_graph`] stamps the builtins: a native runs
    /// under its creation realm, never under the
    /// default realm a missing stamp selects. A no-op in the default realm,
    /// whose natives are unstamped by design.
    #[doc(hidden)]
    pub fn tag_active_realm_natives(&mut self) {
        if self.active_realm_is_extra {
            self.tag_realm_native_graph(self.global_this());
        }
    }

    /// Stamp every native callable reachable from a freshly built realm's
    /// global with that realm's global. A cross-realm invocation then runs
    /// under the callee's realm, so its errors, intrinsics, and species
    /// lookups resolve there. Runs once per `createRealm`; the walk is
    /// bounded by the realm's bootstrap surface.
    fn tag_realm_native_graph(&mut self, global: JsObject) {
        let mut seen: std::collections::HashSet<u32> = std::collections::HashSet::new();
        let mut queue: Vec<Value> = vec![Value::object(global)];
        let push_descriptor = |queue: &mut Vec<Value>, kind: object::DescriptorKind| match kind {
            object::DescriptorKind::Data { value } => queue.push(value),
            object::DescriptorKind::Accessor { getter, setter } => {
                if let Some(getter) = getter {
                    queue.push(getter);
                }
                if let Some(setter) = setter {
                    queue.push(setter);
                }
            }
        };
        while let Some(value) = queue.pop() {
            let Some(raw) = value.as_raw_gc() else {
                continue;
            };
            if !seen.insert(raw.offset()) {
                continue;
            }
            if let Some(native) = value.as_native_function() {
                native.set_realm_global(&mut self.gc_heap, Some(global));
                queue.push(Value::object(native.own_properties_bag(&self.gc_heap)));
                continue;
            }
            if let Some(class) = value.as_class_constructor() {
                self.tag_native_value_realm(class.ctor(&self.gc_heap), global);
                queue.push(Value::object(class.statics(&self.gc_heap)));
                continue;
            }
            let Some(obj) = value.as_object() else {
                continue;
            };
            // An error-class registry constructor is a plain object with
            // its callable embedded as a host slot, not a property — stamp
            // that native too, or a cross-realm `new g.AggregateError(...)`
            // runs under the caller's realm.
            if let Some(ctor_native) = object::constructor_native(obj, &self.gc_heap) {
                ctor_native.set_realm_global(&mut self.gc_heap, Some(global));
            }
            let (string_keys, symbol_keys) = object::with_properties(obj, &self.gc_heap, |p| {
                (
                    p.keys().map(str::to_string).collect::<Vec<_>>(),
                    p.symbol_keys().collect::<Vec<_>>(),
                )
            });
            for key in string_keys {
                if let Some(desc) = object::get_own_descriptor(obj, &self.gc_heap, &key) {
                    push_descriptor(&mut queue, desc.kind);
                }
            }
            for sym in symbol_keys {
                if let Some(desc) = object::get_own_symbol_descriptor(obj, &self.gc_heap, sym) {
                    push_descriptor(&mut queue, desc.kind);
                }
            }
            if let Some(proto) = object::prototype_value(obj, &self.gc_heap) {
                queue.push(proto);
            }
        }
    }

    fn tag_native_value_realm(&mut self, value: Value, global: JsObject) {
        if let Some(native) = value.native_for_call(&self.gc_heap) {
            native.set_realm_global(&mut self.gc_heap, Some(global));
        } else if let Some(class) = value.as_class_constructor() {
            self.tag_native_value_realm(class.ctor(&self.gc_heap), global);
        }
    }

    fn native_data_property(&mut self, native: crate::NativeFunction, name: &str) -> Option<Value> {
        native
            .own_property_descriptor(&self.gc_heap, name)
            .and_then(|desc| match desc.kind {
                object::DescriptorKind::Data { value } => Some(value),
                object::DescriptorKind::Accessor { .. } => None,
            })
    }

    pub(crate) fn current_array_prototype_override(&self) -> Option<Value> {
        self.realm_intrinsics().array_prototype().map(Value::object)
    }

    pub(crate) fn register_array_prototype_override(
        &mut self,
        array: crate::array::JsArray,
    ) -> Result<crate::array::JsArray, otter_gc::OutOfMemory> {
        // Stamp the per-instance `[[Prototype]]` only for arrays minted while
        // a non-default realm is active. A bare default-realm array resolves
        // through the default realm's retained %Array.prototype%, and stamping
        // it would materialize the exotic sidecar that permanently
        // disqualifies the array from every dense fast path (method ICs,
        // builtin dispatch) — one boxed side-table per array, traced on every
        // scavenge.
        if !self.active_realm_is_extra {
            return Ok(array);
        }
        self.with_handle_scope(|vm, scope| {
            let root = vm.scoped_value(scope, Value::array(array));
            let prototype = vm.current_array_prototype_override();
            let array = vm.escape_scoped(root).as_array().expect("rooted array");
            crate::array::set_prototype_override(array, &mut vm.gc_heap, prototype)?;
            // Sidecar allocation can relocate the shell: return the arena's
            // rewritten value, never the raw pre-allocation handle.
            Ok(vm.escape_scoped(root).as_array().expect("rooted array"))
        })
    }

    fn tag_iterator_realm_natives(&mut self, global: JsObject) {
        let Some(iterator_value) = object::get(global, &self.gc_heap, "Iterator") else {
            return;
        };
        self.tag_native_value_realm(iterator_value, global);
        let prototype = if let Some(native) = iterator_value.as_native_function() {
            self.native_data_property(native, "prototype")
        } else if let Some(class) = iterator_value.as_class_constructor() {
            Some(Value::object(class.prototype(&self.gc_heap)))
        } else if let Some(obj) = iterator_value.as_object() {
            object::get(obj, &self.gc_heap, "prototype")
        } else {
            None
        };
        if let Some(native) = iterator_value.as_native_function()
            && let Some(from) = self.native_data_property(native, "from")
        {
            self.tag_native_value_realm(from, global);
        } else if let Some(class) = iterator_value.as_class_constructor() {
            let statics = class.statics(&self.gc_heap);
            if let Some(from) = object::get(statics, &self.gc_heap, "from") {
                self.tag_native_value_realm(from, global);
            }
        } else if let Some(obj) = iterator_value.as_object()
            && let Some(from) = object::get(obj, &self.gc_heap, "from")
        {
            self.tag_native_value_realm(from, global);
        }
        let Some(prototype) = prototype.and_then(|value| value.as_object()) else {
            return;
        };
        for name in [
            "next", "return", "throw", "map", "filter", "take", "drop", "flatMap", "toArray",
            "forEach", "reduce", "some", "every", "find",
        ] {
            if let Some(value) = object::get(prototype, &self.gc_heap, name) {
                self.tag_native_value_realm(value, global);
            }
        }
    }

    fn tag_array_realm_natives(&mut self, global: JsObject) {
        let Some(array_value) = object::get(global, &self.gc_heap, "Array") else {
            return;
        };
        self.tag_native_value_realm(array_value, global);
        let prototype = if let Some(native) = array_value.as_native_function() {
            for name in ["isArray", "of", "from", "fromAsync"] {
                if let Some(value) = self.native_data_property(native, name) {
                    self.tag_native_value_realm(value, global);
                }
            }
            self.native_data_property(native, "prototype")
        } else if let Some(obj) = array_value.as_object() {
            for name in ["isArray", "of", "from", "fromAsync"] {
                if let Some(value) = object::get(obj, &self.gc_heap, name) {
                    self.tag_native_value_realm(value, global);
                }
            }
            object::get(obj, &self.gc_heap, "prototype")
        } else {
            None
        };
        let Some(prototype) = prototype.and_then(|value| value.as_object()) else {
            return;
        };
        for name in [
            "push",
            "pop",
            "shift",
            "unshift",
            "slice",
            "concat",
            "join",
            "includes",
            "indexOf",
            "lastIndexOf",
            "at",
            "reverse",
            "fill",
            "flat",
            "splice",
            "sort",
            "toString",
            "copyWithin",
            "toReversed",
            "toSpliced",
            "toSorted",
            "with",
            "toLocaleString",
            "keys",
            "values",
            "entries",
            "forEach",
            "map",
            "filter",
            "some",
            "every",
            "find",
            "findIndex",
            "findLast",
            "findLastIndex",
            "reduce",
            "reduceRight",
            "flatMap",
        ] {
            if let Some(value) = object::get(prototype, &self.gc_heap, name) {
                self.tag_native_value_realm(value, global);
            }
        }
    }

    /// Create an additional realm global object inside this interpreter.
    pub fn create_host_realm_global(&mut self) -> Result<JsObject, VmError> {
        let id = self.create_host_realm()?;
        self.parked_realms()
            .iter()
            .find(|realm| realm.id == id.index)
            .map(|realm| realm.cached.global_this.get())
            .ok_or(VmError::InvalidOperand)
    }

    /// Create an additional realm and return its stable, non-GC identity.
    #[doc(hidden)]
    pub fn create_host_realm(&mut self) -> Result<crate::HostRealmId, VmError> {
        let id = self.next_realm_id;
        self.next_realm_id = self
            .next_realm_id
            .checked_add(1)
            .ok_or(VmError::InvalidOperand)?;
        self.build_realm_state(id)?;
        Ok(crate::HostRealmId {
            owner: self.persistent_roots().owner(),
            index: id,
        })
    }

    /// Run `body` with an opaque host realm active.
    #[doc(hidden)]
    pub fn with_host_realm<R>(
        &mut self,
        realm: crate::HostRealmId,
        body: impl FnOnce(&mut Self) -> Result<R, VmError>,
    ) -> Result<R, VmError> {
        if !self.owns_host_realm(realm) {
            return Err(VmError::InvalidOperand);
        }
        self.with_host_realm_id(realm.index, body)
    }

    /// Run `body` in the realm that owns a pending dynamic-import token.
    #[doc(hidden)]
    pub fn with_dynamic_import_realm<R>(
        &mut self,
        token: u64,
        body: impl FnOnce(&mut Self) -> Result<R, VmError>,
    ) -> Result<Option<R>, VmError> {
        let Some(realm_id) = self.dynamic_import_registry().realm_id(token) else {
            return Ok(None);
        };
        self.with_host_realm_id(realm_id, body).map(Some)
    }

    /// Whether the given identity was issued by this isolate, even if disposed.
    #[must_use]
    pub fn owns_host_realm(&self, realm: crate::HostRealmId) -> bool {
        realm.owner == self.persistent_roots().owner()
    }

    /// Whether an additional host realm is still live in this interpreter.
    #[doc(hidden)]
    #[must_use]
    pub fn has_host_realm(&self, realm: crate::HostRealmId) -> bool {
        self.owns_host_realm(realm) && self.is_live_realm_index(realm.index)
    }

    pub(crate) fn is_live_realm_index(&self, index: u32) -> bool {
        self.active_realm_id == index || self.parked_realms().iter().any(|state| state.id == index)
    }

    /// Stop tracing an idle host realm and invalidate its opaque id.
    /// Active and suspended callers retain their realm until they return.
    ///
    /// The id is never reused. Objects still reachable from another realm or a
    /// pending job remain ordinary GC objects, but can no longer reactivate the
    /// disposed realm as an execution target.
    #[doc(hidden)]
    pub fn dispose_host_realm(&mut self, realm: crate::HostRealmId) -> bool {
        if !self.owns_host_realm(realm) {
            return false;
        }
        let Some(index) = self
            .parked_realms()
            .iter()
            .position(|state| state.id == realm.index && !state.return_slot)
        else {
            return false;
        };
        self.parked_realms_mut().remove(index);
        true
    }

    /// Run `body` with the realm identified by `global` as the active realm.
    pub fn with_host_realm_global<R>(
        &mut self,
        global: JsObject,
        body: impl FnOnce(&mut Self) -> Result<R, VmError>,
    ) -> Result<R, VmError> {
        if self.global_this() == global {
            return body(self);
        }
        let Some(index) = self
            .parked_realms()
            .iter()
            .position(|realm| realm.cached.global_this.get() == global)
        else {
            return Err(self.err_type(("unknown host realm global".to_string()).into()));
        };
        self.with_parked_realm(index, body)
    }

    /// A nested callback can grow or reorder the parked vector. Keep only
    /// scalar identity across dispatch and resolve the return slot again.
    fn with_parked_realm<R>(
        &mut self,
        index: usize,
        body: impl FnOnce(&mut Self) -> Result<R, VmError>,
    ) -> Result<R, VmError> {
        let previous_id = self.active_realm_id;
        // The incoming realm may itself be a suspended caller. Restore
        // that reservation when it parks again after a nested switch.
        let was_return_slot = self.swap_active_realm_state(index, true);
        let result = body(self);
        let parked = self.parked_realms();
        let back_index = if parked
            .get(index)
            .is_some_and(|realm| realm.id == previous_id)
        {
            index
        } else {
            parked
                .iter()
                .position(|realm| realm.id == previous_id)
                .expect("parked previous realm stays registered for the switch's extent")
        };
        self.swap_active_realm_state(back_index, was_return_slot);
        result
    }

    /// The realm a bytecode function was linked in; an unregistered function
    /// belongs to the default realm.
    #[inline]
    pub(crate) fn function_realm_id(&self, function_id: u32) -> u32 {
        self.function_realm_ids()
            .get(&function_id)
            .copied()
            .unwrap_or(0)
    }

    /// The realm of the code a bytecode `frame` runs, the current execution
    /// context's realm for what that code throws; the active realm without a
    /// frame or for an unregistered function.
    #[inline]
    pub(crate) fn calling_realm(&self, frame: Option<&crate::Frame>) -> u32 {
        frame
            .and_then(|frame| self.function_realm_ids().get(&frame.function_id))
            .copied()
            .unwrap_or(self.active_realm_id)
    }

    /// The realm a bytecode frame's globals resolve in, when it differs from
    /// the active realm. `None` on the overwhelmingly common same-realm path;
    /// an unregistered function belongs to the default realm.
    #[inline]
    pub(crate) fn foreign_function_realm(&self, function_id: u32) -> Option<u32> {
        if self.function_realm_ids().is_empty() && self.active_realm_id == 0 {
            return None;
        }
        let realm_id = self.function_realm_id(function_id);
        (realm_id != self.active_realm_id).then_some(realm_id)
    }

    /// The global object a bytecode function's realm exposes — its own
    /// realm's global when it differs from the active one, otherwise the
    /// active global. A disposed source realm is structural admission failure;
    /// it never substitutes the caller's ambient global.
    #[inline]
    pub(crate) fn global_this_for_function(&self, function_id: u32) -> Result<JsObject, VmError> {
        match self.foreign_function_realm(function_id) {
            Some(realm_id) => self
                .parked_realms()
                .iter()
                .find(|realm| realm.id == realm_id)
                .map(|realm| realm.cached.global_this.get())
                .ok_or(VmError::InvalidOperand),
            None => Ok(self.global_this()),
        }
    }

    /// Stamp a freshly allocated typed array with the active realm's
    /// per-kind `%TypedArray.prototype%` when a non-default realm is
    /// active; a bare view resolves to the default realm's prototype.
    pub(crate) fn register_typed_array_realm_proto(&mut self, view: crate::binary::JsTypedArray) {
        if !self.active_realm_is_extra {
            return;
        }
        let name = view.kind().name();
        let Some(proto) = object::get(self.global_this(), &self.gc_heap, name).and_then(|ctor| {
            match ctor.as_native_function() {
                Some(native) => self.native_data_property(native, "prototype"),
                None => ctor
                    .as_object()
                    .and_then(|obj| object::get(obj, &self.gc_heap, "prototype")),
            }
        }) else {
            return;
        };
        view.set_custom_proto(&mut self.gc_heap, proto);
    }

    /// A regexp literal materialized while an extra realm is active
    /// resolves its prototype chain through THAT realm's
    /// `%RegExp.prototype%` — same policy as the typed-array and
    /// array realm hooks.
    pub(crate) fn register_regexp_realm_proto(&mut self, regex: crate::regexp::JsRegExp) {
        if !self.active_realm_is_extra {
            return;
        }
        let Some(proto) =
            object::get(self.global_this(), &self.gc_heap, "RegExp").and_then(|ctor| {
                match ctor.as_native_function() {
                    Some(native) => self.native_data_property(native, "prototype"),
                    None => ctor
                        .as_object()
                        .and_then(|obj| object::get(obj, &self.gc_heap, "prototype")),
                }
            })
        else {
            return;
        };
        regex.set_prototype_override(&mut self.gc_heap, Some(proto));
    }

    /// The realm global a native call must run under: the native's stamped
    /// realm, or the parked default realm when an extra realm is active and
    /// the native carries no stamp (default-realm builtins are unstamped).
    pub(crate) fn native_target_realm_global(
        &self,
        native: &crate::NativeFunction,
    ) -> Option<JsObject> {
        if let Some(global) = native.realm_global(&self.gc_heap) {
            return Some(global);
        }
        if !self.active_realm_is_extra {
            return None;
        }
        self.parked_realms()
            .iter()
            .find(|realm| realm.id == 0)
            .map(|realm| realm.cached.global_this.get())
    }

    /// Run `body` with a stable realm identity active. Bytecode function
    /// metadata uses scalar ids, while this boundary reuses the existing
    /// traced [`RealmState`] swap instead of retaining raw GC handles.
    #[doc(hidden)]
    pub fn with_host_realm_id<R>(
        &mut self,
        realm_id: u32,
        body: impl FnOnce(&mut Self) -> Result<R, VmError>,
    ) -> Result<R, VmError> {
        if realm_id == self.active_realm_id {
            return body(self);
        }
        let index = self
            .parked_realms()
            .iter()
            .position(|realm| realm.id == realm_id)
            .ok_or_else(|| self.err_type(("unknown host realm id".to_string()).into()))?;
        self.with_parked_realm(index, body)
    }

    /// Scalar identity of the currently active realm (`0` is the default).
    #[doc(hidden)]
    #[must_use]
    pub fn active_host_realm_id(&self) -> u32 {
        self.active_realm_id
    }

    /// Execute a host script in the realm identified by `global`.
    pub fn run_host_script_in_realm_global(
        &mut self,
        global: JsObject,
        source: &Value,
    ) -> Result<Value, VmError> {
        self.with_host_realm_global(global, |interp| interp.run_host_script(source))
    }

    /// Look up `%<Kind>IteratorPrototype%` by origin.
    #[must_use]
    pub(crate) fn builtin_iterator_prototype_for(
        &self,
        origin: BuiltinIteratorOrigin,
    ) -> Option<JsObject> {
        // A bare (override-less) builtin iterator always belongs to the
        // DEFAULT realm — extra-realm iterators get a stored override at
        // creation. While an extra realm is active its own prototype set
        // lives in the swapped fields below, so bare iterators must
        // resolve through the never-swapped default-realm copies or a
        // default-realm iterator observed from `$262.createRealm()` code
        // would claim the foreign realm's prototypes.
        if self.active_realm_is_extra {
            return self
                .cached_roots()
                .default_realm_iterator_prototypes
                .get(origin);
        }
        self.active_realm_iterator_prototype_for(origin)
    }

    /// The ACTIVE realm's per-kind iterator prototype (the swapped
    /// fields) — creation-side accessor: a fresh iterator adopts the
    /// realm it is minted in.
    pub(crate) fn active_realm_iterator_prototype_for(
        &self,
        origin: BuiltinIteratorOrigin,
    ) -> Option<JsObject> {
        self.cached_roots().realm.iterator_prototypes.get(origin)
    }

    #[cfg(test)]
    pub(crate) fn load_property_ic_count(&self) -> usize {
        self.code_space()
            .polymorphic_property_count(property_ic::PropertyIcKind::Load)
    }

    #[cfg(test)]
    pub(crate) fn store_property_ic_count(&self) -> usize {
        self.code_space()
            .polymorphic_property_count(property_ic::PropertyIcKind::Store)
    }

    /// Return aggregate property inline-cache counters.
    #[must_use]
    pub fn property_ic_stats(&self) -> property_ic::PropertyIcStats {
        self.code_space().property_ic_stats()
    }

    /// Install or remove the runtime-owned JIT compiler hook.
    ///
    /// `None` keeps interpreter-only behavior. A hook returning
    /// [`JitCompileStatus::Unavailable`] or [`JitCompileStatus::Unsupported`]
    /// must also leave execution on the interpreter fallback path.
    ///
    /// Every compiler-owned transition binding is validated against the static
    /// descriptor inventory (dense id, matching signature family, nonzero
    /// entry, unique compiler-owned slot). With a hook present every JIT-owned
    /// descriptor must be covered; a bad binding fails here, never at a call.
    pub fn set_jit_compiler(&mut self, hook: Option<std::sync::Arc<dyn jit::JitCompilerHook>>) {
        if let Some(compiler) = &hook {
            let bindings = compiler.runtime_stub_bindings();
            crate::runtime_stubs::validate_jit_runtime_stub_bindings(&bindings);
        }
        self.jit_hook = hook;
    }

    /// Compile optimized code on `threads` threads owned by this isolate,
    /// started at its first optimizing compilation. A function keeps running
    /// its current tier while it compiles, and the isolate installs the
    /// result at its next tier decision or loop poll. Zero compiles on the
    /// isolate thread, which installs the result before continuing; that is
    /// also the state of a new interpreter.
    pub fn set_jit_compiler_threads(&mut self, threads: usize) {
        self.jit_compile_queue_mut().set_threads(threads);
    }

    /// Address of the published isolate code-registry view. The boxed registry
    /// cell is address-stable for the interpreter's lifetime, so the view
    /// survives interpreter moves and resolves safepoints for any installed
    /// code object.
    #[must_use]
    pub fn jit_code_registry_view_addr(&self) -> u64 {
        self.jit_code_registry.view_addr()
    }

    /// `true` when a JIT compiler hook has been installed.
    #[must_use]
    pub fn jit_compiler_installed(&self) -> bool {
        self.jit_hook.is_some()
    }

    /// Return aggregate native-tier counters and current code budget usage.
    #[must_use]
    pub fn jit_runtime_stats(&self) -> JitRuntimeStats {
        JitRuntimeStats {
            retained_code_bytes: self.jit_code_registry.retained_generated_bytes(),
            ..self.jit_runtime_stats
        }
    }

    /// Return the current collection method IC summary.
    #[must_use]
    pub fn jit_collection_method_ic_stats(&self) -> JitCollectionMethodIcStats {
        self.method_feedback().collection_method_stats()
    }

    /// Number of compiled back-edges the fuel counter allows between cooperative
    /// budget checkpoints. Large enough to amortize the VM re-entry across a hot
    /// loop, small enough that a work budget is enforced within a bounded
    /// number of iterations. The interrupt flag is polled inline every back-edge,
    /// so cancellation latency is unaffected by this batch size.
    pub(crate) const JIT_BACKEDGE_POLL_BATCH: u64 = 4096;
}
