//! Function-id liveness census for reclaimable code chunks.
//!
//! Code values store dense `u32` ids rather than owning their linked chunk.
//! At a between-turn safepoint this module walks every live GC payload that can
//! carry such an id and the isolate-owned queues/root stores outside the heap.
//! Candidate ranges are allocated before the walk; the visitor only flips
//! pre-existing bits and never allocates.
//!
//! # Contents
//!
//! - [`CandidateLiveness`] — allocation-free marking over selected ranges.
//! - [`census_candidate_ids`] — heap and isolate-root census entry point.
//! - [`visit_value`] — shared immediate-function-id decoder.
//!
//! # Invariants
//!
//! - The caller has completed a full collection and runs between JavaScript
//!   turns with no materialized or native activation.
//! - The directory supplies disjoint ranges in base order. Only after the
//!   census are the marks ordered for eviction, largest payload first.
//! - Census callbacks do not allocate, execute JavaScript, or mutate the heap.
//! - The heap is walked once. Page pins lend objects, contexts and closures
//!   with all their initialized words, including extensions and captures.
//! - Retained [`crate::ExecutionContext`] ownership is proved separately by
//!   the code-space payload `Arc`; timers, realm contexts, parked dynamic
//!   imports, and other queued work therefore block physical reclamation even
//!   when they carry no bare id visible to this visitor.
//! - A live context reports its descriptor-owning function id, so the scope
//!   table that names its slots outlives every context of the chunk.
//! - JIT entries, feedback, function-keyed caches, and diagnostic frame ids are
//!   non-owning metadata. Eviction invalidates or purges the executable tables
//!   before tombstoning; diagnostics retain copied names and spans rather than
//!   keeping source payloads alive.
//!
//! # See also
//!
//! - [`crate::code_space`]
//! - [`crate::native_census`]

use crate::code_space::ChunkEvictionCandidate;

/// Pair each directory range with its mark. Only these references and
/// marks move when selecting the largest payloads for eviction.
struct CandidateLiveness<'a> {
    marks: Vec<(&'a ChunkEvictionCandidate, bool)>,
}

impl<'a> CandidateLiveness<'a> {
    fn new(candidates: &'a [ChunkEvictionCandidate]) -> Self {
        Self {
            marks: candidates
                .iter()
                .map(|candidate| (candidate, false))
                .collect(),
        }
    }

    fn index(&self, id: u32) -> Option<usize> {
        self.marks
            .partition_point(|(candidate, _)| candidate.function_base <= id)
            .checked_sub(1)
            .filter(|&i| id < self.marks[i].0.function_end())
    }

    fn mark(&mut self, function_id: u32) {
        if let Some(index) = self.index(function_id) {
            self.marks[index].1 = true;
        }
    }

    /// Keep every lazy body alive whose creating chunk is: live as a
    /// candidate, or not a candidate at all and still linked.
    ///
    /// A body's function 0 runs under its record's id, so closures and
    /// contexts of it mark the creating chunk, not the body. A record's id
    /// lies below its body's range, so one pass in base order sees each
    /// creator settled before its bodies.
    fn keep_bodies_of_live_creators(&mut self, space: &crate::code_space::CodeSpace) {
        for index in 0..self.marks.len() {
            let Some(alias) = self.marks[index].0.alias else {
                continue;
            };
            let creator_live = match self.index(alias) {
                Some(creator) => self.marks[creator].1,
                None => space.is_linked(alias),
            };
            self.marks[index].1 |= creator_live;
        }
    }

    fn into_eviction_order(mut self) -> impl Iterator<Item = (ChunkEvictionCandidate, bool)> + 'a {
        self.marks.sort_unstable_by_key(|(candidate, _)| {
            (
                std::cmp::Reverse(candidate.retained_bytes),
                candidate.function_base,
            )
        });
        self.marks
            .into_iter()
            .map(|(&candidate, live)| (candidate, live))
    }
}

/// Mark an immediate bytecode-function value. Heap-backed closures are visited
/// through their [`crate::closure::JsClosureBody`] payload.
#[inline]
pub(crate) fn visit_value(value: &crate::Value, visitor: &mut dyn FnMut(u32)) {
    if let Some(function_id) = value.as_function() {
        visitor(function_id);
    }
}

impl crate::Interpreter {
    fn visit_root_function_ids(&self, visitor: &mut dyn FnMut(u32)) {
        let roots = crate::gc_trace::HeapRoots::of(&self.gc_heap);
        let cached = &roots.cached;
        for realm in
            std::iter::once(&cached.realm).chain(roots.parked_realms.iter().map(|r| &r.cached))
        {
            realm.rejection_tracker.visit_function_ids(visitor);
            for error in realm
                .module_records
                .values()
                .filter_map(|record| record.error())
            {
                visit_value(&error, visitor);
            }
        }
        self.handle_arena.visit_function_ids(visitor);
        roots.persistent.visit_function_ids(visitor);
        for table in &roots.pending {
            for value in table.values() {
                visit_value(value, visitor);
            }
        }
        roots.microtasks.visit_function_ids(visitor);
        cached.timer_callbacks.visit_function_ids(visitor);
        for value in cached
            .function_prototype_overrides
            .values()
            .chain(cached.function_prototype_slots.values().map(|slot| &slot.0))
        {
            visit_value(&value.get(), visitor);
        }
        for value in roots.turn.values() {
            visit_value(value, visitor);
        }
    }
}

/// Mark live IDs and return candidates in eviction order with their marks.
pub(crate) fn census_candidate_ids<'a>(
    interpreter: &crate::Interpreter,
    candidates: &'a [ChunkEvictionCandidate],
) -> impl Iterator<Item = (ChunkEvictionCandidate, bool)> + 'a {
    let mut liveness = CandidateLiveness::new(candidates);
    if !candidates.is_empty() {
        let mut visit = |function_id| liveness.mark(function_id);
        // One walk of the pages; every body that can carry a function id is
        // dispatched by its type tag.
        interpreter.gc_heap.for_each_live_body(|_, body| {
            macro_rules! dispatch {
                ($($body:ty),* $(,)?) => {
                    $(
                        if let Some(body) = body.downcast::<$body>() {
                            body.visit_function_ids(&mut visit);
                            return;
                        }
                    )*
                };
            }
            let words = if let Some((_, slots)) = body.downcast_words::<crate::object::ObjectBody>()
            {
                Some(slots)
            } else if let Some((context, slots)) =
                body.downcast_words::<crate::context::ContextBody>()
            {
                visit(context.scope_function_id);
                visit_value(&context.parent, &mut visit);
                Some(slots)
            } else if let Some((closure, slots)) =
                body.downcast_words::<crate::closure::JsClosureBody>()
            {
                visit(closure.call_header.function_id);
                visit_value(&closure.call_header.context, &mut visit);
                Some(slots)
            } else {
                None
            };
            if let Some(words) = words {
                for &bits in words {
                    visit_value(&crate::Value::from_abi_bits(bits), &mut visit);
                }
                return;
            }
            if crate::object::slot_slab::visit_function_ids(body, &mut visit)
                || crate::object::symbol_table::visit_function_ids(body, &mut visit)
                || crate::value_slab::visit_function_ids(body, &mut visit)
                || crate::array::elements::visit_function_ids(body, &mut visit)
                || crate::collections::weak_table::visit_function_ids(body, &mut visit)
            {
                return;
            }
            dispatch!(
                crate::object::ShapeBody,
                crate::object::ExoticSlots,
                crate::object::AccessorCellBody,
                crate::closure_construct::ClosureRareBody,
                crate::constructor_layout::ConstructorLayoutBody,
                crate::array::ArrayExoticSlots,
                crate::collections::table::OrderedTableBody<crate::collections::MapEntry>,
                crate::collections::table::OrderedTableBody<crate::collections::SetEntry>,
                crate::collections::MapBody,
                crate::collections::SetBody,
                crate::collections::WeakMapBody,
                crate::collections::WeakSetBody,
                crate::upvalue::UpvalueCellBody,
                crate::eval_env::EvalExtensionBody,
                crate::bound_function::BoundFunctionBody,
                crate::class_constructor::ClassConstructorBody,
                crate::generator::GeneratorBody,
                crate::generator::ParkedFrameBody,
                crate::promise::PromiseBody,
                crate::proxy::ProxyBodyGc,
                crate::proxy::PrivateSlotsBody,
                crate::iterator_state::IteratorBody,
                crate::native_function::NativeFunctionBody,
                crate::regexp::JsRegExpBody,
                crate::weak_refs::WeakRefBody,
                crate::weak_refs::FinalizationRegistryBody,
                crate::binary::array_buffer::LocalArrayBufferBodyGc,
                crate::binary::array_buffer::SharedArrayBufferBodyGc,
                crate::binary::data_view::DataViewBodyGc,
                crate::binary::typed_array::TypedArrayBodyGc,
                crate::intl::payload::IntlBody,
            );
        });

        interpreter.visit_root_function_ids(&mut visit);
    }
    liveness.keep_bodies_of_live_creators(interpreter.code_space());
    liveness.into_eviction_order()
}
