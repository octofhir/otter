//! Escape analysis for constructor receivers and path-specific return allocation.
//!
//! A receiver an inlined `[[Construct]]` allocates ([`Kind::NewReceiver`])
//! often lives only to have a few fields written and read back: a vector
//! built, read and dropped by the caller it was inlined into. Such an object
//! is replaced by its fields. Each read becomes the value last written, and
//! a deopt that needs the object materializes it from the fields it holds at
//! that point.
//!
//! # Contents
//! - [`eliminate_allocations`] — select the receivers that do not escape,
//!   track their fields through the graph and rewrite it.
//! - [`fold_conversions`] — a number boxed and unboxed again is the number,
//!   or the direct conversion between its two representations.
//!
//! # Invariants
//! - An object is elided only when every use is a field write or read whose
//!   slot and hidden class are known at that point, a shape check it passes,
//!   a write barrier on it, a method read the receiver does not feed, or an
//!   eager frame state. A direct conditional return can instead materialize
//!   its final fields at that exit. Any other use, a phi, a lazy frame state, a loop
//!   header's state, or a write inside a loop its allocation precedes keeps
//!   the allocation.
//! - An own field and a transition use one observation and numeric
//!   projection rule. Only a proved transition can extend virtual storage.
//! - An object stored into another object is elided only with that object;
//!   one escaping escapes everything stored into it.
//! - Speculative phis and nested recipes remain unplaced until a walk
//!   succeeds. Failure truncates the entire speculative arena. Stores, uses
//!   and frame states change only after escape analysis converges.
//! - A virtual field retains its one typed SSA value. Tagged reads box it;
//!   typed reads require a pure projection of that value. A guard moved to
//!   construction may prove all stored numbers are already covered. Any
//!   possible widening retains the actual store and allocation.
//! - Fields that differ between the predecessors of a merge meet in a phi of
//!   their common representation; a merge where an object's hidden class
//!   differs, or where the representations differ, keeps the allocation.
//! - The allocation's proofs stay as [`Kind::CheckReceiverPlan`]: the
//!   object's hidden class fixes a prototype the live constructor must have.
//! - A node whose eager state names an elided object gets its own copy of
//!   that state's chain, naming a [`Kind::Virtual`] of the fields at
//!   the node: frame states are shared, field values are not.
//!
//! # See also
//! - [`super::receiver_exit`] owns terminal materialization and recovery.
//! - [`super::receiver_state`] closes each eager state over nested identities.
//! - [`super::receiver_admission`] records the first failed proof for each receiver.
//! - [`super::frame::deopt_frames`] turns virtual objects into recipes.
//! - `otter_vm::Interpreter::materialize_virtual_objects` rebuilds them.

use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;

use otter_vm::jit::{JitCacheIrOp, JitCompileSnapshot};
use otter_vm::object::FieldLocation;

use super::ir::{BlockId, FrameStateId, Graph, Kind, NodeId, Repr};
use super::receiver_admission::{Candidates, Cause, Observation, Rejections, observation};
use super::receiver_numbers;

use super::receiver_state::{Failure, MAX_SNAPSHOT_WORK, Object, Snapshot, State, resolve};

/// Bound pathological dependency chains that reveal one blocker per walk.
const MAX_WALKS: usize = 8;

/// How the walk ended.
enum Walk {
    /// These candidates turned out to escape; walk again without them.
    Escaped(FxHashSet<NodeId>),
    /// Every remaining candidate is elided with this rewrite.
    Done(Rewrite),
}

/// Values placed before an existing node when the walk commits.
enum Projection {
    Pure(NodeId),
    ReceiverGuard(NodeId),
}

/// The changes one successful walk decided.
#[derive(Default)]
struct Rewrite {
    /// A load's replacement value.
    replace: FxHashMap<NodeId, NodeId>,
    /// Nodes that disappear: writes, barriers and passed shape checks.
    remove: FxHashSet<NodeId>,
    /// A method read from a code-retained cell, which no longer takes the
    /// receiver.
    cell_reads: FxHashMap<NodeId, u64>,
    /// Graph-owned merge phis, placed only after the walk succeeds.
    phis: Vec<(BlockId, NodeId)>,
    /// Pure load projections and checked constructor inputs by insertion site.
    projections: FxHashMap<NodeId, SmallVec<[Projection; 1]>>,
    /// Complete, unpublished recipes in graph traversal order.
    snapshots: Vec<(NodeId, Snapshot)>,
    returns: Vec<super::receiver_exit::ReturnSite>,
}

/// Elide the receivers of `graph` that do not escape.
pub(crate) fn eliminate_allocations(
    graph: &mut Graph,
    layout: &[BlockId],
    loop_states: &[FrameStateId],
    view: &JitCompileSnapshot,
    inline_views: &[std::sync::Arc<JitCompileSnapshot>],
    capture: bool,
) {
    let live: FxHashSet<NodeId> = layout
        .iter()
        .flat_map(|&block| graph.block(block).body.iter().copied())
        .filter(|&node| matches!(graph.node(node).kind, Kind::NewReceiver(_)))
        .collect();
    if live.is_empty() {
        return;
    }
    let mut candidates = Candidates::new(live, capture);
    escape_by_use(graph, layout, &mut candidates);
    // Guards moved to a preheader still resume through the header's state.
    for &state in loop_states {
        graph.for_each_state_operand(state, |value| {
            candidates.reject(value, Cause::LoopState(state));
        });
    }
    if !candidates.live.is_empty() {
        escape_through_loops(graph, layout, &mut candidates);
    }
    candidates.propagate();
    candidates.reject_cycles();
    for _ in 0..MAX_WALKS {
        if candidates.live.is_empty() {
            break;
        }
        let undefined = graph.constant(Kind::ConstTagged(crate::entry::VALUE_UNDEFINED));
        let nodes_before = graph.nodes.len();
        match walk(
            graph,
            layout,
            view,
            inline_views,
            &mut candidates,
            undefined,
            loop_states,
        ) {
            Walk::Escaped(escaped) => {
                graph.nodes.truncate(nodes_before);
                for node in escaped {
                    candidates.discard(node);
                }
                candidates.propagate();
            }
            Walk::Done(mut rewrite) => {
                let returns = std::mem::take(&mut rewrite.returns);
                apply(graph, layout, &candidates.live, rewrite);
                candidates.publish(graph, &returns);
                for site in returns {
                    site.publish(graph, view);
                }
                return;
            }
        }
    }
    for id in candidates.live.clone() {
        candidates.reject(id, Cause::RetryBudget);
    }
    candidates.publish(graph, &[]);
}

/// Drop candidates consumed by an unsupported operation or lazy exit.
fn escape_by_use(graph: &Graph, layout: &[BlockId], candidates: &mut Candidates) {
    for &block in layout {
        let data = graph.block(block);
        for &node in data
            .phis
            .iter()
            .chain(&data.body)
            .chain(data.control.iter())
        {
            let node_data = graph.node(node);
            for (index, &input) in node_data.inputs.iter().enumerate() {
                if candidates.live.contains(&input) {
                    candidates.check_use(node, &node_data.kind, &node_data.inputs, index);
                }
            }
            if let Some(state) = node_data.lazy {
                graph.for_each_state_operand(state, |receiver| {
                    candidates.reject(receiver, Cause::LazyState(node));
                });
            }
        }
    }
}

/// A write inside a loop the allocation precedes would need a loop phi per
/// field; such an object keeps its allocation.
fn escape_through_loops(graph: &Graph, layout: &[BlockId], candidates: &mut Candidates) {
    for &header in layout {
        if !graph.block(header).is_loop {
            continue;
        }
        let body = super::licm::loop_body(graph, header);
        for &block in &body {
            for &node in &graph.block(block).body {
                let data = graph.node(node);
                if !matches!(
                    data.kind,
                    Kind::StoreNamedProperty { .. }
                        | Kind::StoreOwnField { .. }
                        | Kind::StoreDoubleOwnField { .. }
                ) {
                    continue;
                }
                let receiver = data.inputs[0];
                if candidates.live.contains(&receiver)
                    && graph
                        .node(receiver)
                        .block
                        .is_none_or(|defined| !body.contains(&defined))
                {
                    candidates.reject(receiver, Cause::LoopCarriedWrite(node));
                }
            }
        }
    }
}

/// A forwarded field can itself be a virtual identity. Admit further
/// scalar reads and eager snapshots, but never pass that identity through
/// a machine operand, a suspended caller or a loop-entry state.
fn check_aliases(
    graph: &Graph,
    layout: &[BlockId],
    loop_states: &[FrameStateId],
    candidates: &FxHashSet<NodeId>,
    rewrite: &Rewrite,
    escaped: &mut Rejections<'_>,
) {
    if !rewrite.replace.values().any(|id| candidates.contains(id)) {
        return;
    }
    let alias = |value: &NodeId| {
        rewrite
            .replace
            .get(value)
            .copied()
            .filter(|id| candidates.contains(id))
    };
    for &block in layout {
        let data = graph.block(block);
        for &id in data.phis.iter().chain(&data.body).chain(&data.control) {
            let node = graph.node(id);
            for (index, input) in node.inputs.iter().enumerate() {
                if let Some(receiver) = alias(input) {
                    let folded_read = index == 0 && rewrite.replace.contains_key(&id);
                    if !folded_read {
                        escaped.reject(receiver, Cause::IdentityUse(id));
                    }
                }
            }
            if let Some(state) = node.lazy {
                graph.for_each_state_operand(state, |input| {
                    if let Some(receiver) = alias(&input) {
                        escaped.reject(receiver, Cause::LazyState(id));
                    }
                });
            }
        }
    }
    for &state in loop_states {
        graph.for_each_state_operand(state, |input| {
            if let Some(receiver) = alias(&input) {
                escaped.reject(receiver, Cause::LoopState(state));
            }
        });
    }
}

/// Track every candidate's hidden class and fields in layout order.
fn walk(
    graph: &mut Graph,
    layout: &[BlockId],
    view: &JitCompileSnapshot,
    inline_views: &[std::sync::Arc<JitCompileSnapshot>],
    admission: &mut Candidates,
    undefined: NodeId,
    loop_states: &[FrameStateId],
) -> Walk {
    let candidates = &admission.live;
    let mut escaped = Rejections::new(&mut admission.decisions);
    let mut rewrite = Rewrite::default();
    let mut exits: FxHashMap<BlockId, State> = FxHashMap::default();
    let mut remaining = MAX_SNAPSHOT_WORK;
    for &block in layout {
        let mut state = match entry_state(graph, block, &exits, &mut escaped) {
            Some(Entry::State(state)) => state,
            Some(Entry::Merge(mut state, merges)) => {
                for (candidate, slot, inputs, repr) in merges {
                    // A machine phi cannot carry a recipe. Materialize only
                    // the alternatives, then retry with physical inputs.
                    let mut identity = false;
                    for &input in &inputs {
                        let value = resolve(&rewrite.replace, input);
                        if candidates.contains(&value) {
                            escaped.reject(value, Cause::IdentityMerge { block, slot });
                            identity = true;
                        }
                    }
                    if identity {
                        continue;
                    }
                    let phi = graph.add_node(Kind::Phi, &inputs, repr);
                    rewrite.phis.push((block, phi));
                    if let Some(object) = state.get_mut(&candidate) {
                        object.fields[slot] = phi;
                    }
                }
                state
            }
            None => State::default(),
        };
        // A field read a merge phi replaces reads the phi's representation.
        let data = graph.block(block).clone();
        for (position, &node) in data.body.iter().chain(data.control.iter()).enumerate() {
            // A moved guard resumes before construction. Its old state
            // would describe a field containing the guard's own result.
            if rewrite.remove.contains(&node) {
                continue;
            }
            let node_data = graph.node(node).clone();
            // Direct receiver operations disappear or become non-exiting
            // cell reads. A terminal use creates its own recovery recipe.
            if let Some(eager) = node_data.eager
                && !node_data
                    .inputs
                    .first()
                    .is_some_and(|id| candidates.contains(id))
            {
                match Snapshot::capture(
                    graph,
                    eager,
                    &state,
                    candidates,
                    &rewrite.replace,
                    &mut remaining,
                ) {
                    Ok(Some(snapshot)) => rewrite.snapshots.push((node, snapshot)),
                    Ok(None) => {}
                    Err(Failure::Missing(id)) => {
                        escaped.reject(id, Cause::MissingEagerObject(node))
                    }
                    Err(failure) => {
                        let cause = match failure {
                            Failure::Cycle => Cause::CyclicStorage,
                            _ => Cause::SnapshotBudget(node),
                        };
                        for &id in candidates {
                            escaped.reject(id, cause);
                        }
                        return Walk::Escaped(escaped.ids);
                    }
                }
            }
            let source = super::metadata::source_view(view, inline_views, graph, node);
            match &node_data.kind {
                Kind::NewReceiver(plan) if candidates.contains(&node) => {
                    let shape = if plan.receiver_shape == 0 {
                        plan.prototype_root
                    } else {
                        plan.receiver_shape
                    };
                    state.insert(
                        node,
                        Object {
                            shape,
                            fields: std::iter::repeat_n(
                                undefined,
                                usize::from(plan.initial_field_count),
                            )
                            .collect(),
                        },
                    );
                }
                Kind::StoreNamedProperty { .. }
                | Kind::StoreOwnField { .. }
                | Kind::StoreDoubleOwnField { .. } => {
                    let receiver = node_data.inputs[0];
                    let Some(object) =
                        candidate_object(&state, candidates, receiver, node, &mut escaped)
                    else {
                        continue;
                    };
                    let (slot, next) = match receiver_store(source, &node_data.kind, object, node) {
                        Ok(effect) => effect,
                        Err(cause) => {
                            escaped.reject(receiver, cause);
                            continue;
                        }
                    };
                    let proof = observation(source, &node_data.kind, object.shape);
                    let guarded = match proof {
                        Observation::Required {
                            accepts_numbers: true,
                        } => receiver_numbers::projection(graph, receiver, node, position),
                        _ => None,
                    };
                    let value = if let Some(guard) = guarded {
                        if rewrite.remove.insert(guard) {
                            rewrite
                                .projections
                                .entry(receiver)
                                .or_default()
                                .push(Projection::ReceiverGuard(guard));
                        }
                        guard
                    } else if escaped.reject_store(receiver, node, object.shape, proof) {
                        continue;
                    } else {
                        node_data.inputs[1]
                    };
                    let object = state.get_mut(&receiver).expect("a live object");
                    if !write_slot(object, slot, value) {
                        escaped.reject(receiver, Cause::NonContiguousSlot(node));
                        continue;
                    }
                    object.shape = next;
                    rewrite.remove.insert(node);
                }
                Kind::LoadOwnField { field, .. } | Kind::LoadNumberOwnField { field, .. } => {
                    let receiver = resolve(&rewrite.replace, node_data.inputs[0]);
                    let Some(object) =
                        candidate_object(&state, candidates, receiver, node, &mut escaped)
                    else {
                        continue;
                    };
                    match inline_slot(*field).and_then(|slot| object.fields.get(slot)) {
                        Some(&value) => match virtual_load(graph, &mut rewrite, node, value) {
                            Some(value) => {
                                rewrite.replace.insert(node, value);
                            }
                            None => {
                                escaped.reject(receiver, Cause::IncompatibleLoad(node));
                            }
                        },
                        None => {
                            escaped.reject(receiver, Cause::MissingLoadSlot(node));
                        }
                    }
                }
                Kind::LoadNamedProperty { byte_pc, .. } => {
                    let receiver = resolve(&rewrite.replace, node_data.inputs[0]);
                    let Some(object) =
                        candidate_object(&state, candidates, receiver, node, &mut escaped)
                    else {
                        continue;
                    };
                    match own_load_slot(source, *byte_pc, object.shape)
                        .and_then(|slot| object.fields.get(slot))
                    {
                        Some(&value) => match virtual_load(graph, &mut rewrite, node, value) {
                            Some(value) => {
                                rewrite.replace.insert(node, value);
                            }
                            None => {
                                escaped.reject(receiver, Cause::IncompatibleLoad(node));
                            }
                        },
                        None => {
                            escaped.reject(receiver, Cause::MissingOwnLoad(node));
                        }
                    }
                }
                Kind::CheckShapes { shapes, .. } => {
                    let receiver = node_data.inputs[0];
                    let Some(object) =
                        candidate_object(&state, candidates, receiver, node, &mut escaped)
                    else {
                        continue;
                    };
                    if shapes.contains(&object.shape) {
                        rewrite.remove.insert(node);
                    } else {
                        escaped.reject(receiver, Cause::ShapeMismatch(node));
                    }
                }
                Kind::LoadGuardedMethod {
                    byte_pc,
                    target,
                    receiver_proved,
                    ..
                } => {
                    // A proved receiver's cell read takes no input.
                    let Some(&receiver) = node_data.inputs.first() else {
                        continue;
                    };
                    let Some(object) =
                        candidate_object(&state, candidates, receiver, node, &mut escaped)
                    else {
                        continue;
                    };
                    let cell = source
                        .method_targets
                        .get(byte_pc)
                        .and_then(|methods| methods.get(usize::from(*target)))
                        .filter(|method| {
                            method.guard.method_cell != 0
                                && method.guard.accessor_byte.is_none()
                                && (*receiver_proved || method.guard.recv_shape == object.shape)
                        })
                        .map(|method| method.guard.method_cell);
                    match cell {
                        Some(cell) => {
                            rewrite.cell_reads.insert(node, cell);
                        }
                        None => {
                            escaped.reject(receiver, Cause::MissingMethodCell(node));
                        }
                    }
                }
                Kind::Return if candidates.contains(&node_data.inputs[0]) => {
                    let receiver = node_data.inputs[0];
                    match super::receiver_exit::ReturnSite::plan(
                        graph,
                        view,
                        node,
                        &state,
                        candidates,
                        &rewrite.replace,
                        &mut remaining,
                    ) {
                        Ok(site) => rewrite.returns.push(site),
                        Err(cause) => escaped.reject(receiver, cause),
                    }
                }
                Kind::WriteBarrier if candidates.contains(&node_data.inputs[0]) => {
                    rewrite.remove.insert(node);
                }
                _ => {}
            }
        }
        exits.insert(block, state);
    }
    check_aliases(
        graph,
        layout,
        loop_states,
        candidates,
        &rewrite,
        &mut escaped,
    );
    if escaped.ids.is_empty() {
        Walk::Done(rewrite)
    } else {
        Walk::Escaped(escaped.ids)
    }
}

/// Project a virtual field into the load's representation without adding a
/// speculative check. An incompatible typed read keeps the actual object and
/// its observing store, whose dependency exit owns that mismatch.
fn virtual_load(
    graph: &mut Graph,
    rewrite: &mut Rewrite,
    load: NodeId,
    value: NodeId,
) -> Option<NodeId> {
    let value = resolve(&rewrite.replace, value);
    let required = graph.node(load).repr;
    let stored = graph.node(value);
    let (kind, input) = match (required, stored.repr, &stored.kind) {
        (target, actual, _) if target == actual => return Some(value),
        (Repr::Tagged, Repr::Float64, _) => (Kind::Float64ToTagged, value),
        (Repr::Tagged, Repr::Int32, _) => (Kind::Int32ToTagged, value),
        (Repr::Float64, Repr::Int32, _) => (Kind::Int32ToFloat64, value),
        (Repr::Float64, Repr::Tagged, Kind::Float64ToTagged) => {
            return Some(resolve(&rewrite.replace, stored.inputs[0]));
        }
        (Repr::Float64, Repr::Tagged, Kind::Int32ToTagged) => {
            (Kind::Int32ToFloat64, stored.inputs[0])
        }
        (Repr::Int32, Repr::Tagged, Kind::Int32ToTagged) => {
            return Some(resolve(&rewrite.replace, stored.inputs[0]));
        }
        (Repr::Float64, Repr::Tagged, Kind::ConstTagged(bits)) => {
            let number = otter_vm::Value::from_immediate_bits(*bits).as_f64()?;
            // This walk can roll back the node arena. Do not publish a
            // provisional constant into Graph's permanent interning table.
            return Some(graph.add_node(Kind::ConstFloat64(number.to_bits()), &[], Repr::Float64));
        }
        (Repr::Int32, Repr::Tagged, Kind::ConstTagged(bits)) => {
            let number = otter_vm::Value::from_immediate_bits(*bits).as_i32()?;
            return Some(graph.add_node(Kind::ConstInt32(number), &[], Repr::Int32));
        }
        _ => return None,
    };
    let conversion = graph.add_node(kind, &[input], required);
    let (pc, origin) = (graph.node(load).pc, graph.node(load).origin);
    graph.node_mut(conversion).pc = pc;
    graph.node_mut(conversion).origin = origin;
    rewrite
        .projections
        .entry(load)
        .or_default()
        .push(Projection::Pure(conversion));
    Some(conversion)
}

/// A block's entry: its one predecessor's exit, or the merge of every
/// forward predecessor's exit with the phis that merge needs.
enum Entry {
    State(State),
    Merge(State, Vec<(NodeId, usize, SmallVec<[NodeId; 2]>, Repr)>),
}

fn entry_state(
    graph: &Graph,
    block: BlockId,
    exits: &FxHashMap<BlockId, State>,
    escaped: &mut Rejections<'_>,
) -> Option<Entry> {
    let predecessors = &graph.block(block).predecessors;
    // A loop header enters from its forward predecessors; its back edge
    // carries no write to an object allocated before the loop.
    let forward: SmallVec<[BlockId; 2]> = if graph.block(block).is_loop {
        predecessors[..predecessors.len().saturating_sub(1)]
            .iter()
            .copied()
            .collect()
    } else {
        predecessors.iter().copied().collect()
    };
    let states: SmallVec<[&State; 2]> = forward
        .iter()
        .map(|predecessor| exits.get(predecessor))
        .collect::<Option<_>>()?;
    match states[..] {
        [] => None,
        [single] => Some(Entry::State(single.clone())),
        [first, ..] => {
            let mut merged = State::default();
            let mut merges = Vec::new();
            for (&candidate, object) in first {
                let others: SmallVec<[&Object; 2]> = states[1..]
                    .iter()
                    .filter_map(|state| state.get(&candidate))
                    .collect();
                if others.len() + 1 != states.len() {
                    // Not allocated on every path: unreachable past the merge.
                    continue;
                }
                if others.iter().any(|other| {
                    other.shape != object.shape || other.fields.len() != object.fields.len()
                }) {
                    escaped.reject(candidate, Cause::ShapeMerge(block));
                    continue;
                }
                for slot in 0..object.fields.len() {
                    let inputs: SmallVec<[NodeId; 2]> = std::iter::once(object.fields[slot])
                        .chain(others.iter().map(|other| other.fields[slot]))
                        .collect();
                    if inputs.iter().all(|&input| input == inputs[0]) {
                        continue;
                    }
                    let repr = graph.node(inputs[0]).repr;
                    if inputs.iter().any(|&input| graph.node(input).repr != repr)
                        || graph.block(block).is_loop
                    {
                        escaped.reject(
                            candidate,
                            if graph.block(block).is_loop {
                                Cause::LoopMerge { block, slot }
                            } else {
                                Cause::RepresentationMerge { block, slot }
                            },
                        );
                        continue;
                    }
                    merges.push((candidate, slot, inputs, repr));
                }
                merged.insert(candidate, object.clone());
            }
            Some(Entry::Merge(merged, merges))
        }
    }
}

/// The live object of `receiver` when it is a candidate; a candidate not
/// live here escapes.
fn candidate_object<'s>(
    state: &'s State,
    candidates: &FxHashSet<NodeId>,
    receiver: NodeId,
    node: NodeId,
    escaped: &mut Rejections<'_>,
) -> Option<&'s Object> {
    if !candidates.contains(&receiver) {
        return None;
    }
    let object = state.get(&receiver);
    if object.is_none() {
        escaped.reject(receiver, Cause::MissingReceiver(node));
    }
    object
}

/// Write `value` at `slot`: an existing slot or the next appended one.
fn write_slot(object: &mut Object, slot: usize, value: NodeId) -> bool {
    match slot.cmp(&object.fields.len()) {
        std::cmp::Ordering::Less => {
            object.fields[slot] = value;
            true
        }
        std::cmp::Ordering::Equal => {
            object.fields.push(value);
            true
        }
        std::cmp::Ordering::Greater => false,
    }
}

/// The logical slot of an in-object field.
fn inline_slot(field: FieldLocation) -> Option<usize> {
    field.is_inline().then(|| field.index() as usize)
}

/// Prove a store's slot and resulting shape before considering its value.
/// A direct own slot already exists. Only an admitted transition can append.
fn receiver_store(
    source: &JitCompileSnapshot,
    kind: &Kind,
    object: &Object,
    node: NodeId,
) -> Result<(usize, u32), Cause> {
    match kind {
        Kind::StoreNamedProperty {
            byte_pc,
            receiver,
            fresh,
            ..
        } => store_effect(source, *byte_pc, object.shape, *fresh)
            .filter(|_| receiver.exact().is_none_or(|shape| shape == object.shape))
            .ok_or(Cause::UnsupportedTransition(node)),
        Kind::StoreOwnField { field, .. } | Kind::StoreDoubleOwnField { field, .. } => {
            inline_slot(*field)
                .filter(|&slot| slot < object.fields.len())
                .map(|slot| (slot, object.shape))
                .ok_or(Cause::UnsupportedStoreSlot(node))
        }
        _ => unreachable!("receiver store"),
    }
}

/// The slot a named store at `byte_pc` writes on a receiver of `shape`, and
/// the receiver's hidden class after it. A store that also proves the
/// prototype chain does so only for a fresh receiver, whose allocation
/// already did.
fn store_effect(
    view: &JitCompileSnapshot,
    byte_pc: u32,
    shape: u32,
    fresh: bool,
) -> Option<(usize, u32)> {
    let program = receiver_program(view, byte_pc, shape).or_else(|| {
        view.proved_store_program(byte_pc, shape)
            .map(|program| &program.ops[..])
    })?;
    let mut slot = None;
    let mut next = shape;
    for op in program {
        match *op {
            JitCacheIrOp::GuardShape { object: 0, .. }
            | JitCacheIrOp::GuardExtensible { object: 0, .. } => {}
            JitCacheIrOp::GuardPrototypeValidity { .. } if fresh => {}
            JitCacheIrOp::StoreField { object: 0, field } => slot = Some(inline_slot(field)?),
            JitCacheIrOp::PublishShape { object: 0, shape } => next = shape,
            _ => return None,
        }
    }
    Some((slot?, next))
}

/// The slot a named load at `byte_pc` reads from a receiver of `shape`
/// itself.
fn own_load_slot(view: &JitCompileSnapshot, byte_pc: u32, shape: u32) -> Option<usize> {
    let program = receiver_program(view, byte_pc, shape)?;
    match program {
        [
            JitCacheIrOp::GuardShape { object: 0, .. },
            JitCacheIrOp::LoadField { object: 0, field },
        ] => inline_slot(*field),
        _ => None,
    }
}

/// The ops of the program at `byte_pc` that guards a receiver of `shape`.
fn receiver_program(
    view: &JitCompileSnapshot,
    byte_pc: u32,
    shape: u32,
) -> Option<&[JitCacheIrOp]> {
    view.property_programs
        .get(&byte_pc)
        .into_iter()
        .flatten()
        .map(|program| &program.ops[..])
        .find(|ops| {
            matches!(ops.first(), Some(JitCacheIrOp::GuardShape { object: 0, shape: guarded }) if *guarded == shape)
        })
}

/// Rewrite the graph as `rewrite` decided.
fn apply(graph: &mut Graph, layout: &[BlockId], candidates: &FxHashSet<NodeId>, rewrite: Rewrite) {
    // Phis already have one owner in Graph; publication only places them.
    for &(block, phi) in &rewrite.phis {
        graph.node_mut(phi).block = Some(block);
        graph.block_mut(block).phis.push(phi);
    }
    for (node, snapshot) in rewrite.snapshots {
        snapshot.publish(graph, node, &rewrite.replace);
    }
    for &block in layout {
        let mut body = Vec::new();
        for node in graph.block(block).body.clone() {
            if let Some(projections) = rewrite.projections.get(&node) {
                for projection in projections {
                    let conversion = match *projection {
                        Projection::Pure(id) => id,
                        Projection::ReceiverGuard(id) => {
                            receiver_numbers::anchor(graph, id, node);
                            id
                        }
                    };
                    graph.node_mut(conversion).block = Some(block);
                    body.push(conversion);
                }
            }
            if !rewrite.remove.contains(&node) && !rewrite.replace.contains_key(&node) {
                body.push(node);
            }
        }
        graph.block_mut(block).body = body;
    }
    for (&node, &cell) in &rewrite.cell_reads {
        let data = graph.node_mut(node);
        data.kind = Kind::LoadCellValue(cell);
        data.inputs.clear();
        data.eager = None;
    }
    for &candidate in candidates {
        let data = graph.node_mut(candidate);
        let Kind::NewReceiver(plan) = data.kind else {
            unreachable!("a candidate is a receiver allocation");
        };
        data.kind = Kind::CheckReceiverPlan(plan);
        data.repr = Repr::None;
    }
    // Every remaining read of a load reads its value.
    for node in 0..graph.nodes.len() {
        let inputs = graph.nodes[node].inputs.clone();
        for (index, input) in inputs.into_iter().enumerate() {
            let value = resolve(&rewrite.replace, input);
            if value != input {
                graph.nodes[node].inputs[index] = value;
            }
        }
    }
    for state in 0..graph.frame_states.len() {
        graph.frame_states[state]
            .for_each_value_mut(|value| *value = resolve(&rewrite.replace, *value));
    }
}

/// Replace matching numeric box/unbox pairs or widen an Int32 source.
/// Exact int32 Number checks are independent of the input's physical encoding;
/// peeling a Double box keeps the exact narrowing and its eager recovery.
pub(crate) fn fold_conversions(graph: &mut Graph, layout: &[BlockId]) {
    let mut replace: FxHashMap<NodeId, NodeId> = FxHashMap::default();
    let mut convert: Vec<(NodeId, Kind, NodeId)> = Vec::new();
    for &block in layout {
        for &node in &graph.block(block).body {
            let data = graph.node(node);
            let Some(&input) = data.inputs.first() else {
                continue;
            };
            let boxed = graph.node(input);
            match (&data.kind, &boxed.kind) {
                (Kind::CheckedTaggedToFloat64, Kind::Float64ToTagged)
                | (Kind::CheckedNumberToInt32, Kind::Int32ToTagged) => {
                    replace.insert(node, boxed.inputs[0]);
                }
                (Kind::CheckedTaggedToFloat64, Kind::Int32ToTagged) => {
                    convert.push((node, Kind::Int32ToFloat64, boxed.inputs[0]));
                }
                (Kind::CheckedNumberToInt32, Kind::Float64ToTagged) => {
                    convert.push((node, Kind::CheckedFloat64ToInt32, boxed.inputs[0]));
                }
                _ => {}
            }
        }
    }
    for (node, kind, value) in convert {
        let data = graph.node_mut(node);
        // A widening never leaves; an exact narrowing keeps its exit.
        if kind == Kind::Int32ToFloat64 {
            data.eager = None;
        }
        data.kind = kind;
        data.inputs = [value].into_iter().collect();
    }
    if replace.is_empty() {
        return;
    }
    for &block in layout {
        let body: Vec<NodeId> = graph
            .block(block)
            .body
            .iter()
            .copied()
            .filter(|node| !replace.contains_key(node))
            .collect();
        graph.block_mut(block).body = body;
    }
    for node in 0..graph.nodes.len() {
        for index in 0..graph.nodes[node].inputs.len() {
            let input = graph.nodes[node].inputs[index];
            if let Some(&value) = replace.get(&input) {
                graph.nodes[node].inputs[index] = value;
            }
        }
    }
    for state in 0..graph.frame_states.len() {
        graph.frame_states[state].for_each_value_mut(|value| {
            if let Some(&replacement) = replace.get(value) {
                *value = replacement;
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::super::ir::FrameState;
    use super::*;
    use crate::field_store::FieldStoreOwner;

    #[test]
    fn incompatible_shapes_reject_the_receiver_before_creating_field_phis() {
        let mut graph = Graph::default();
        let [left, right, join] = std::array::from_fn(|_| graph.new_block());
        graph.block_mut(join).predecessors.extend([left, right]);
        let receiver = graph.add_node(Kind::InitialRegister(0), &[], Repr::Tagged);
        let mut exits = FxHashMap::default();
        for (block, shape) in [(left, 128), (right, 136)] {
            let field = graph.constant(Kind::ConstInt32(shape as i32));
            let mut state = State::default();
            state.insert(
                receiver,
                Object {
                    shape,
                    fields: smallvec::smallvec![field],
                },
            );
            exits.insert(block, state);
        }
        let mut decisions = Some(Vec::new());
        let mut escaped = Rejections::new(&mut decisions);
        let Some(Entry::Merge(state, phis)) = entry_state(&graph, join, &exits, &mut escaped)
        else {
            panic!("join must inspect both states");
        };
        assert!(state.is_empty() && phis.is_empty());
        assert!(escaped.ids.contains(&receiver));
        let decisions = decisions.unwrap();
        assert_eq!(decisions.len(), 1);
        assert_eq!(decisions[0].receiver, receiver);
        assert_eq!(decisions[0].cause, Cause::ShapeMerge(join));
    }

    #[test]
    fn numeric_virtual_fields_preserve_typed_values_recovery_and_required_observation() {
        for (observing, read_repr) in [
            (false, Repr::Tagged),
            (false, Repr::Float64),
            (true, Repr::Float64),
            (false, Repr::Int32),
        ] {
            let mut graph = Graph::default();
            let block = graph.new_block();
            let place = |graph: &mut Graph, kind, inputs: &[NodeId], repr| {
                let node = graph.add_node(kind, inputs, repr);
                graph.node_mut(node).block = Some(block);
                graph.block_mut(block).body.push(node);
                node
            };
            let callee = graph.constant(Kind::ConstTagged(otter_vm::Value::undefined().to_bits()));
            let value = graph.constant(Kind::ConstFloat64((-0.0f64).to_bits()));
            let receiver = place(
                &mut graph,
                Kind::NewReceiver(otter_vm::jit::JitReceiverAllocationPlan {
                    new_target_function_id: 1,
                    new_target_is_class: false,
                    family_id: 1,
                    family_cell: 8,
                    receiver_shape: 128,
                    initial_field_count: 1,
                    inline_capacity: 1,
                    prototype_validity: None,
                    prototype_root: 16,
                }),
                &[callee],
                Repr::Tagged,
            );
            let owners: Box<[_]> = if observing {
                Box::new([(
                    128,
                    FieldStoreOwner {
                        owner_shape: 128,
                        stored_shapes: Default::default(),
                        nullish_mask: 0,
                        int32: true,
                        double: false,
                        int32_constant: None,
                    },
                )])
            } else {
                Box::default()
            };
            let field = FieldLocation::inline(0);
            let store = place(
                &mut graph,
                Kind::StoreDoubleOwnField {
                    field,
                    atom: 1,
                    owners,
                },
                &[receiver, value],
                Repr::None,
            );
            let load = place(
                &mut graph,
                if read_repr == Repr::Float64 {
                    Kind::LoadNumberOwnField {
                        field,
                        atom: 1,
                        double_only: true,
                    }
                } else {
                    Kind::LoadOwnField { field, atom: 1 }
                },
                &[receiver],
                read_repr,
            );
            let state = graph.add_frame_state(FrameState {
                pc: 3,
                byte_pc: 12,
                function_id: 1,
                register_count: 1,
                registers: vec![(0, receiver)],
                caller: None,
            });
            let check = place(&mut graph, Kind::CheckDependencies, &[], Repr::None);
            graph.node_mut(check).eager = Some(state);
            let returned = graph.add_node(Kind::Return, &[load], Repr::None);
            graph.node_mut(returned).block = Some(block);
            graph.block_mut(block).control = Some(returned);
            let view = JitCompileSnapshot::without_feedback(1, 0, 0, vec![]);
            eliminate_allocations(&mut graph, &[block], &[], &view, &[], true);
            let elided = !observing && read_repr != Repr::Int32;
            super::super::receiver_admission::recheck(&mut graph, &view, &[]);
            let [decision] = graph.receiver_decisions.as_slice() else {
                panic!("one receiver")
            };
            assert_eq!(decision.receiver, receiver);
            assert_eq!(
                decision.cause,
                if observing {
                    Cause::ObservingStore {
                        at: store,
                        shape: 128,
                    }
                } else if elided {
                    Cause::Virtualized
                } else {
                    Cause::IncompatibleLoad(load)
                }
            );
            let text = graph.dump(&[block]);
            assert_eq!(
                text.matches("; escape::eliminate_allocations receiver=")
                    .count(),
                1
            );
            assert_eq!(
                text.contains("after=field_store_selection::finalize observation=Required"),
                observing
            );
            assert_eq!(
                matches!(graph.node(receiver).kind, Kind::CheckReceiverPlan(_)),
                elided
            );
            assert_eq!(graph.block(block).body.contains(&store), !elided);
            if elided {
                let result = graph.node(returned).inputs[0];
                if read_repr == Repr::Float64 {
                    assert_eq!(result, value);
                } else {
                    assert_eq!(graph.node(result).kind, Kind::Float64ToTagged);
                    assert_eq!(graph.node(result).inputs.as_slice(), &[value]);
                    let narrow = place(
                        &mut graph,
                        Kind::CheckedNumberToInt32,
                        &[result],
                        Repr::Int32,
                    );
                    graph.node_mut(narrow).eager = Some(state);
                    fold_conversions(&mut graph, &[block]);
                    assert_eq!(
                        graph.node(narrow).kind,
                        Kind::CheckedFloat64ToInt32,
                        "the peeled numeric check must still reject -0"
                    );
                    assert_eq!(graph.node(narrow).inputs.as_slice(), &[value]);
                    assert_eq!(graph.node(narrow).eager, Some(state));
                }
                let virtual_object = graph
                    .frame_state(graph.node(check).eager.unwrap())
                    .registers[0]
                    .1;
                assert!(matches!(
                    graph.node(virtual_object).kind,
                    Kind::Virtual(otter_vm::deopt::VirtualObjectKind::Shaped { shape: 128 })
                ));
                assert_eq!(graph.node(virtual_object).inputs.as_slice(), &[value]);
            }
        }
    }
}
