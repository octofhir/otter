//! `Interpreter` construction and introspection accessors.
//!
//! # Contents
//! - `new` / `with_string_heap_cap` bootstrap the heap, realm surfaces,
//!   shape runtime, caches, and JIT state.
//! - Host-realm construction publishes a provisional traced `RealmState`
//!   before any later allocation and finalizes JS-visible error globals through
//!   the handle arena.
//! - Realm activation swaps the complete global, lexical, template, module,
//!   namespace, inline-cache, and evaluation state as one isolate-local unit.
//! - Configuration and introspection accessors expose property-IC, JIT,
//!   protector, and shape epoch state. Compiled post-entry state transitions
//!   remain in the JIT call module rather than this accessor surface.
//!
//! # Invariants
//! - Every partially built GC graph is owned either by an RAII bootstrap root
//!   scope or by the interpreter's ordinary traced realm graph.
//! - Root providers are dropped before their stack slots move into the
//!   interpreter, and no GC allocation occurs during that move.
//! - A half-built interpreter is never observable outside this module;
//!   canonical construction returns the actual surface or allocation failure.
//! - No realm-owned GC handle remains in an unswapped isolate-global cache.
//! - Linked function realm identity survives disposal; source-global lookup
//!   refuses a disposed realm instead of substituting the active global.
//! - Protector and shape epochs start at zero and are isolate-local plain data,
//!   not GC roots.
#![allow(unused_imports)]
use crate::rooting::RootScopeExt;
use crate::*;

unsafe fn trace_bootstrap_well_known_symbols(
    slot: *mut (),
    visitor: &mut dyn FnMut(*mut otter_gc::raw::RawGc),
) {
    // SAFETY: the matching scope in `with_string_heap_cap` is nested inside
    // the table's lifetime and is dropped before the table moves into the
    // completed interpreter.
    let table = unsafe { &*slot.cast::<WellKnownSymbols>() };
    for symbol in table.entries() {
        symbol.trace_value_slots(visitor);
    }
}

unsafe fn trace_bootstrap_error_classes(
    slot: *mut (),
    visitor: &mut dyn FnMut(*mut otter_gc::raw::RawGc),
) {
    // SAFETY: same construction-scope contract as the well-known table above.
    let registry = unsafe { &*slot.cast::<ErrorClassRegistry>() };
    registry.trace_gc_roots(visitor);
}

impl Interpreter {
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
        let mut well_known_symbols =
            WellKnownSymbols::new(&mut gc_heap).map_err(|error| match error {
                crate::symbol::WellKnownInitError::OutOfMemory(error) => {
                    crate::js_surface::JsSurfaceError::OutOfMemory(error)
                }
            })?;
        let mut well_known_scope = otter_gc::RootScope::new(&mut gc_heap);
        // SAFETY: the table precedes the scope and the scope is explicitly
        // dropped before the table moves into `Interpreter`.
        unsafe {
            well_known_scope.add_erased(
                (&mut well_known_symbols as *mut WellKnownSymbols).cast::<()>(),
                trace_bootstrap_well_known_symbols,
            );
        }
        startup_timer.mark("vm_well_known_symbols");
        let mut error_classes = ErrorClassRegistry::new(&mut gc_heap)?;
        let mut error_scope = otter_gc::RootScope::new(&mut gc_heap);
        // SAFETY: the registry precedes the scope and remains stationary until
        // the scope is dropped immediately before the struct move.
        unsafe {
            error_scope.add_erased(
                (&mut error_classes as *mut ErrorClassRegistry).cast::<()>(),
                trace_bootstrap_error_classes,
            );
        }
        startup_timer.mark("vm_error_classes");
        let mut global_this = bootstrap::build_global_this(&mut gc_heap, &well_known_symbols)?;
        let mut global_scope = otter_gc::RootScope::new(&mut gc_heap);
        // SAFETY: the global handle precedes the scope and stays stationary
        // until the explicit drop below.
        unsafe { crate::rooting::RootScopeExt::add_object(&mut global_scope, &mut global_this) };
        startup_timer.mark("vm_global_this");
        // §20.4.2 — install well-known symbols on the realm's
        // `Symbol` constructor + `Symbol.prototype[@@toPrimitive]`.
        // Bootstrap allocates the ctor + prototype objects; this
        // hook attaches the per-realm singleton symbols once
        // `WellKnownSymbols` exists.
        crate::intrinsics::symbol::install_symbol_well_knowns_post_bootstrap(
            &mut gc_heap,
            global_this,
            &well_known_symbols,
        )?;
        // §20.2.3.6 — install `Function.prototype[@@hasInstance]`.
        // Bootstrap can't see `WellKnownSymbols`, so we wire the
        // realm-local @@hasInstance after both Function.prototype
        // and the symbol table exist.
        let function_prototype_handle = if let Some(function_proto) =
            resolve_ctor_prototype(&mut gc_heap, global_this, "Function")
        {
            let has_instance = well_known_symbols.get(symbol::WellKnown::HasInstance);
            let mut global_root = Value::object(global_this);
            function_prototype::install_symbol_has_instance(
                &mut gc_heap,
                function_proto,
                has_instance,
                &mut [&mut global_root],
            )?;
            // The installer can allocate and relocate the young prototype.
            // Resolve it again through the rooted global graph instead of
            // returning the pre-allocation copy.
            resolve_ctor_prototype(&mut gc_heap, global_this, "Function")
        } else {
            None
        };
        // §20.5.6 — finalize the native error class hierarchy now
        // that `%Function.prototype%` and `%Object.prototype%` are
        // installed: link constructor and prototype `[[Prototype]]`
        // chains and surface every error constructor on `globalThis`
        // as a writable, non-enumerable, configurable data property.
        if let Some(function_prototype) = function_prototype_handle
            && let Some(object_prototype) =
                resolve_ctor_prototype(&mut gc_heap, global_this, "Object")
        {
            error_classes.finalize_after_bootstrap(
                &mut gc_heap,
                function_prototype,
                object_prototype,
                global_this,
            )?;
        }
        // No GC allocation occurs between these drops and the struct move.
        // Dropping in reverse registration order keeps the frame-root stack
        // strictly LIFO and prevents providers from pointing at moved-from
        // stack values after the fields enter `Interpreter`.
        drop(global_scope);
        drop(error_scope);
        drop(well_known_scope);
        let jit_code_registry = crate::jit_registry::JitCodeRegistry::new_boxed();
        let compile_shared = std::sync::Arc::new(crate::compile_shared::CompileShared::new(
            jit_code_registry.entry_directory(),
        ));
        let mut interp = Self {
            math_random_state: None,
            local_time_zone: crate::date::LocalTimeZone::default(),
            template_objects: rustc_hash::FxHashMap::default(),
            mutator: crate::mutator_owned::MutatorToken::new(),
            compile_shared,
            number_strings: crate::string::number_strings::NumberStrings::empty(),
            regexp_match_shape: crate::object::ShapeHandle::null(),
            pending_error_detail: std::cell::RefCell::new(None),
            handle_arena: crate::handles::HandleArena::new(),
            host_atoms: crate::HostAtomInterner::new(),
            object_layout_cache: crate::object_layout_cache::ObjectLayoutCache::default(),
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
            code_space: std::sync::Arc::new(code_space::CodeSpace::default()),
            code_eviction_high_water_bytes: Self::DEFAULT_CODE_EVICTION_HIGH_WATER_BYTES,
            code_eviction_trigger_bytes: Self::DEFAULT_CODE_EVICTION_HIGH_WATER_BYTES,
            code_eviction_stats: CodeEvictionStats::default(),
            property_cache: crate::property_cache::PropertyActionCache::default(),
            realm_context: None,
            shape_runtime,
            simple_constructor_absence: rustc_hash::FxHashMap::default(),
            function_constructor_layouts: rustc_hash::FxHashMap::default(),
            arguments_shape_cache: rustc_hash::FxHashMap::default(),
            dynamic_functions: Default::default(),
            builtin_tag_atoms: [crate::property_atom::AtomId::NONE;
                crate::object_string_tag::BUILTIN_TAG_COUNT],
            max_stack_depth: DEFAULT_MAX_STACK_DEPTH,
            sync_reentry_depth: 0,
            allow_blocking_atomics_wait: false,
            microtasks: MicrotaskQueue::new(),
            module_environments: std::collections::HashMap::new(),
            host_module_env_cache: std::collections::HashMap::new(),
            module_init_closures: std::collections::HashMap::new(),
            global_lexical_load_ic: rustc_hash::FxHashMap::default(),
            global_object_load_ic: rustc_hash::FxHashMap::default(),
            module_hoisted: std::collections::HashSet::new(),
            module_evaluation_depth: 0,
            module_resolution_cache: std::collections::HashMap::new(),
            module_records: std::collections::HashMap::new(),
            next_module_async_order: 0,
            deferred_namespaces: std::collections::HashMap::new(),
            module_namespaces: std::collections::HashMap::new(),
            module_resolved_exports: std::collections::HashMap::new(),
            rejection_tracker: crate::promise_rejection::RejectionTracker::default(),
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
            caller_owner_cache: std::cell::Cell::new(None),
            jit_compile_queue: jit_compile_queue::OptimizingCompileQueue::default(),
            jit_instanceof_cells: std::cell::RefCell::default(),
            runtime_turn_depth: 0,
            jit_generated_feedback_pending: false,
            jit_next_code_object_id: 1,
            jit_context: None,
            native_stack_floor: None,
            jit_detached_frame: 0,
            work_budget: WorkBudget::default(),
            work_budget_stats: WorkBudgetStats::default(),
            work_budget_telemetry: WorkBudgetTelemetry::default(),
            work_slice_gate: None,
            work_budget_depth: 0,
            work_budget_slice_started_at: None,
            work_budget_clock_due: 0,
            work_budget_elapsed_nanos: 0,
            work_budget_heap_start: None,
            well_known_symbols,
            symbol_registry: SymbolRegistry::new(),
            error_classes,
            global_this,
            extra_realms: Vec::new(),
            active_realm_id: 0,
            next_realm_id: 1,
            active_realm_is_extra: false,
            eval_hook: None,
            lazy_compile_hook: None,
            lazy_bodies_compiled: 0,
            lazy_body_store: crate::lazy_body_cache::LazyBodyStore::default(),
            owner_cache: std::cell::RefCell::new(crate::execution_context::OwnerCache::new()),
            pending_uncaught_throw: None,
            completed_activation_result: None,
            uncaught_from_promise_rejection: false,
            async_context: Value::undefined(),
            iteration_anchors: Vec::new(),
            pending_throw_provenance: None,
            resource_account: otter_resource::ResourceAccount::default(),
            function_user_props: std::collections::HashMap::new(),
            function_prototype_overrides: std::collections::HashMap::new(),
            function_prototype_slots: std::collections::HashMap::new(),
            function_non_extensible: std::collections::HashSet::new(),
            function_deleted_metadata: std::collections::HashSet::new(),
            iterator_prototype_overrides: None,
            iterator_user_props: None,
            persistent_roots: persistent_roots::PersistentRoots::new(),
            pending_atomic_waits: Vec::new(),
            intl_fallback_symbol: None,
            typeof_strings: Box::new([crate::Value::undefined(); 8]),
            console_sink: console::default_console_sink(),
            timer_scheduler: None,
            host_completion_sink: None,
            promise_rejection_hook: None,
            timer_callbacks: timers::TimerCallbacks::new(),
            dynamic_import_loader: None,
            dynamic_import_registry: dynamic_import::DynamicImportRegistry::new(),
            array_iterator_prototype: crate::gc_trace::RootCell::new(None),
            map_iterator_prototype: crate::gc_trace::RootCell::new(None),
            set_iterator_prototype: crate::gc_trace::RootCell::new(None),
            string_iterator_prototype: crate::gc_trace::RootCell::new(None),
            regexp_string_iterator_prototype: crate::gc_trace::RootCell::new(None),
            iterator_helper_prototype: crate::gc_trace::RootCell::new(None),
            wrap_for_valid_iterator_prototype: crate::gc_trace::RootCell::new(None),
            default_realm_iterator_prototypes: std::array::from_fn(|_| {
                crate::gc_trace::RootCell::new(None)
            }),
            function_kind_prototypes: function_kind::FunctionKindPrototypes::default(),
            cold_frames: cold_frame::ColdFramePool::new(),
            realm_intrinsics: realm_intrinsics::RealmIntrinsics::default(),
            regexp_legacy: crate::regexp_legacy::RegExpLegacyState::default(),
            regex_compile_cache: regexp::RegexCompileCache::default(),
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
        let global_this = interp.global_this;
        // Cache typed handles for the well-known constructors and
        // prototypes. Subsequent runtime lookups read the slots and
        // skip the global → ctor → prototype string walk.
        interp
            .realm_intrinsics
            .populate(&mut interp.gc_heap, global_this);
        // The intrinsic prototypes get their hidden classes now, before any
        // inline cache or generated guard records the shape of one: a later
        // migration would move every receiver class keyed on it at once.
        for slot in crate::realm_intrinsics::Intrinsic::ALL {
            if let Some(mut prototype) = interp.realm_intrinsics.get(slot) {
                interp.migrate_slow_to_fast(&mut prototype);
            }
        }
        // So do the namespace objects the installers built in dictionary
        // storage.
        interp.make_namespaces_fast(|interp| interp.global_this);
        let extra_roots = otter_gc::ExtraRoots::new(&*interp);
        let extra_roots_guard = interp.gc_heap.register_extra_roots(extra_roots);
        let mut iterator_roots = [Value::undefined(); 7];
        let mut iterator_scope = otter_gc::RootScope::new(&mut interp.gc_heap);
        // SAFETY: the fixed array stays in this stack frame until every
        // post-bootstrap allocation completes and the final handles are
        // published into the interpreter's stable root cells below.
        unsafe {
            for value in &mut iterator_roots {
                iterator_scope.add_value(value);
            }
        }
        // §22.1.5 / §23.1.5 / §24.1.5 / §24.2.5 — build the per-kind
        // iterator prototypes once `%Iterator.prototype%` is wired
        // into the global. The bootstrap helper owns the install
        // logic; this site only caches the resulting handles so
        // `intrinsic_prototype_object_for` (iterator family) can
        // route without a global lookup per access.
        if let Ok(iter_proto_value) = interp.constructor_prototype_value("Iterator")
            && let Some(iter_proto) = iter_proto_value.as_object()
        {
            let protos =
                crate::intrinsics::iterator::build_builtin_iterator_prototypes_post_bootstrap(
                    &mut interp.gc_heap,
                    iter_proto,
                    &interp.well_known_symbols,
                )?;
            let built = [
                Value::object(protos.array),
                Value::object(protos.map),
                Value::object(protos.set),
                Value::object(protos.string),
                Value::object(protos.regexp_string),
                Value::object(protos.helper),
                Value::object(protos.wrap_for_valid_iterator),
            ];
            for (slot, value) in iterator_roots.iter_mut().zip(built) {
                *slot = value;
            }
        }
        interp.install_function_kind_prototypes_post_bootstrap()?;
        drop(iterator_scope);
        let completed: [Option<JsObject>; 7] = iterator_roots.map(|value| value.as_object());
        for (slot, value) in [
            &interp.array_iterator_prototype,
            &interp.map_iterator_prototype,
            &interp.set_iterator_prototype,
            &interp.string_iterator_prototype,
            &interp.regexp_string_iterator_prototype,
            &interp.iterator_helper_prototype,
            &interp.wrap_for_valid_iterator_prototype,
        ]
        .into_iter()
        .zip(completed)
        {
            slot.set(value);
        }
        // Never-swapped default-realm copies — bare (override-less) iterators
        // resolve against these while an extra realm is active.
        for (slot, value) in interp
            .default_realm_iterator_prototypes
            .iter()
            .zip(completed)
        {
            slot.set(value);
        }
        drop(extra_roots_guard);
        Ok(())
    }

    fn swap_active_realm_state(&mut self, state: &mut RealmState) {
        // The realm's scalar identity travels with its state, so a parked
        // previously-active realm keeps its own id (the default realm parks
        // as id 0) and a later switch can find it by identity.
        std::mem::swap(&mut self.active_realm_id, &mut state.id);
        std::mem::swap(&mut self.global_this, &mut state.global_this);
        std::mem::swap(&mut self.error_classes, &mut state.error_classes);
        std::mem::swap(&mut self.realm_intrinsics, &mut state.realm_intrinsics);
        std::mem::swap(&mut self.regexp_legacy, &mut state.regexp_legacy);
        std::mem::swap(&mut self.template_objects, &mut state.template_objects);
        std::mem::swap(&mut self.realm_context, &mut state.realm_context);
        std::mem::swap(
            &mut self.module_environments,
            &mut state.module_environments,
        );
        std::mem::swap(
            &mut self.host_module_env_cache,
            &mut state.host_module_env_cache,
        );
        std::mem::swap(
            &mut self.module_init_closures,
            &mut state.module_init_closures,
        );
        std::mem::swap(&mut *self.global_lexicals_mut(), &mut state.global_lexicals);
        state.global_lexical_epoch = self.swap_global_lexical_epoch(state.global_lexical_epoch);
        std::mem::swap(
            &mut self.global_lexical_load_ic,
            &mut state.global_lexical_load_ic,
        );
        std::mem::swap(
            &mut self.global_object_load_ic,
            &mut state.global_object_load_ic,
        );
        std::mem::swap(
            &mut self.module_evaluation_depth,
            &mut state.module_evaluation_depth,
        );
        std::mem::swap(&mut self.module_hoisted, &mut state.module_hoisted);
        std::mem::swap(
            &mut self.module_resolution_cache,
            &mut state.module_resolution_cache,
        );
        std::mem::swap(&mut self.module_records, &mut state.module_records);
        std::mem::swap(
            &mut self.next_module_async_order,
            &mut state.next_module_async_order,
        );
        std::mem::swap(
            &mut self.deferred_namespaces,
            &mut state.deferred_namespaces,
        );
        std::mem::swap(&mut self.module_namespaces, &mut state.module_namespaces);
        std::mem::swap(
            &mut self.module_resolved_exports,
            &mut state.module_resolved_exports,
        );
        std::mem::swap(&mut self.rejection_tracker, &mut state.rejection_tracker);
        std::mem::swap(
            &mut self.intl_fallback_symbol,
            &mut state.intl_fallback_symbol,
        );
        let swap_root = |cell: &crate::gc_trace::RootCell<Option<JsObject>>,
                         slot: &mut Option<JsObject>| {
            let current = cell.get();
            cell.set(*slot);
            *slot = current;
        };
        swap_root(
            &self.array_iterator_prototype,
            &mut state.array_iterator_prototype,
        );
        swap_root(
            &self.map_iterator_prototype,
            &mut state.map_iterator_prototype,
        );
        swap_root(
            &self.set_iterator_prototype,
            &mut state.set_iterator_prototype,
        );
        swap_root(
            &self.string_iterator_prototype,
            &mut state.string_iterator_prototype,
        );
        swap_root(
            &self.regexp_string_iterator_prototype,
            &mut state.regexp_string_iterator_prototype,
        );
        swap_root(
            &self.iterator_helper_prototype,
            &mut state.iterator_helper_prototype,
        );
        swap_root(
            &self.wrap_for_valid_iterator_prototype,
            &mut state.wrap_for_valid_iterator_prototype,
        );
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
        // Building the new realm's error registry can collect before the
        // provisional RealmState is published below. Keep every already-live
        // interpreter/realm root visible during that bootstrap window.
        let existing_roots = otter_gc::ExtraRoots::new(&*self);
        let existing_roots_guard = self.gc_heap.register_extra_roots(existing_roots);
        let error_classes = ErrorClassRegistry::new(&mut self.gc_heap)
            .map_err(|error| self.bootstrap_surface_error(error, "Error"))?;
        drop(existing_roots_guard);
        let state_index = self.extra_realms.len();
        self.extra_realms.push(RealmState {
            id,
            // Temporary duplicate of the active global. Moving-GC can now
            // trace `error_classes` through the normal Interpreter root walk
            // while the real realm global is built below; no raw root slots or
            // contributor-facing heap API are needed.
            global_this: self.global_this,
            error_classes,
            realm_intrinsics: realm_intrinsics::RealmIntrinsics::default(),
            regexp_legacy: crate::regexp_legacy::RegExpLegacyState::default(),
            array_iterator_prototype: None,
            map_iterator_prototype: None,
            set_iterator_prototype: None,
            string_iterator_prototype: None,
            regexp_string_iterator_prototype: None,
            iterator_helper_prototype: None,
            wrap_for_valid_iterator_prototype: None,
            template_objects: rustc_hash::FxHashMap::default(),
            realm_context: None,
            module_environments: std::collections::HashMap::new(),
            host_module_env_cache: std::collections::HashMap::new(),
            module_init_closures: std::collections::HashMap::new(),
            global_lexicals: rustc_hash::FxHashMap::default(),
            global_lexical_epoch: 0,
            global_lexical_load_ic: rustc_hash::FxHashMap::default(),
            global_object_load_ic: rustc_hash::FxHashMap::default(),
            module_evaluation_depth: 0,
            module_hoisted: std::collections::HashSet::new(),
            module_resolution_cache: std::collections::HashMap::new(),
            module_records: std::collections::HashMap::new(),
            next_module_async_order: 0,
            deferred_namespaces: std::collections::HashMap::new(),
            module_namespaces: std::collections::HashMap::new(),
            module_resolved_exports: std::collections::HashMap::new(),
            rejection_tracker: crate::promise_rejection::RejectionTracker::default(),
            intl_fallback_symbol: None,
        });
        let result = self.initialize_realm_state(state_index);
        if result.is_err() {
            self.extra_realms.remove(state_index);
        }
        result.map(|()| state_index)
    }

    fn initialize_realm_state(&mut self, state_index: usize) -> Result<(), VmError> {
        // The provisional state is already present in `extra_realms`, but
        // bootstrap helpers receive only `&mut GcHeap`. Register the owning
        // interpreter for the complete initialization so every collection
        // reaches both existing realms and the realm under construction.
        let runtime_roots = otter_gc::ExtraRoots::new(&*self);
        let _runtime_roots_guard = self.gc_heap.register_extra_roots(runtime_roots);
        let global_this = bootstrap::build_global_this(&mut self.gc_heap, &self.well_known_symbols)
            .map_err(|err| self.bootstrap_surface_error(err, "globalThis"))?;
        self.extra_realms[state_index].global_this = global_this;
        crate::intrinsics::symbol::install_symbol_well_knowns_post_bootstrap(
            &mut self.gc_heap,
            self.extra_realms[state_index].global_this,
            &self.well_known_symbols,
        )
        .map_err(|err| self.bootstrap_surface_error(err, "Symbol"))?;
        let global_this = self.extra_realms[state_index].global_this;
        let function_prototype = resolve_ctor_prototype(&mut self.gc_heap, global_this, "Function");
        if let Some(function_prototype) = function_prototype {
            let has_instance = self
                .well_known_symbols
                .get(crate::symbol::WellKnown::HasInstance);
            let mut global_root = Value::object(global_this);
            function_prototype::install_symbol_has_instance(
                &mut self.gc_heap,
                function_prototype,
                has_instance,
                &mut [&mut global_root],
            )
            .map_err(|err| self.bootstrap_surface_error(err, "Function"))?;
            // The installer above allocates. Re-read both objects from the
            // rooted realm graph instead of using pre-safepoint raw handles.
            let global_this = self.extra_realms[state_index].global_this;
            let function_prototype =
                resolve_ctor_prototype(&mut self.gc_heap, global_this, "Function")
                    .ok_or(VmError::InvalidOperand)?;
            if let Some(object_prototype) =
                resolve_ctor_prototype(&mut self.gc_heap, global_this, "Object")
            {
                self.finalize_extra_realm_error_classes(
                    state_index,
                    function_prototype,
                    object_prototype,
                )?;
            }
        }
        let mut realm_intrinsics = realm_intrinsics::RealmIntrinsics::default();
        let global_this = self.extra_realms[state_index].global_this;
        realm_intrinsics.populate(&mut self.gc_heap, global_this);
        self.extra_realms[state_index].realm_intrinsics = realm_intrinsics;
        self.make_namespaces_fast(|interp| interp.extra_realms[state_index].global_this);
        if let Some(iter_proto) = object::get(global_this, &self.gc_heap, "Iterator")
            .and_then(|ctor| {
                if let Some(obj) = ctor.as_object() {
                    object::get(obj, &self.gc_heap, "prototype")
                } else if let Some(native) = ctor.as_native_function() {
                    native
                        .own_property_descriptor(&mut self.gc_heap, "prototype")
                        .ok()
                        .flatten()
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
            let protos =
                crate::intrinsics::iterator::build_builtin_iterator_prototypes_post_bootstrap(
                    &mut self.gc_heap,
                    iter_proto,
                    &self.well_known_symbols,
                )
                .map_err(|err| self.bootstrap_surface_error(err, "Iterator"))?;
            let state = &mut self.extra_realms[state_index];
            state.array_iterator_prototype = Some(protos.array);
            state.map_iterator_prototype = Some(protos.map);
            state.set_iterator_prototype = Some(protos.set);
            state.string_iterator_prototype = Some(protos.string);
            state.regexp_string_iterator_prototype = Some(protos.regexp_string);
            state.iterator_helper_prototype = Some(protos.helper);
            state.wrap_for_valid_iterator_prototype = Some(protos.wrap_for_valid_iterator);
        }
        let global_this = self.extra_realms[state_index].global_this;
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
            self.tag_realm_native_graph(self.global_this);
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
            if !seen.insert(raw.0) {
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
            if let Some(ctor_native) = object::constructor_native(obj, &self.gc_heap)
                .and_then(|value| value.as_native_function())
            {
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

    /// Finish a host realm's native error hierarchy through the interpreter's
    /// high-level handle arena. The realm registry itself already lives in
    /// `extra_realms` and is traced by the normal runtime root walk; every
    /// JS-visible global write resolves its object/value handles after the
    /// preceding allocation.
    fn finalize_extra_realm_error_classes(
        &mut self,
        state_index: usize,
        function_prototype: JsObject,
        object_prototype: JsObject,
    ) -> Result<(), VmError> {
        self.with_handle_scope(|interp, scope| {
            let function_prototype = interp.scoped_value(scope, Value::object(function_prototype));
            let object_prototype = interp.scoped_value(scope, Value::object(object_prototype));
            let error_constructor = interp.scoped_value(
                scope,
                Value::object(
                    interp.extra_realms[state_index]
                        .error_classes
                        .constructor(ErrorKind::Error),
                ),
            );
            let error_prototype = interp.scoped_value(
                scope,
                Value::object(
                    interp.extra_realms[state_index]
                        .error_classes
                        .prototype(ErrorKind::Error),
                ),
            );
            interp.scoped_set_prototype(scope, error_constructor, Some(function_prototype))?;
            interp.scoped_set_prototype(scope, error_prototype, Some(object_prototype))?;
            for kind in [
                ErrorKind::TypeError,
                ErrorKind::RangeError,
                ErrorKind::SyntaxError,
                ErrorKind::ReferenceError,
                ErrorKind::URIError,
                ErrorKind::EvalError,
                ErrorKind::AggregateError,
                ErrorKind::WasmCompileError,
                ErrorKind::WasmLinkError,
                ErrorKind::WasmRuntimeError,
            ] {
                let constructor = interp.scoped_value(
                    scope,
                    Value::object(
                        interp.extra_realms[state_index]
                            .error_classes
                            .constructor(kind),
                    ),
                );
                interp.scoped_set_prototype(scope, constructor, Some(error_constructor))?;
            }
            Ok::<(), VmError>(())
        })?;
        // Cache each instance root before cap enforcement can require an
        // emergency error, as the default realm's finalizer does. Registry
        // slots are traced runtime roots and are reloaded for every kind.
        for &kind in ErrorKind::all() {
            let prototype = self.extra_realms[state_index].error_classes.prototype(kind);
            object::root_for_prototype(
                &mut self.gc_heap,
                Some(prototype),
                object::ShapeState::ORDINARY,
                &mut |_| {},
            )?;
        }
        for (name, kind) in [
            ("Error", ErrorKind::Error),
            ("TypeError", ErrorKind::TypeError),
            ("RangeError", ErrorKind::RangeError),
            ("SyntaxError", ErrorKind::SyntaxError),
            ("ReferenceError", ErrorKind::ReferenceError),
            ("URIError", ErrorKind::URIError),
            ("EvalError", ErrorKind::EvalError),
            ("AggregateError", ErrorKind::AggregateError),
        ] {
            self.with_handle_scope(|interp, scope| {
                let global = interp.scoped_value(
                    scope,
                    Value::object(interp.extra_realms[state_index].global_this),
                );
                let constructor = interp.scoped_value(
                    scope,
                    Value::object(
                        interp.extra_realms[state_index]
                            .error_classes
                            .constructor(kind),
                    ),
                );
                interp.scoped_define_data(
                    scope,
                    global,
                    name,
                    constructor,
                    object::PropertyFlags::new(true, false, true),
                )
            })?;
        }
        // Registry-only namespace intrinsics are not reachable from the
        // global graph before Web installation. Stamp their canonical native
        // call/construct entry too: an unstamped native selects the default
        // realm even when invoked while this additional realm is active.
        let global = self.extra_realms[state_index].global_this;
        for &kind in ErrorKind::all() {
            let constructor = self.extra_realms[state_index]
                .error_classes
                .constructor(kind);
            self.tag_native_value_realm(Value::object(constructor), global);
        }
        Ok(())
    }

    fn tag_native_value_realm(&mut self, value: Value, global: JsObject) {
        if let Some(native) = value.as_native_function() {
            native.set_realm_global(&mut self.gc_heap, Some(global));
        } else if let Some(class) = value.as_class_constructor() {
            self.tag_native_value_realm(class.ctor(&self.gc_heap), global);
        } else if let Some(obj) = value.as_object()
            && let Some(native) =
                object::call_native(obj, &self.gc_heap).and_then(|v| v.as_native_function())
        {
            native.set_realm_global(&mut self.gc_heap, Some(global));
        }
    }

    fn native_data_property(&mut self, native: crate::NativeFunction, name: &str) -> Option<Value> {
        native
            .own_property_descriptor(&mut self.gc_heap, name)
            .ok()
            .flatten()
            .and_then(|desc| match desc.kind {
                object::DescriptorKind::Data { value } => Some(value),
                object::DescriptorKind::Accessor { .. } => None,
            })
    }

    pub(crate) fn iterator_prototype_override_for_state(
        &self,
        state: &IteratorState,
    ) -> Option<Value> {
        state
            .builtin_origin()
            .and_then(|origin| self.active_realm_iterator_prototype_for(origin))
            .map(Value::object)
    }

    pub(crate) fn register_iterator_prototype_override(
        &mut self,
        handle: IteratorHandle,
        prototype: Option<Value>,
    ) {
        // Stamp the override only for iterators minted while a
        // non-default realm is active, mirroring the array policy: a
        // bare iterator then uniquely means "default realm", and
        // resolution routes it through the never-swapped default-realm
        // prototype copies. Same-realm iterators (the overwhelming
        // majority: every for-of / spread / apply drain mints one) stay
        // bare, because unconditionally inserting them into
        // `non_gc_exotic_prototype_overrides` grew a GC-traced map by one
        // entry per iterator ever created: entries never die (the key is a
        // reusable header address), every scavenge re-traced the whole map,
        // and the raytrace benchmark degraded ~200x.
        if !self.active_realm_is_extra {
            return;
        }
        self.set_non_gc_exotic_prototype_override(&Value::iterator(handle), prototype);
    }

    pub(crate) fn current_array_prototype_override(&self) -> Option<Value> {
        self.realm_intrinsics.array_prototype().map(Value::object)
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
            let array = vm
                .handle_arena
                .get(root.index())
                .as_array()
                .expect("rooted array");
            crate::array::set_prototype_override(array, &mut vm.gc_heap, prototype)?;
            // Sidecar allocation can relocate the shell: return the arena's
            // rewritten value, never the raw pre-allocation handle.
            Ok(vm
                .handle_arena
                .get(root.index())
                .as_array()
                .expect("rooted array"))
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
        self.extra_realms
            .iter()
            .find(|realm| realm.id == id.index)
            .map(|realm| realm.global_this)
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
            owner: self.persistent_roots.owner(),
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
        let Some(realm_id) = self.dynamic_import_registry.realm_id(token) else {
            return Ok(None);
        };
        self.with_host_realm_id(realm_id, body).map(Some)
    }

    /// Whether the given identity was issued by this isolate, even if disposed.
    #[must_use]
    pub fn owns_host_realm(&self, realm: crate::HostRealmId) -> bool {
        realm.owner == self.persistent_roots.owner()
    }

    /// Whether an additional host realm is still live in this interpreter.
    #[doc(hidden)]
    #[must_use]
    pub fn has_host_realm(&self, realm: crate::HostRealmId) -> bool {
        self.owns_host_realm(realm) && self.is_live_realm_index(realm.index)
    }

    pub(crate) fn is_live_realm_index(&self, index: u32) -> bool {
        self.active_realm_id == index || self.extra_realms.iter().any(|state| state.id == index)
    }

    /// Stop tracing an additional host realm and invalidate its opaque id.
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
            .extra_realms
            .iter()
            .position(|state| state.id == realm.index)
        else {
            return false;
        };
        self.extra_realms.remove(index);
        true
    }

    /// Run `body` with the realm identified by `global` as the active realm.
    pub fn with_host_realm_global<R>(
        &mut self,
        global: JsObject,
        body: impl FnOnce(&mut Self) -> Result<R, VmError>,
    ) -> Result<R, VmError> {
        if self.global_this == global {
            return body(self);
        }
        let Some(index) = self
            .extra_realms
            .iter()
            .position(|realm| realm.global_this == global)
        else {
            return Err(self.err_type(("unknown host realm global".to_string()).into()));
        };
        // Swap the target realm in and park the previously active realm in
        // the vacated vector slot (with its id — `swap_active_realm_state`
        // carries the identity with the state). The parked realm stays a
        // traced root through `extra_realms`, and a nested switch — an
        // extra-realm frame calling a default-realm builtin — finds it
        // through this same entry point.
        let previous_id = self.active_realm_id;
        let was_extra = self.active_realm_is_extra;
        let mut incoming = Box::new(self.extra_realms.remove(index));
        self.swap_active_realm_state(&mut incoming);
        self.active_realm_is_extra = self.active_realm_id != 0;
        self.extra_realms.insert(index, *incoming);
        let result = body(self);
        let back_index = self
            .extra_realms
            .iter()
            .position(|realm| realm.id == previous_id)
            .expect("parked previous realm stays registered for the switch's extent");
        let mut back = Box::new(self.extra_realms.remove(back_index));
        self.swap_active_realm_state(&mut back);
        self.active_realm_is_extra = was_extra;
        self.extra_realms.insert(back_index, *back);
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
                .extra_realms
                .iter()
                .find(|realm| realm.id == realm_id)
                .map(|realm| realm.global_this)
                .ok_or(VmError::InvalidOperand),
            None => Ok(self.global_this),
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
        let Some(proto) = object::get(self.global_this, &self.gc_heap, name).and_then(|ctor| {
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
        let Some(proto) = object::get(self.global_this, &self.gc_heap, "RegExp").and_then(|ctor| {
            match ctor.as_native_function() {
                Some(native) => self.native_data_property(native, "prototype"),
                None => ctor
                    .as_object()
                    .and_then(|obj| object::get(obj, &self.gc_heap, "prototype")),
            }
        }) else {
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
        self.extra_realms
            .iter()
            .find(|realm| realm.id == 0)
            .map(|realm| realm.global_this)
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
        let global = self
            .extra_realms
            .iter()
            .find(|realm| realm.id == realm_id)
            .map(|realm| realm.global_this)
            .ok_or_else(|| self.err_type(("unknown host realm id".to_string()).into()))?;
        self.with_host_realm_global(global, body)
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
            return self.default_realm_iterator_prototypes[Self::iterator_origin_index(origin)]
                .get();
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
        match origin {
            BuiltinIteratorOrigin::Array => self.array_iterator_prototype.get(),
            BuiltinIteratorOrigin::Map => self.map_iterator_prototype.get(),
            BuiltinIteratorOrigin::Set => self.set_iterator_prototype.get(),
            BuiltinIteratorOrigin::String => self.string_iterator_prototype.get(),
            BuiltinIteratorOrigin::RegExpString => self.regexp_string_iterator_prototype.get(),
            BuiltinIteratorOrigin::Helper => self.iterator_helper_prototype.get(),
            BuiltinIteratorOrigin::WrapForValidIterator => {
                self.wrap_for_valid_iterator_prototype.get()
            }
        }
    }

    /// Index into [`Self::default_realm_iterator_prototypes`].
    fn iterator_origin_index(origin: BuiltinIteratorOrigin) -> usize {
        match origin {
            BuiltinIteratorOrigin::Array => 0,
            BuiltinIteratorOrigin::Map => 1,
            BuiltinIteratorOrigin::Set => 2,
            BuiltinIteratorOrigin::String => 3,
            BuiltinIteratorOrigin::RegExpString => 4,
            BuiltinIteratorOrigin::Helper => 5,
            BuiltinIteratorOrigin::WrapForValidIterator => 6,
        }
    }

    #[cfg(test)]
    pub(crate) fn load_property_ic_count(&self) -> usize {
        self.code_space
            .polymorphic_property_count(property_ic::PropertyIcKind::Load)
    }

    #[cfg(test)]
    pub(crate) fn store_property_ic_count(&self) -> usize {
        self.code_space
            .polymorphic_property_count(property_ic::PropertyIcKind::Store)
    }

    /// Return aggregate property inline-cache counters.
    #[must_use]
    pub fn property_ic_stats(&self) -> property_ic::PropertyIcStats {
        self.code_space.property_ic_stats()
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
        self.jit_compile_queue.set_threads(threads);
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
