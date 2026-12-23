//! Central GC root walker.
//!
//! Full marking receives pinned cache edges by value. Moving collections
//! walk only the word maps whose entries can require forwarding.
//!
//! # Contents
//!
//! - [`RuntimeState`] — borrowed view over an
//!   [`crate::Interpreter`].
//! - [`RuntimeState::trace_roots`] — root-set enumeration.
//!
//! # Invariants
//!
//! - The walker must not allocate against the GC heap.
//! - The walker runs under the same STW pause that the GC
//!   relies on.
//! - The walker visits every root listed in §4.2 of the GC
//!   architecture plan: globals, intrinsics, module envs,
//!   active call frames, parked async / generator frames,
//!   microtask queue, dynamic-import registry, module error
//!   cache, symbol registry, error-class registry,
//!   function-user-prop bag.
//! - A scavenge ([`otter_gc::RootSet::Young`]) skips hidden-class tables and
//!   immutable literal cells proven old before collection. The
//!   canonical key strings are the heap's own roots
//!   ([`crate::isolate_names`]).
//!
//! # See also
//!
//! - GC architecture plan §4.2 (root sources), §4.3
//!   (pseudocode).
//! - `crate::constructor_layout` for exact strong owner/ticket roots.

#![forbid(unsafe_code)]

use crate::Interpreter;
use crate::gc_trace::GcRootVisitor;
use otter_gc::RootSet;

/// Borrowed view over an [`Interpreter`] used by the GC root
/// walker. Holds no state of its own; the lifetime is tied to
/// the borrow handed to [`Self::new`].
pub(crate) struct RuntimeState<'a> {
    interp: &'a Interpreter,
}

impl<'a> RuntimeState<'a> {
    /// Build a walker view over `interp`. Construction is free —
    /// `RuntimeState` only holds a reference.
    #[must_use]
    pub(crate) fn new(interp: &'a Interpreter) -> Self {
        Self { interp }
    }

    /// A pinned cache can keep objects alive but has no relocation homes.
    pub(crate) fn trace_roots(&self, trace: &mut otter_gc::RootTrace<'_>) {
        if let otter_gc::RootTrace::Mark(mark) = trace {
            self.mark_pinned(*mark);
        }
        crate::root_words::RootWords::Interpreter(self.interp).trace(trace);
    }

    fn mark_pinned(&self, mark: &mut dyn FnMut(otter_gc::GcEdge)) {
        use otter_gc::GcEdge;

        let vm = self.interp;
        vm.mark_layout_shapes(mark);
        vm.simple_constructor_shapes_for_trace()
            .copied()
            .filter_map(GcEdge::from_gc)
            .for_each(&mut *mark);
        vm.array_boilerplates_for_trace()
            .copied()
            .filter_map(GcEdge::from_gc)
            .for_each(&mut *mark);
        vm.regexp_pattern_cells_for_trace()
            .copied()
            .filter_map(GcEdge::from_gc)
            .for_each(&mut *mark);
        vm.function_constructor_layouts_for_trace()
            .copied()
            .filter_map(GcEdge::from_gc)
            .for_each(&mut *mark);
        vm.property_cache.mark_targets(mark);
    }

    /// Walk the remaining VM-owned words under the collector pause.
    ///
    /// Per §4.2, roots are:
    /// - shared `globalThis` object;
    /// - realm intrinsic prototypes;
    /// - the active realm's legacy RegExp statics;
    /// - module-environment registry;
    /// - active call frames (locals + register window +
    ///   accumulator + `this` + bytecode-module reference);
    /// - parked async / generator frames in promise reactions;
    /// - microtask queue;
    /// - dynamic-import registry and module evaluation error cache;
    /// - symbol registry + well-known symbols;
    /// - error-class registry;
    /// - function-user-prop bag;
    /// - pending generator / uncaught throw side-channels.
    ///
    /// For [`RootSet::Young`], hidden-class tables and promoted immutable
    /// literal cells are skipped: a scavenge neither moves nor frees old cells.
    pub(crate) fn walk_words(&self, roots: RootSet, visitor: &mut GcRootVisitor<'_>) {
        let interp = self.interp;
        // 1) Shared globalThis.
        interp.global_this.trace_handle(visitor);
        // 1b) Cached realm intrinsic prototypes.
        interp.realm_intrinsics().trace_roots(visitor);
        // 1c) The active realm's legacy RegExp statics hold the last subject;
        // a parked realm's copy is traced with the rest of that realm.
        interp.regexp_legacy.trace_roots(visitor);
        for realm in interp.extra_realms_for_trace() {
            realm.trace_roots(visitor);
        }
        // 2) Module environments.
        for env in interp.module_environments_for_trace() {
            env.trace_handle(visitor);
        }
        // 2a) Host-installed builtin module namespaces — cached across
        // program runs, so not covered by the per-run registry above.
        for env in interp.host_module_envs_for_trace() {
            env.trace_handle(visitor);
        }
        // 2b) Persistent module-init SELF closures (their contexts are the
        // module environment records shared between link and eval phases).
        for closure in interp.module_init_closures_for_trace() {
            closure.trace(visitor);
        }
        // 2b-ter) Template-object realm cache (§13.2.8.4).
        for value in interp.template_objects_for_trace() {
            value.trace_handle(visitor);
        }
        // String and BigInt literals materialized from bytecode constant pools.
        // Immutable primitives can be reused across executions, but the cached
        // handles must move with the heap.
        interp.trace_literal_cells(roots, visitor);
        // Cached small-integer decimal strings (`SmallStrings`-style). Immutable
        // shared handles that must move with the heap.
        for value in interp.number_strings_for_trace() {
            value.trace(visitor);
        }
        // 2b-quater) Shared scope-handle arena — native value-building and
        // serializer scratch roots.
        // Every collection that can run while a native call holds handles must
        // trace these, or a parked handle goes stale across a move. The
        // registered Interpreter provider reaches this arena lazily.
        interp.handle_arena_trace(visitor);
        // 2b-quinquies) Host-resource persistent roots.
        interp.persistent_roots_for_trace().trace_gc_slots(visitor);
        // 2c) Global declarative-record cells (§9.1.1.4 script
        // top-level lexical bindings).
        for slot in interp
            .global_lexicals_for_trace()
            .chain(interp.global_lexical_load_ic_for_trace())
        {
            slot.trace_handle(visitor);
        }
        for ns in interp.module_namespaces_for_trace() {
            ns.trace_handle(visitor);
        }
        for value in interp.module_errors_for_trace() {
            value.trace(visitor);
        }
        for promise in interp.module_async_init_promises_for_trace() {
            promise.trace_handle(visitor);
        }
        // The pool belongs to the interpreter. Nested turns share it,
        // so visit it once through the deduplicated interpreter source.
        interp.cold_frames().trace_all(visitor);
        // 3) Microtask queue.
        interp.microtasks().trace_gc_slots(visitor);
        // 3b) Timer callbacks waiting on host-side fire.
        interp.timer_callbacks().trace_gc_slots(visitor);
        // 3c) Pending dynamic-import promises waiting on host load.
        interp.dynamic_import_registry().trace_gc_slots(visitor);
        // 4) Symbol registry + well-known table.
        interp.symbol_registry_for_trace().trace_slots(visitor);
        if let Some(symbol) = &interp.intl_fallback_symbol {
            symbol.trace_handle(visitor);
        }
        for value in interp.typeof_strings_for_trace() {
            value.trace(visitor);
        }
        interp.well_known_symbols_for_trace().visit_handles(visitor);
        // 5) Error-class registry.
        interp.error_classes_for_trace().trace_gc_roots(visitor);
        // 6) Function user-property bag.
        for obj in interp.function_user_props_for_trace() {
            obj.trace_handle(visitor);
        }
        for value in interp.function_prototype_overrides_for_trace() {
            value.trace(visitor);
        }
        for value in interp.function_prototype_slots_for_trace() {
            value.trace(visitor);
        }
        interp.trace_iterator_prototypes(visitor);
        interp.trace_function_kind_roots(visitor);
        // 7) Hidden-class layout and constructor caches. The heap's isolate
        // data roots current-turn pins and canonical key strings itself; its
        // identity and transition tables are weak.

        interp.trace_compiled_shapes(visitor, roots);
        // 8) Pending throw side-channels retain arbitrary JS values. They are
        //    roots even while no frame or job queue references the thrown
        //    value, and a moving collection must rewrite their slots in place.
        if let Some(value) = interp.pending_uncaught_throw.as_ref() {
            value.trace(visitor);
        }
        if let Some(value) = interp.completed_activation_result.as_ref() {
            value.trace(visitor);
        }
        // 8a) The async context is reachable only from here between jobs, and a
        //     moving collection must rewrite it in place.
        interp.async_context.trace(visitor);
        // 8b) Iteration-anchor stack — handles for in-flight
        //     iterator drains live here so a GC triggered inside a
        //     user `next` body cannot reclaim them. See
        //     [`Interpreter::push_iteration_anchor`].
        for value in interp.iteration_anchors_for_trace() {
            value.trace(visitor);
        }
        // 8c) Promise-rejection tracker: rejected promises awaiting the
        //     unhandled-rejection checkpoint are roots until reported.
        interp.rejection_tracker_for_trace().trace(visitor);
        // Native activation windows, actuals and frame fields share one
        // published chain across interpreter and compiled execution.
        interp.trace_native_jit_activations(visitor);
    }
}
