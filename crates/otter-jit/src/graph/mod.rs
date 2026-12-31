//! The graph tier: the optimizing compiler that builds an SSA graph straight
//! from bytecode and feedback, plans canonical spill homes over live intervals, and
//! emits machine code on those registers.
//!
//! # Contents
//! - [`bytecode`] — blocks, loops and register liveness of the bytecode.
//! - [`ir`] — the node vocabulary and graph arena.
//! - [`builder`] — the abstract interpreter turning bytecode and feedback
//!   into the graph.
//! - [`feedback`] — the snapshot's per-site feedback as speculation.
//! - [`arguments`] — identity and actual-count recovery after body inlining.
//! - [`tail_calls`] — bounded-stack checks on the final return path.
//! - [`phi_repr`] — unboxed int32 phis.
//! - [`range`] — int32 ranges dropping overflow and `-0` checks.
//! - `division` — signed int32 division by a constant as a multiply-high.
//! - [`truncation`] — wrapping int32 additions under truncating uses.
//! - [`effects`] — abstract heaps each node reads and writes.
//! - `verify` — checked SSA and control-flow validation after every transformation.
//! - [`dominators`] — immediate dominators of the block graph.
//! - [`licm`] — loop-invariant checks and loads run once before their loop.
//! - [`redundancy`] — a value, load or check a dominating equivalent already
//!   produced over unchanged memory is that node.
//! - [`value_facts`] — immutable value types at definitions, guarded uses and joins.
//! - [`fold`] — constant int32 nodes, branches on constants and branches
//!   below one edge of the same test; the blocks only a folded branch's dead
//!   edge reached leave the graph.
//! - `branch_fold` — truthiness branches test the value under `!` and
//!   ToBoolean.
//! - `branch_thread` — branches on a merged boolean take the merged edges
//!   directly.
//! - `straighten` — a block entered only by its predecessor's jump joins
//!   that predecessor.
//! - `select` — diamonds that only pick a value become selects.
//! - `dependency_checks` — stability and field-summary proofs become code
//!   dependencies with one flag test per effect region.
//! - `typed_compare_loop` — bounded byte comparison and accumulation packets.
//! - `typed_zero_loop` and `affine_loop` — counted steps bounded by the poll.
//! - `word_phi` — carry low bits alongside an observable unsigned Number.
//! - `regexp_captures` — nonescaping exec results reduced to UTF-16 lengths.
//! - `shifted_int` — select shifted operands without standalone values.
//! - [`regalloc`] — live intervals, canonical homes and register assignment.
//! - [`registers`] — backend-supplied physical ownership and fixed call words.
//! - [`frame`] / [`emission`] — shared canonical geometry and finalized output.
//! - [`liveness`] — control-flow liveness of SSA and frame-state values.
//! - [`metadata`] — shared source attribution, safepoint and property-cell plans.
//! - [`call`] — typed operands of committed collecting runtime calls.
//! - [`native_leaf`] — pure explicit-receiver declaration admission.
//! - [`dump`] — complete constant declarations and block listings for artifacts.
//! - [`moves`] — parallel edge and exit assignments for each target encoder.
//! - `arm64` / `x86_64` — target-native instruction encoders.
//! - [`compile`] — the pipeline from snapshot to code bytes.
//! - Captured inline diagnostics describe the canonical bodies actually
//!   spliced into the completed graph, including nested source attribution.
//! - Finalized cell requirements include emitted references and the context
//!   owners needed by the accepted graph's validity dependencies.
//! - Cooperative cancellation checkpoints separate whole compilation phases.
//!
//! # Invariants
//! - An instruction without a specialized form runs through its baseline
//!   operation on the frame window, and one that cannot run in optimized
//!   code leaves through an unconditional deopt. Optional compilation can
//!   decline a frame that exceeds the native metadata's representation.
//! - Speculation always branches straight to an eager deopt exit that
//!   rebuilds the interpreter frame before the failed instruction.
//! - Graph construction, optimization and both encoders use safe Rust.
//!   Only native execution fixtures can cross the machine-entry boundary.
//! - Backend contracts exclude pinned and emitter scratch registers from
//!   allocation. Nodes declare every other register they need.
//! - A closure-context dependency retains its context even when slot folding
//!   removes the context load; collection cannot invalidate an active proof.
//! - Cancellation drops all local output before publication. A running phase
//!   finishes before observing a cancellation request.
//!
//! # See also
//! - `otter_vm::deopt` — the frame-state recipe the exits produce.
//! - [`crate::template`] — the baseline tier whose operations generic nodes
//!   reuse.

#![cfg_attr(not(test), forbid(unsafe_code))]
#![cfg_attr(test, deny(unsafe_code))]

mod affine_loop;
mod allocation_groups;
mod arguments;
#[cfg(target_arch = "aarch64")]
pub(crate) mod arm64;
mod array_char_codes;
mod array_literals;
mod array_mutation;
mod backedge_fuel;
mod backedge_fuel_regions;
mod branch_fold;
mod branch_thread;
pub(crate) mod builder;
pub(crate) mod bytecode;
pub(crate) mod call;
mod checked_element_load;
mod closure_sinking;
mod dead_values;
mod dependency_checks;
#[cfg_attr(not(target_arch = "aarch64"), allow(dead_code))]
mod division;
pub(crate) mod dominators;
mod dump;
pub(crate) mod effects;
mod element_alias;
pub(crate) mod emission;
pub(crate) mod escape;
mod exact_integer_arithmetic;
pub(crate) mod feedback;
mod field_bits;
#[cfg(test)]
mod field_fixture;
mod field_joins;
mod field_store_selection;
mod fold;
pub(crate) mod frame;
mod inline_plan;
pub(crate) mod ir;
pub(crate) mod keyed_indices;
mod licm;
pub(crate) mod liveness;
mod loop_element_ranges;
mod loop_string_append;
pub(crate) mod metadata;
pub(crate) mod moves;
mod named_store;
mod native_leaf;
mod node_set;
mod osr_phi_types;
mod packed_append;
pub(crate) mod phi_repr;
mod range;
mod receiver_admission;
mod receiver_exit;
mod receiver_group;
mod receiver_numbers;
mod receiver_state;
#[cfg(test)]
mod receiver_state_tests;
mod recipes;
mod redundancy;
pub(crate) mod regalloc;
mod regexp_captures;
mod regexp_deletions;
pub(crate) mod registers;
mod select;
mod shifted_int;
mod straighten;
mod string_dispatch;
mod string_values;
mod tail_calls;
pub(crate) mod truncation;
mod typed_compare_loop;
mod typed_copy_loop;
mod typed_views;
mod typed_zero_loop;
mod value_facts;
#[cfg(any(debug_assertions, test))]
mod verify;
mod word_phi;
mod write_barriers;
#[cfg(target_arch = "x86_64")]
pub(crate) mod x86_64;

use otter_vm::deopt::{DeoptExitDescriptor, DeoptRuntime, DeoptTable, FrameState};
use otter_vm::{JitCompileCancellation, JitCompileSnapshot};

use crate::optimizing::{CompileFailure, OptimizedCode, OptimizedMetadata, check_cancellation};
use crate::{CompiledCode, Unsupported};

/// Bounded inline prototype traversal before committed runtime completion.
pub(crate) const INSTANCEOF_CHAIN_BOUND: u32 = 32;

/// Estimate the ±32 KiB reach of near `tbz`/`tbnz` exits at about forty
/// bytes per scheduled operation. Relocation remains the definitive check.
#[cfg(target_arch = "aarch64")]
const FAR_BODY_NODES: usize = 800;

/// Per-PC facts the builder takes from the baseline tier's plan.
#[derive(Debug, Clone)]
pub(crate) struct BaselineSupport {
    /// `true` when the baseline tier emits the instruction at this PC.
    pub(crate) supported: Vec<bool>,
}

impl BaselineSupport {
    /// Whether the instruction at `pc` has a baseline operation.
    pub(crate) fn has_operation(&self, pc: u32) -> bool {
        self.supported.get(pc as usize).copied().unwrap_or(false)
    }

    pub(crate) fn of(plan: &crate::template::TemplatePlan, view: &JitCompileSnapshot) -> Self {
        let mut supported = vec![true; view.instructions.len()];
        for instruction in &plan.instructions {
            if matches!(instruction.op, crate::template::TemplateOp::UnsupportedBail)
                && let Some(slot) = supported.get_mut(instruction.pc as usize)
            {
                *slot = false;
            }
        }
        Self { supported }
    }
}

/// The compiled bytes and the metadata built with them.
pub(crate) struct Compiled {
    pub(crate) emission: emission::Emission,
    pub(crate) built: builder::Built,
    pub(crate) allocation: regalloc::Allocation,
    /// Exit recipes; their address is baked into the code.
    pub(crate) deopt: Box<DeoptRuntime>,
    /// The baseline plan generic nodes run; its operand buffers are baked
    /// into the code and live as long as it.
    pub(crate) plan: crate::template::TemplatePlan,
    /// Shape facts the code relies on without re-reading them.
    pub(crate) dependencies: Box<[otter_vm::native_abi::CodeDependency]>,
}

/// Compile `view` to machine code; `capture` keeps the relocation records an
/// artifact renders.
pub(crate) fn compile(
    view: &JitCompileSnapshot,
    code_object_id: u64,
    transitions: &crate::entry::TransitionTable,
    routines: &crate::routines::RoutineRequest<'_>,
    osr_pc: Option<u32>,
    capture: bool,
    cancellation: &JitCompileCancellation,
) -> Result<Compiled, CompileFailure> {
    check_cancellation(cancellation)?;
    let analysis = std::rc::Rc::new(
        bytecode::Analysis::build(&view.code_block)
            .map_err(|_| Unsupported::OperandShape("graph bytecode analysis"))?,
    );
    check_cancellation(cancellation)?;
    let plan = crate::template::TemplatePlan::build_unfused(view)?;
    let baseline = BaselineSupport::of(&plan, view);
    check_cancellation(cancellation)?;
    let mut built = builder::build(view, &analysis, &baseline, osr_pc)
        .map_err(|_| Unsupported::OperandShape("graph construction"))?;
    #[cfg(any(debug_assertions, test))]
    let entries = verify::Entries::capture(&built, osr_pc, &analysis);
    #[cfg(any(debug_assertions, test))]
    {
        entries.verify("builder::build", view, &built);
        if let Some(pc) = osr_pc {
            entries.verify_osr_imports(&built, &analysis, pc, view.code_block.register_count);
        }
    }

    // Keep pass names and mutation boundaries together. In production this
    // expands to just the invocation, including its original return value.
    macro_rules! pass {
        ($module:ident :: $name:ident ($($arg:expr),* $(,)?)) => {{
            let result = $module::$name($($arg),*);
            #[cfg(any(debug_assertions, test))]
            entries.verify(concat!(stringify!($module), "::", stringify!($name)), view, &built);
            result
        }};
    }
    check_cancellation(cancellation)?;
    let loop_states: Vec<_> = built
        .loop_headers
        .iter()
        .map(|header| header.state)
        .collect();
    pass!(arguments::elide(&mut built));
    pass!(array_literals::elide(&mut built.graph, &built.layout));
    pass!(escape::eliminate_allocations(
        &mut built.graph,
        &built.layout,
        &loop_states,
        view,
        &built.inline_views,
        capture,
    ));
    check_cancellation(cancellation)?;
    pass!(escape::fold_conversions(&mut built.graph, &built.layout));
    check_cancellation(cancellation)?;
    pass!(field_joins::forward_context_slots(
        &mut built.graph,
        &built.layout,
        built.osr_entry
    ));
    pass!(value_facts::remove_static_checks(
        &mut built.graph,
        &built.layout
    ));
    pass!(string_values::lower_unit_comparisons(
        &mut built.graph,
        &built.layout,
        view,
        &built.inline_views,
    ));
    pass!(string_values::lower_short_equality(
        &mut built.graph,
        &built.layout,
        view,
        &built.inline_views
    ));
    pass!(dead_values::remove(&mut built.graph, &built.layout));
    check_cancellation(cancellation)?;
    pass!(phi_repr::untag_phis(
        &mut built.graph,
        &built.layout,
        &built.loop_headers,
        built.osr_entry,
    ));
    check_cancellation(cancellation)?;
    // An untagged loop phi whose back edge carried only its own retagged
    // value merges one entry value; drop it before liveness sees it.
    pass!(builder::remove_trivial_phis(
        &mut built.graph,
        &built.layout,
        &mut built.loop_headers
    ));
    check_cancellation(cancellation)?;
    let zero_insensitive = truncation::zero_insensitive(&built.graph, &built.layout);
    check_cancellation(cancellation)?;
    // Ranges must see modular results before relying on checked bounds.
    pass!(truncation::wrap_truncated_arithmetic(
        &mut built.graph,
        &built.layout
    ));
    pass!(range::optimize(
        &mut built.graph,
        &mut built.layout,
        &mut built.loop_headers,
        &zero_insensitive,
    ));
    check_cancellation(cancellation)?;
    pass!(exact_integer_arithmetic::lower(
        &mut built.graph,
        &built.layout,
        &mut built.loop_headers,
        built.osr_entry,
    ));
    check_cancellation(cancellation)?;
    pass!(licm::hoist_invariants(
        &mut built.graph,
        &mut built.layout,
        &built.loop_headers,
        view,
        &built.inline_views,
    ));
    check_cancellation(cancellation)?;
    pass!(redundancy::eliminate(
        &mut built.graph,
        &built.layout,
        Some((view, &built.inline_views)),
    ));
    check_cancellation(cancellation)?;
    pass!(field_joins::forward_own_fields(
        &mut built.graph,
        &built.layout,
        built.osr_entry
    ));
    check_cancellation(cancellation)?;
    // A forwarded store leaves its value's conversions to fold again.
    pass!(escape::fold_conversions(&mut built.graph, &built.layout));
    check_cancellation(cancellation)?;
    pass!(fold::fold(
        &mut built.graph,
        &mut built.layout,
        &mut built.loop_headers,
        |graph, node| {
            let source = metadata::source_view(view, &built.inline_views, graph, node);
            string_values::short_literal(&graph.node(node).kind, source)
                .is_some_and(|literal| literal.as_bytes().is_empty())
        },
    ));
    check_cancellation(cancellation)?;
    pass!(word_phi::carry(&mut built.graph, &built.layout));
    pass!(branch_fold::fold_branch_negations(&mut built.graph));
    check_cancellation(cancellation)?;
    pass!(branch_thread::thread_boolean_phis(
        &mut built.graph,
        &mut built.layout
    ));
    let folded_bits = pass!(branch_fold::fold_bit_tests(&mut built.graph, &built.layout));
    check_cancellation(cancellation)?;
    let osr_entry = built.osr_entry;
    pass!(straighten::merge(
        &mut built.graph,
        &mut built.layout,
        osr_entry.as_slice()
    ));
    check_cancellation(cancellation)?;
    let refined_stores = pass!(named_store::refine(
        &mut built.graph,
        &built.layout,
        view,
        &built.inline_views
    ));
    if folded_bits || refined_stores {
        pass!(dead_values::remove(&mut built.graph, &built.layout));
    }
    check_cancellation(cancellation)?;
    pass!(field_store_selection::finalize(
        &mut built.graph,
        &built.layout,
        view,
        &built.inline_views
    ));
    check_cancellation(cancellation)?;
    if capture {
        receiver_admission::recheck(&mut built.graph, view, &built.inline_views);
    }
    pass!(allocation_groups::fold(
        &mut built.graph,
        &built.layout,
        view,
        &built.inline_views
    ));
    check_cancellation(cancellation)?;
    let dependencies = pass!(dependency_checks::place(
        &mut built.graph,
        view,
        &built.inline_views
    ));
    check_cancellation(cancellation)?;
    // Inlined accessors can leave equivalent dependency checks in both arms.
    // Once the dominating test owns them, the remaining loads can form a select.
    pass!(select::convert(&mut built.graph, &mut built.layout));
    check_cancellation(cancellation)?;
    pass!(straighten::merge(
        &mut built.graph,
        &mut built.layout,
        osr_entry.as_slice()
    ));
    check_cancellation(cancellation)?;
    pass!(dead_values::remove(&mut built.graph, &built.layout));
    let narrowed_loads = pass!(checked_element_load::fuse(
        &mut built.graph,
        &built.layout,
        view,
        &built.inline_views
    ));
    let packed_appends = pass!(packed_append::specialize(
        &mut built.graph,
        &built.layout,
        &built.loop_headers,
        built.osr_entry,
    ));
    if packed_appends || narrowed_loads {
        pass!(licm::hoist_invariants(
            &mut built.graph,
            &mut built.layout,
            &built.loop_headers,
            view,
            &built.inline_views,
        ));
        pass!(redundancy::eliminate(
            &mut built.graph,
            &built.layout,
            Some((view, &built.inline_views)),
        ));
        pass!(dead_values::remove(&mut built.graph, &built.layout));
    }
    pass!(packed_append::batch_string_copies(
        &mut built.graph,
        &built.loop_headers
    ));
    pass!(packed_append::batch_string_pushes(
        &mut built.graph,
        &built.loop_headers
    ));
    pass!(packed_append::classify_reads(
        &mut built.graph,
        &built.layout,
        &built.loop_headers
    ));
    pass!(keyed_indices::keep_int32(&mut built.graph, &built.layout));
    pass!(loop_string_append::select(
        &mut built.graph,
        &built.layout,
        &built.loop_headers,
        view,
        &built.inline_views,
    ));
    pass!(array_char_codes::batch(
        &mut built.graph,
        &built.loop_headers
    ));
    check_cancellation(cancellation)?;
    pass!(backedge_fuel::carry_in_registers(
        &mut built.graph,
        &mut built.layout,
        &built.loop_headers
    ));
    pass!(typed_copy_loop::batch(
        &mut built.graph,
        &built.loop_headers
    ));
    pass!(typed_compare_loop::batch(
        &mut built.graph,
        &built.loop_headers
    ));
    pass!(loop_element_ranges::hoist(
        &mut built.graph,
        &built.layout,
        &built.loop_headers
    ));
    pass!(regexp_captures::reduce(&mut built));
    pass!(regexp_deletions::reduce(
        &mut built.graph,
        &built.layout,
        view,
        &built.inline_views
    ));
    pass!(closure_sinking::sink(&mut built.graph, &built.layout, view));
    pass!(string_dispatch::group(
        &mut built.graph,
        &mut built.layout,
        view,
        &built.inline_views,
    ));
    pass!(branch_fold::fold_branch_negations(&mut built.graph));
    pass!(branch_fold::fold_boolean_phis(
        &mut built.graph,
        &built.layout
    ));
    pass!(osr_phi_types::narrow(
        &mut built.graph,
        &built.layout,
        &built.loop_headers,
        built.osr_entry,
    ));
    pass!(typed_views::reuse_types(&mut built.graph, &built.layout));
    pass!(native_leaf::select_decimal_parse(
        &mut built.graph,
        &built.layout
    ));
    pass!(array_mutation::specialize(&mut built.graph, &built.layout));
    pass!(array_mutation::private_slices(
        &mut built.graph,
        &mut built.layout,
        view,
        &built.inline_views,
    ));
    pass!(value_facts::specialize(&mut built.graph, &built.layout));
    pass!(field_bits::preserve_tags(&mut built.graph, &built.layout));
    if !dependencies.is_empty() {
        pass!(dependency_checks::place_on_incoming_paths(
            &mut built.graph,
            &built.layout
        ));
    }
    pass!(backedge_fuel_regions::carry_nested(
        &mut built.graph,
        &mut built.layout,
        &built.loop_headers
    ));
    check_cancellation(cancellation)?;
    // Loop preheaders and late edge splits can leave their old header values
    // forwarding one incoming definition. Collapse them before physical edge
    // copies or eager frame-state homes are assigned.
    pass!(builder::remove_trivial_phis(
        &mut built.graph,
        &built.layout,
        &mut built.loop_headers
    ));
    // An invariant limit can still be a forwarding header phi until the
    // OSR and normal edges have been merged into one preheader.
    pass!(typed_zero_loop::batch(
        &mut built.graph,
        &built.loop_headers
    ));
    pass!(affine_loop::batch(&mut built.graph, &built.loop_headers));
    pass!(loop_element_ranges::prove_branch_offsets(
        &mut built.graph,
        &built.layout
    ));
    pass!(shifted_int::select(&mut built.graph, &built.layout));
    pass!(tail_calls::remove_leaf_guards(
        &mut built.graph,
        &built.layout
    ));
    #[cfg(target_arch = "aarch64")]
    let registers = registers::AARCH64;
    #[cfg(target_arch = "x86_64")]
    let registers = registers::X86_64;
    let allocation = regalloc::allocate(&built.graph, &built.layout, registers);
    #[cfg(any(debug_assertions, test))]
    verify::allocation::verify(&built.graph, &built.layout, &allocation, registers);
    check_cancellation(cancellation)?;
    // The recipe's address is baked before its contents exist: the exits are
    // known only once the code is emitted, and the box never moves.
    let mut deopt = Box::new(DeoptRuntime::default());
    let slots = frame::SlotLayout::of(&allocation)?;
    // Near branches are one instruction; only a body whose own control flow
    // spans more than a conditional branch reaches pays for the far form.
    let deopt_address = std::ptr::from_ref::<DeoptRuntime>(&deopt);
    check_cancellation(cancellation)?;
    #[cfg(target_arch = "aarch64")]
    let emit = |far| {
        check_cancellation(cancellation)?;
        arm64::emit(
            view,
            &built,
            &allocation,
            transitions,
            routines,
            code_object_id,
            deopt_address,
            &plan,
            slots,
            capture,
            far,
        )
        .map_err(CompileFailure::from)
    };
    // Dead definitions stay in the arena to preserve SSA ids. Only count
    // scheduled operations, and avoid a second walk on small graphs.
    #[cfg(target_arch = "aarch64")]
    let prefer_far = built.graph.nodes.len() > FAR_BODY_NODES
        && built
            .layout
            .iter()
            .map(|&id| {
                let block = built.graph.block(id);
                block.body.len() + block.phis.len() + 1
            })
            .sum::<usize>()
            > FAR_BODY_NODES;
    #[cfg(target_arch = "aarch64")]
    let mut emission = match emit(prefer_far) {
        Err(CompileFailure::Unsupported(Unsupported::Backend(
            crate::BackendFailure::Relocation,
        ))) if !prefer_far => emit(true),
        result => result,
    }?;
    #[cfg(target_arch = "x86_64")]
    let mut emission = x86_64::emit(
        view,
        &built,
        &allocation,
        transitions,
        routines,
        code_object_id,
        deopt_address,
        &plan,
        slots,
        capture,
    )?;
    check_cancellation(cancellation)?;
    let (runtime, recipe_records) = deopt_runtime(
        &built,
        &allocation,
        slots,
        &emission.exits,
        emission.site_records.len(),
    )?;
    *deopt = runtime;
    emission.site_records.extend(recipe_records);
    check_cancellation(cancellation)?;
    Ok(Compiled {
        emission,
        built,
        allocation,
        deopt,
        plan,
        dependencies,
    })
}

/// One frame-state recipe per exit site, in exit order, and the safepoint
/// record of each deduplicated recipe, numbered below the `site_records`.
fn deopt_runtime(
    built: &builder::Built,
    allocation: &regalloc::Allocation,
    slots: frame::SlotLayout,
    exits: &[emission::ExitSite],
    site_records: usize,
) -> Result<(DeoptRuntime, Vec<otter_vm::native_abi::SafepointRecord>), Unsupported> {
    let base = metadata::FIRST_SITE_SAFEPOINT
        .checked_sub(u32::try_from(site_records).map_err(|_| {
            Unsupported::OperandShape("graph safepoint records exceed their id space")
        })?)
        .ok_or(Unsupported::OperandShape(
            "graph safepoint records exceed their id space",
        ))?;
    let mut records = Vec::new();
    // Exits that rebuild the same frame share one recipe: several exits of
    // one node, and nodes of one instruction whose values sit in the same
    // locations.
    let mut recipes: rustc_hash::FxHashMap<FrameState, u32> = rustc_hash::FxHashMap::default();
    let mut last_recipe = None;
    let mut descriptors = Vec::with_capacity(exits.len());
    for site in exits {
        let node = built.graph.node(site.node);
        let state_id = node.eager.expect("an exit site has its frame state");
        let locations = allocation.eager_locations(site.node);
        let index = match last_recipe {
            Some((previous_state, previous_locations, index))
                if state_id == previous_state && locations == previous_locations =>
            {
                index
            }
            _ => {
                let (frames, virtual_objects) =
                    frame::deopt_frames(&built.graph, slots, state_id, locations);
                let next_id = u32::try_from(recipes.len()).map_err(|_| {
                    Unsupported::OperandShape("graph deopt recipes exceed their id space")
                })?;
                let index = *recipes
                    .entry(FrameState {
                        frames,
                        virtual_objects,
                    })
                    .or_insert(next_id);
                last_recipe = Some((state_id, locations, index));
                index
            }
        };
        let safepoint = base.checked_sub(index).ok_or(Unsupported::OperandShape(
            "graph safepoint records exceed their id space",
        ))?;
        if records.len() == index as usize {
            records.push(metadata::recipe_record(
                safepoint,
                locations,
                slots.spill_tagged,
            ));
        }
        descriptors.push(DeoptExitDescriptor {
            state: index,
            reason: site.reason,
            action: site.action,
            safepoint,
        });
    }
    // Move each interned recipe into its first-emission index. The map owns
    // only one copy of its nested frame, register and virtual-object data.
    let mut states = vec![None; recipes.len()];
    for (recipe, index) in recipes {
        states[index as usize] = Some(recipe);
    }
    Ok((
        DeoptRuntime {
            table: DeoptTable::from_indexed_states(states),
            exits: descriptors.into_boxed_slice(),
        },
        records,
    ))
}

/// Compile `view` into an installable optimized code object, with its
/// artifact bundle when one is requested.
pub(crate) fn compile_optimized(
    view: &JitCompileSnapshot,
    code_object_id: u64,
    transitions: &crate::entry::TransitionTable,
    code_space: &crate::NativeCodeSpace,
    osr_pc: Option<u32>,
    artifact_request: Option<crate::artifact::ArtifactRequest>,
    capture_events: bool,
    cancellation: &JitCompileCancellation,
) -> Result<crate::artifact::NativeCompileOutput<OptimizedCode>, CompileFailure> {
    let routine_request = crate::routines::RoutineRequest::new(code_space, view, transitions);
    let compiled = compile(
        view,
        code_object_id,
        transitions,
        &routine_request,
        osr_pc,
        artifact_request.is_some(),
        cancellation,
    );
    check_cancellation(cancellation)?;
    let compiled = compiled?;
    let Compiled {
        mut emission,
        built,
        allocation,
        deopt,
        plan,
        dependencies,
    } = compiled;
    check_cancellation(cancellation)?;
    require_dependency_contexts(
        &mut emission.relocations,
        view,
        &built.inline_views,
        &dependencies,
    )?;
    let required_cells = emission.relocations.take_required_cells();
    let mut safepoints = plan.safepoint_records;
    safepoints.append(&mut emission.site_records);
    safepoints.sort_unstable_by_key(|record| record.id);
    let metadata = OptimizedMetadata {
        code_object_id,
        function_id: view.code_block.id,
        param_count: view.code_block.param_count,
        register_count: view.code_block.register_count,
        allocator_spill_slot_count: allocation.tagged_slots + allocation.untagged_slots,
        spill_slot_count: allocation.tagged_slots + allocation.untagged_slots,
    };
    let mut code = CompiledCode::new(
        code_space.memory(),
        emission.buffer,
        dynasmrt::AssemblyOffset(emission.tier_entry),
    )?;
    code.retain_routines(routine_request.finish()?);
    let node_count = built.graph.nodes.len() as u64;
    check_cancellation(cancellation)?;
    let diagnostics = if capture_events {
        let mut diagnostics = inline_plan::decisions(view, &built);
        diagnostics.extend(inline_diagnostics(view.code_block.id, &built));
        diagnostics.extend(static_native_diagnostics(
            view,
            &built,
            emission.node_offsets.iter().map(|&(_, node)| node),
        ));
        diagnostics.into_boxed_slice()
    } else {
        Box::default()
    };
    let spliced_functions = built
        .graph
        .inlined
        .iter()
        .map(|body| body.function_id)
        .chain(emission.spliced_functions.iter().copied())
        .filter(|&fid| fid != view.code_block.id)
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>()
        .into_boxed_slice();
    check_cancellation(cancellation)?;
    let artifact = artifact_request.map(|request| {
        let mut code_map = crate::artifact::CodeMapCapture::default();
        // Both encoders return the actual canonical call-entry assembler offset.
        code_map.record_call_entry(emission.call_entry);
        let offsets = &emission.node_offsets;
        for (index, &(start, node)) in offsets.iter().enumerate() {
            let end = offsets
                .get(index + 1)
                .map_or(emission.body_end, |&(next, _)| next);
            let data = built.graph.node(node);
            let source = metadata::source_view(view, &built.inline_views, &built.graph, node);
            let byte_pc = source
                .instructions
                .get(data.pc as usize)
                .map_or(0, |metadata| metadata.byte_pc);
            code_map.record(crate::artifact::CodeRegion::instruction(
                start,
                end,
                data.block.map(|block| block.0),
                None,
                source.code_block.id,
                data.pc,
                byte_pc,
                Some(node.0),
                format!("v{} {:?}", node.0, data.kind),
            ));
        }
        code_map.record(crate::artifact::CodeRegion::structural(
            "out-of-line",
            emission.body_end,
            code.len(),
        ));
        if let (Some(pc), Some(end)) = (osr_pc, emission.osr_dispatch_end) {
            code_map.record_osr(pc, emission.tier_entry, end);
        }
        crate::artifact::build_bundle(
            request,
            view,
            code_object_id,
            &code,
            otter_vm::JitArtifactFileName::OptimizedIr,
            built.graph.dump(&built.layout),
            code_map,
            emission.relocations,
            Some(&deopt),
            &safepoints,
            &emission.return_sites,
        )
    });
    check_cancellation(cancellation)?;
    let output = crate::artifact::NativeCompileOutput {
        code: OptimizedCode::new(
            code,
            emission.call_entry,
            emission.receiver_entry,
            deopt,
            safepoints.into_boxed_slice(),
            emission.return_sites.into_boxed_slice(),
            osr_pc,
            (!dependencies.is_empty()).then(|| view.dependency_flag.clone()),
            dependencies,
            spliced_functions,
            (!view.deferred_inline_sites.is_empty()).then(|| view.code_block.source_work().clone()),
            plan.register_operands,
            metadata,
        ),
        required_cells,
        artifact,
        diagnostics,
        ir_node_count: node_count,
    };
    check_cancellation(cancellation)?;
    Ok(output)
}

/// A source-identity proof owns its context even if the load was optimized out.
/// Only the root and accepted inline views can contribute such a requirement;
/// candidates left in their snapshot maps are not installed assumptions.
fn require_dependency_contexts(
    references: &mut crate::artifact::relocation::RelocationCapture,
    root: &JitCompileSnapshot,
    inline_views: &[std::sync::Arc<JitCompileSnapshot>],
    dependencies: &[otter_vm::native_abi::CodeDependency],
) -> Result<(), Unsupported> {
    use otter_vm::native_abi::CodeDependencyKind;

    for dependency in dependencies
        .iter()
        .filter(|dependency| dependency.kind == CodeDependencyKind::ClosureContext)
    {
        let mut retained = false;
        for source in std::iter::once(root).chain(inline_views.iter().map(AsRef::as_ref)) {
            if source.code_block.id == dependency.identity
                && let Some(cell) = source.unique_closure_context
            {
                references.require_cell(cell);
                retained = true;
            }
        }
        if !retained {
            return Err(Unsupported::OperandShape(
                "closure-context dependency has no context owner",
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod required_cell_tests {
    //! Context ownership required by final dependency metadata.
    //!
    //! # Contents
    //! Metadata-only context owners and rejected candidate exclusion.
    //!
    //! # Invariants
    //! Synthetic cell addresses are never dereferenced or emitted.

    use super::*;
    use crate::artifact::relocation::RelocationCapture;
    use otter_vm::jit::{JitInlineCallee, JitTestInstruction};
    use otter_vm::native_abi::{CodeDependency, CodeDependencyKind};
    use std::sync::Arc;

    fn source(function_id: u32, cell: u64) -> JitCompileSnapshot {
        let mut source = JitCompileSnapshot::without_feedback(
            function_id,
            0,
            1,
            vec![JitTestInstruction::new(
                otter_bytecode::Op::ReturnUndefined,
                0,
                0,
                vec![],
            )],
        );
        source.unique_closure_context = Some(cell);
        source
    }

    fn dependency(function_id: u32) -> CodeDependency {
        CodeDependency {
            kind: CodeDependencyKind::ClosureContext,
            identity: function_id,
            expected: 0,
        }
    }

    #[test]
    fn metadata_keeps_accepted_contexts_without_emitted_loads_or_rejected_candidates() {
        let mut root = source(1, 0x1000);
        root.inline_callees.insert(
            0,
            JitInlineCallee {
                body: Arc::new(source(3, 0x3000)),
            },
        );
        let accepted = [Arc::new(source(2, 0x2000))];
        let mut references = RelocationCapture::new(false);
        references.require_cell(0x4000);
        require_dependency_contexts(
            &mut references,
            &root,
            &accepted,
            &[dependency(1), dependency(2)],
        )
        .expect("every finalized context proof has its owner");
        assert_eq!(
            references.take_required_cells().as_ref(),
            &[0x1000, 0x2000, 0x4000]
        );
    }

    #[test]
    fn a_prepared_candidate_cannot_supply_an_unowned_final_dependency() {
        let mut root = source(1, 0x1000);
        root.inline_callees.insert(
            0,
            JitInlineCallee {
                body: Arc::new(source(3, 0x3000)),
            },
        );
        assert!(
            require_dependency_contexts(
                &mut RelocationCapture::new(false),
                &root,
                &[],
                &[dependency(3)],
            )
            .is_err()
        );
    }
}

/// Accepted splices come from the finished graph, after speculative builder
/// rollbacks and loop rebuilding. The origin chain identifies source parents;
/// the matching snapshot supplies the exact bytecode-byte budget charge.
/// Bake refusals remain VM events; this reports no guessed backend rejection.
fn inline_diagnostics(
    root_function_id: u32,
    built: &builder::Built,
) -> Box<[otter_vm::JitCompilerDiagnostic]> {
    assert_eq!(built.graph.inlined.len(), built.inline_views.len());
    let mut depths = Vec::with_capacity(built.graph.inlined.len());
    let mut diagnostics = Vec::with_capacity(built.graph.inlined.len());
    for (index, (body, view)) in built
        .graph
        .inlined
        .iter()
        .zip(&built.inline_views)
        .enumerate()
    {
        let (parent_function_id, depth) = if body.parent == 0 {
            (root_function_id, 1)
        } else {
            let parent = usize::from(body.parent - 1);
            assert!(parent < index, "an inline parent precedes its body");
            (built.graph.inlined[parent].function_id, depths[parent] + 1)
        };
        depths.push(depth);
        diagnostics.push(otter_vm::JitCompilerDiagnostic::InlineLowered {
            parent_function_id,
            instruction_pc: body.call_pc,
            byte_pc: body.call_byte_pc,
            callee_function_id: body.function_id,
            depth,
            cost: view.code_block.instruction_count(),
            outcome: otter_vm::JitInlineLoweringOutcome::Inlined,
        });
    }
    diagnostics.into_boxed_slice()
}

/// Static native calls of the compiled body that the graph lowered to their
/// guarded leaf, from the nodes actually emitted.
fn static_native_diagnostics(
    view: &JitCompileSnapshot,
    built: &builder::Built,
    emitted: impl Iterator<Item = ir::NodeId>,
) -> Vec<otter_vm::JitCompilerDiagnostic> {
    emitted
        .filter_map(|node| {
            let data = built.graph.node(node);
            let stub = match data.kind {
                ir::Kind::NativeLeaf(stub) => stub,
                ir::Kind::ParseDecimalInt => otter_vm::native_abi::STUB_PARSE_INT_LEAF.id,
                _ => return None,
            };
            (data.origin == 0).then(
                || otter_vm::JitCompilerDiagnostic::StaticNativeCallLowered {
                    instruction_pc: data.pc,
                    byte_pc: view
                        .instructions
                        .get(data.pc as usize)
                        .map_or(0, |instruction| instruction.byte_pc),
                    target: otter_vm::native_abi::runtime_stub_name(stub),
                    outcome: otter_vm::JitStaticNativeCallLoweringOutcome::Generated,
                },
            )
        })
        .collect()
}

#[cfg(test)]
mod source_map_tests;
#[cfg(test)]
mod tests;
