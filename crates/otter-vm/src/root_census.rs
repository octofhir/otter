//! What a finished build leaves in the interpreter's root sources.
//!
//! The runtime walker and heap-owned arenas report live edges. The census
//! groups these edges by owner to check snapshot coverage.
//!
//! A snapshot needs the inventory. Restoring a captured heap only
//! produces a working isolate if every root source that the build filled
//! is put back, and the way to know which those are is to count them on a
//! real build rather than reason about the code. Sources that come out
//! empty need no representation in a snapshot at all — which is most of
//! them, because module state, microtasks, timers, pending throws and JIT
//! bookkeeping all start life after the build ends.
//!
//! # Contents
//!
//! - [`RootSource`] — one named root source and how much it holds.
//! - [`RootCensus`] — every source, with the non-empty ones separated.
//! - [`Interpreter::root_census`] — take one.
//!
//! # Invariants
//!
//! - Every source [`crate::runtime_state`] walks appears here, so a new
//!   root source shows up in the inventory as soon as it is traced.
//! - Counts reflect live strong edges. The fixed snapshot walk separately
//!   includes empty positions to preserve the restore layout.
//!
//! # See also
//!
//! - [`otter_gc::census`] — the heap side of the same question.
//! - [`otter_gc::heap_image`] — what a captured old generation contains.

#![forbid(unsafe_code)]

use crate::Interpreter;

/// One root source and the number of slots it currently holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RootSource {
    /// Field or subsystem the slots belong to.
    pub name: &'static str,
    /// Slots the root walker would visit here.
    pub slots: u64,
}

/// Inventory of every root source after a build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootCensus {
    /// Every source, in walk order.
    pub sources: Vec<RootSource>,
}

impl RootCensus {
    /// Sources holding at least one slot — the set a snapshot must
    /// reproduce.
    #[must_use]
    pub fn occupied(&self) -> Vec<RootSource> {
        self.sources
            .iter()
            .copied()
            .filter(|s| s.slots > 0)
            .collect()
    }

    /// Total slots across every source.
    #[must_use]
    pub fn total_slots(&self) -> u64 {
        self.sources.iter().map(|s| s.slots).sum()
    }

    /// Render as a deterministic text table: occupied sources first, then
    /// a single line naming the empty ones.
    #[must_use]
    pub fn render_text(&self) -> String {
        use std::fmt::Write as _;
        let mut out = String::with_capacity(1024);
        let occupied = self.occupied();
        let _ = writeln!(
            out,
            "; root sources — {} of {} occupied, {} slots total",
            occupied.len(),
            self.sources.len(),
            self.total_slots(),
        );
        for source in &occupied {
            let _ = writeln!(out, "  {:>8}  {}", source.slots, source.name);
        }
        let empty: Vec<&str> = self
            .sources
            .iter()
            .filter(|s| s.slots == 0)
            .map(|s| s.name)
            .collect();
        if !empty.is_empty() {
            let _ = writeln!(out, "  empty: {}", empty.join(", "));
        }
        out
    }
}

/// Count actual edges, excluding immediate values and cleared slots.
fn count_edges(visit: impl FnOnce(&mut otter_gc::RootTrace<'_>)) -> u64 {
    let mut edges = 0;
    visit(&mut otter_gc::RootTrace::Mark(&mut |_| edges += 1));
    edges
}

impl Interpreter {
    /// Inventory every root source this isolate holds.
    ///
    /// Runs the same per-source walks the collector does, counting rather
    /// than tracing, so it observes exactly what a snapshot would have to
    /// reproduce.
    #[must_use]
    pub fn root_census(&self) -> RootCensus {
        let mut sources = Vec::new();
        let mut push = |name: &'static str, slots: u64| sources.push(RootSource { name, slots });

        push(
            "global_this",
            count_edges(|v| self.global_this.trace_handle(v)),
        );
        push(
            "realm_intrinsics",
            count_edges(|v| self.realm_intrinsics().trace_roots(v)),
        );
        push(
            "regexp_legacy",
            count_edges(|v| self.regexp_legacy.trace_roots(v)),
        );
        push(
            "extra_realms",
            count_edges(|v| {
                for realm in self.extra_realms_for_trace() {
                    realm.trace_roots(v);
                }
            }),
        );
        push(
            "module_environments",
            count_edges(|v| {
                for env in self.module_environments_for_trace() {
                    env.trace_handle(v);
                }
            }),
        );
        push(
            "host_module_env_cache",
            count_edges(|v| {
                for env in self.host_module_envs_for_trace() {
                    env.trace_handle(v);
                }
            }),
        );
        push(
            "module_init_closures",
            count_edges(|v| {
                for closure in self.module_init_closures_for_trace() {
                    closure.trace_extra(v);
                }
            }),
        );
        push(
            "template_objects",
            count_edges(|v| {
                for value in self.template_objects_for_trace() {
                    value.trace_handle(v);
                }
            }),
        );
        push(
            "literal_cells",
            count_edges(|v| self.trace_literal_cells(otter_gc::RootSet::All, v)),
        );
        push(
            "number_strings",
            count_edges(|v| {
                for value in self.number_strings_for_trace() {
                    value.trace_extra(v);
                }
            }),
        );
        push(
            "typeof_strings",
            count_edges(|v| {
                for value in self.typeof_strings_for_trace() {
                    value.trace_extra(v);
                }
            }),
        );
        let roots = crate::gc_trace::HeapRoots::of(&self.gc_heap);
        let mut locals = 0;
        if let Some(buffer) = &roots.locals {
            otter_gc::RootStorage::mark(buffer, &mut |_| locals += 1);
        }
        push("handle_arena", locals);
        let mut persistent = 0;
        otter_gc::RootStorage::mark(&roots.persistent, &mut |_| persistent += 1);
        push("persistent_roots", persistent);
        let mut pending = 0;
        for table in &roots.pending {
            otter_gc::RootStorage::mark(table, &mut |_| pending += 1);
        }
        push("pending_values", pending);
        push(
            "global_lexicals",
            count_edges(|v| {
                for slot in self.global_lexicals_for_trace() {
                    slot.trace_handle(v);
                }
            }),
        );
        push(
            "global_lexical_load_ic",
            count_edges(|v| {
                for slot in self.global_lexical_load_ic_for_trace() {
                    slot.trace_handle(v);
                }
            }),
        );
        push(
            "module_namespaces",
            count_edges(|v| {
                for ns in self.module_namespaces_for_trace() {
                    ns.trace_handle(v);
                }
            }),
        );
        push(
            "module_errors",
            count_edges(|v| {
                for value in self.module_errors_for_trace() {
                    value.trace_extra(v);
                }
            }),
        );
        push(
            "module_async_init_promises",
            count_edges(|v| {
                for promise in self.module_async_init_promises_for_trace() {
                    promise.trace_handle(v);
                }
            }),
        );
        push(
            "cold_frames",
            count_edges(|trace| self.cold_frames().trace_roots(trace)),
        );
        push(
            "microtasks",
            count_edges(|trace| self.microtasks().trace_roots(trace)),
        );
        push(
            "timer_callbacks",
            count_edges(|trace| self.timer_callbacks().trace_roots(trace)),
        );
        push(
            "dynamic_import_registry",
            count_edges(|trace| self.dynamic_import_registry().trace_roots(trace)),
        );
        push(
            "symbol_registry",
            count_edges(|v| self.symbol_registry_for_trace().trace_roots(v)),
        );
        push(
            "well_known_symbols",
            count_edges(|v| self.well_known_symbols_for_trace().visit_handles(v)),
        );
        push(
            "error_classes",
            count_edges(|v| self.error_classes_for_trace().trace_gc_roots(v)),
        );
        push(
            "function_user_props",
            count_edges(|v| {
                for obj in self.function_user_props_for_trace() {
                    obj.trace_handle(v);
                }
            }),
        );
        push(
            "function_prototype_overrides",
            count_edges(|v| {
                for value in self.function_prototype_overrides_for_trace() {
                    value.trace_extra(v);
                }
            }),
        );
        push(
            "function_prototype_slots",
            count_edges(|v| {
                for value in self.function_prototype_slots_for_trace() {
                    value.trace_extra(v);
                }
            }),
        );
        push(
            "iterator_prototypes",
            count_edges(|v| self.trace_iterator_prototypes(v)),
        );
        push(
            "function_kind_prototypes",
            count_edges(|v| self.trace_function_kind_roots(v)),
        );
        let mut pins = 0;
        crate::isolate_names::IsolateNames::of(&self.gc_heap)
            .shapes()
            .trace_roots(&mut |_| pins += 1);
        push("shape_runtime", pins);
        push(
            "simple_constructor_shapes",
            self.simple_constructor_shapes_for_trace()
                .filter(|h| !h.is_null())
                .count() as u64,
        );
        push(
            "constructor_layouts",
            self.function_constructor_layouts_for_trace()
                .filter(|h| !h.is_null())
                .count() as u64,
        );
        let mut targets = 0;
        self.property_cache.mark_targets(&mut |_| targets += 1);
        push("store_property_ics", targets);
        push(
            "pending_throws",
            count_edges(|v| {
                if let Some(value) = self.pending_uncaught_throw.as_ref() {
                    value.trace_extra(v);
                }
            }),
        );
        push(
            "iteration_anchors",
            count_edges(|v| {
                for value in self.iteration_anchors_for_trace() {
                    value.trace_extra(v);
                }
            }),
        );
        push(
            "rejection_tracker",
            count_edges(|v| self.rejection_tracker_for_trace().trace(v)),
        );
        push(
            "native_jit_activations",
            count_edges(|trace| self.trace_native_jit_activations(trace)),
        );

        RootCensus { sources }
    }
}
