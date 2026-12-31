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
//! - Inventory both heap-owned roots and the active interpreter.
//! - Count the entire module record through its collector walk, once per URL.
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
        let roots = crate::gc_trace::HeapRoots::of(&self.gc_heap);
        let cached = &roots.cached;
        let realm = &cached.realm;
        let mut sources = Vec::new();
        let mut push = |name: &'static str, slots: u64| sources.push(RootSource { name, slots });

        push(
            "global_this",
            count_edges(|v| realm.global_this.trace_handle(v)),
        );
        push(
            "realm_intrinsics",
            count_edges(|v| self.realm_intrinsics().trace_roots(v)),
        );
        push(
            "regexp_legacy",
            count_edges(|v| self.cached_roots().realm.regexp_legacy.trace_roots(v)),
        );
        push(
            "extra_realms",
            count_edges(|v| {
                for realm in &roots.parked_realms {
                    realm.trace_roots(v);
                }
            }),
        );
        push(
            "module_records",
            count_edges(|v| {
                for record in realm.module_records.values() {
                    record.trace(v);
                }
            }),
        );
        push(
            "host_module_env_cache",
            count_edges(|v| {
                for env in realm.host_module_env_cache.values() {
                    env.trace_handle(v);
                }
            }),
        );
        push(
            "template_objects",
            count_edges(|v| {
                for value in realm.template_objects.values() {
                    value.trace_handle(v);
                }
            }),
        );
        push(
            "literal_cells",
            count_edges(|v| {
                self.literal_cells()
                    .trace_roots(otter_gc::RootSet::All, &roots.mutator, v)
            }),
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
            "intl_fallback_symbol",
            u64::from(realm.intl_fallback_symbol.is_some()),
        );
        push(
            "typeof_strings",
            count_edges(|v| {
                for value in self.typeof_strings_for_trace() {
                    value.trace_extra(v);
                }
            }),
        );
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
            count_edges(|v| self.compile_shared.trace_lexicals(&roots.mutator, v)),
        );
        push(
            "cold_frames",
            count_edges(|trace| roots.cold_frames.trace_roots(trace)),
        );
        push(
            "microtasks",
            count_edges(|trace| roots.microtasks.trace_roots(trace)),
        );
        push(
            "timer_callbacks",
            count_edges(|trace| cached.timer_callbacks.trace_roots(trace)),
        );
        push(
            "dynamic_import_registry",
            count_edges(|trace| cached.dynamic_import_registry.trace_roots(trace)),
        );
        push("symbol_registry", self.symbol_registry().len() as u64);
        push(
            "well_known_symbols",
            count_edges(|v| self.well_known_symbols().visit_handles(v)),
        );
        push(
            "error_classes",
            count_edges(|v| self.error_classes().trace_gc_roots(v)),
        );
        push(
            "function_user_props",
            count_edges(|v| {
                for obj in cached.function_user_props.values() {
                    obj.trace_handle(v);
                }
            }),
        );
        push(
            "function_prototype_overrides",
            count_edges(|v| {
                for value in cached.function_prototype_overrides.values() {
                    value.trace_extra(v);
                }
            }),
        );
        push(
            "function_prototype_slots",
            count_edges(|v| {
                for (value, _) in cached.function_prototype_slots.values() {
                    value.trace_extra(v);
                }
            }),
        );
        push(
            "iterator_prototypes",
            count_edges(|v| {
                realm.iterator_prototypes.trace(v);
                cached.default_realm_iterator_prototypes.trace(v);
            }),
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
            self.constructor_plans()
                .shapes()
                .chain(cached.arguments_shape_cache.values())
                .filter(|h| !h.is_null())
                .count() as u64,
        );
        push(
            "constructor_layouts",
            cached
                .function_constructor_layouts
                .values()
                .filter(|h| !h.is_null())
                .count() as u64,
        );
        let mut targets = 0;
        cached.property_cache.mark_targets(&mut |_| targets += 1);
        push("store_property_ics", targets);
        let turn = &roots.turn;
        push(
            "pending_throws",
            u64::from(turn.thrown.is_some_and(|v| v.is_cell())),
        );
        push("async_context", u64::from(turn.async_context.is_cell()));
        push(
            "iteration_anchors",
            turn.anchors.iter().filter(|v| v.is_cell()).count() as u64,
        );
        push(
            "rejection_tracker",
            count_edges(|v| realm.rejection_tracker.trace(v)),
        );
        push(
            "native_jit_activations",
            count_edges(|trace| self.trace_native_jit_activations(trace)),
        );

        push(
            "pending_jit_compilations",
            count_edges(|trace| self.jit_compile_queue().trace_roots(trace)),
        );

        RootCensus { sources }
    }
}
