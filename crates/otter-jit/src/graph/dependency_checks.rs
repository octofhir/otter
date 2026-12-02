//! Monotone facts as code dependencies: one flag test per effect region.
//!
//! The builder places a stability, field-summary or context-slot proof
//! before every use of such a fact, as if each re-read its word after any
//! operation that may have run code, and an inherited method load names the
//! prototype-chain validity cell it relies on, as does an Array method call
//! whose pinned prototype's chain proves its builtin, and a dictionary global
//! object read the slot-layout proof it reads through. A fixed-buffer access
//! also depends on the isolate never having detached a local buffer. The generation
//! subscribes to those facts at installation, and a writer that breaks one
//! sets its dependency flag. This pass collects the facts as the
//! generation's dependencies and keeps one flag test where a fact is first
//! relied on since entry or since a node that can break one; every other
//! proof goes, and method loads read no validity cell.
//!
//! # Contents
//! - [`place`] — rewrite proofs into flag tests and return the dependencies.
//! - [`place_on_incoming_paths`] — test only unchecked paths at a merge.
//!
//! # Invariants
//! - Calls, JavaScript, observing stores, literal births, watched context
//!   writes and closure births can continue after breaking a subscribed fact.
//!   They begin a new unchecked region. Collection and interrupt polls never
//!   fire code dependencies.
//! - A block entered from outside the graph (function or OSR entry) or with
//!   no predecessor starts unchecked; a join is checked only when every
//!   predecessor leaves checked.
//! - One transfer is computed for each block. The fixed point reads only
//!   those transfers and predecessor state, with no scan of IR nodes.
//! - Method uses include each distinct eager/lazy frame state once.
//! - A method load of a proved receiver whose value nothing reads, frame
//!   states included, goes like a proof.
//! - Each removed proof is dominated, within an effect-free stretch, by a
//!   kept test, and keeps no frame state. A method load or layout-proved
//!   global read reached unchecked gets a test of its own before it,
//!   leaving through its eager state.
//!
//! # See also
//! - [`otter_vm::code_dependencies`] for subscription and firing.
//! - [`super::builder_field_type`] for where proofs are placed.

use std::collections::BTreeSet;
use std::sync::Arc;

use otter_vm::JitCompileSnapshot;
use otter_vm::native_abi::{
    ARRAY_BUFFER_DETACH_PROTECTOR_IDENTITY, ARRAY_INDEX_ACCESSOR_PROTECTOR_IDENTITY,
    CodeDependency, CodeDependencyKind,
};

use super::dominators::Dominators;
use super::ir::{BlockId, FrameState, FrameStateId, Graph, Kind, NodeId, Repr};

/// Whether `node` can continue after breaking a subscribed fact. A collection
/// fires no dependency.
fn breaks_facts(graph: &Graph, node: NodeId) -> bool {
    let kind = &graph.node(node).kind;
    let properties = kind.properties();
    if properties.call || properties.runs_js {
        return true;
    }
    match kind {
        // A literal's initial values seed its shape's field types.
        Kind::StoreNamedProperty { .. }
        | Kind::NoteContextWrite(_)
        | Kind::NewClosure
        | Kind::NewObjectLiteral { .. } => true,
        Kind::StoreOwnField { owners, .. } | Kind::StoreDoubleOwnField { owners, .. } => {
            !owners.is_empty()
        }
        _ => false,
    }
}

fn is_proof(kind: &Kind, buffer_protected: bool) -> bool {
    matches!(
        kind,
        Kind::CheckStableShapes(_)
            | Kind::CheckFieldTypes(_)
            | Kind::CheckContextSlot { .. }
            | Kind::CheckClosureContext(_)
    ) || (buffer_protected && *kind == Kind::CheckArrayBufferProtector)
}

/// The validity cell an inherited method load, an Array method call through
/// its pinned prototype or a dictionary global object read relies on.
fn method_validity(
    view: &JitCompileSnapshot,
    inline_views: &[Arc<JitCompileSnapshot>],
    graph: &Graph,
    node: NodeId,
) -> Option<usize> {
    if let Kind::LoadGlobalBinding(byte_pc) = graph.node(node).kind {
        return global_layout_validity(
            super::metadata::source_view(view, inline_views, graph, node),
            byte_pc,
        );
    }
    if let Kind::ArrayPush(Some(byte_pc)) | Kind::ArrayPushMany(byte_pc) | Kind::ArrayPop(byte_pc) =
        graph.node(node).kind
    {
        return super::metadata::source_view(view, inline_views, graph, node)
            .guarded_method_calls
            .get(&byte_pc)?
            .holder_validity
            .map(|validity| validity.address);
    }
    let Kind::LoadGuardedMethod {
        byte_pc, target, ..
    } = graph.node(node).kind
    else {
        return None;
    };
    super::metadata::source_view(view, inline_views, graph, node)
        .method_targets
        .get(&byte_pc)?
        .get(usize::from(target))?
        .guard
        .prototype_validity
        .map(|validity| validity.address)
}

/// The slot-layout proof a global-object binding read at `byte_pc` reads
/// through: the code subscribes to it instead of guarding the layout.
pub(crate) fn global_layout_validity(view: &JitCompileSnapshot, byte_pc: u32) -> Option<usize> {
    match view.binding_hit_proofs.get(&byte_pc)? {
        otter_vm::jit::BindingHitProof::GlobalObject {
            dictionary: true,
            layout: Some(layout),
            ..
        } => Some(layout.address),
        _ => None,
    }
}

/// Rewrite proofs into dependency tests, guard subscribed method loads, and
/// return the facts in a deterministic order.
pub(crate) fn place(
    graph: &mut Graph,
    view: &JitCompileSnapshot,
    inline_views: &[Arc<JitCompileSnapshot>],
) -> Box<[CodeDependency]> {
    let buffer_protected = view.array_buffer_detach_protected;
    let mut facts = BTreeSet::new();
    let mut methods = vec![false; graph.nodes.len()];
    let mut breaks = vec![false; graph.nodes.len()];
    // None preserves the incoming state. The last check or break in the
    // block sets a constant state for all incoming paths.
    let mut transfer = vec![None; graph.blocks.len()];
    for (index, block) in graph.blocks.iter().enumerate() {
        for &node in &block.body {
            let address = method_validity(view, inline_views, graph, node);
            let push = view.array_index_push_protected
                && matches!(graph.node(node).kind, Kind::ArrayPush(_));
            let dependent = address.is_some() || push;
            methods[node.0 as usize] = dependent;
            let breaks_fact = breaks_facts(graph, node);
            breaks[node.0 as usize] = breaks_fact;
            if breaks_fact {
                transfer[index] = Some(false);
            } else if dependent || is_proof(&graph.node(node).kind, buffer_protected) {
                transfer[index] = Some(true);
            }
            if push {
                facts.insert((
                    CodeDependencyKind::Protector as u16,
                    ARRAY_INDEX_ACCESSOR_PROTECTOR_IDENTITY,
                    0,
                ));
            }
            if let Some(address) = address {
                facts.insert((
                    CodeDependencyKind::PrototypeValidity as u16,
                    0,
                    address as u64,
                ));
                continue;
            }
            match &graph.node(node).kind {
                Kind::CheckStableShapes(shapes) => {
                    facts.extend(
                        shapes
                            .iter()
                            .map(|&shape| (CodeDependencyKind::ShapeStable as u16, shape, 1)),
                    );
                }
                Kind::CheckFieldTypes(guards) => {
                    facts.extend(guards.iter().map(|guard| {
                        (
                            CodeDependencyKind::FieldType as u16,
                            guard.owner_shape,
                            u64::from(guard.expected as u8),
                        )
                    }));
                }
                &Kind::CheckClosureContext(function_id) => {
                    facts.insert((CodeDependencyKind::ClosureContext as u16, function_id, 0));
                }
                &Kind::CheckContextSlot { watch, slot } => {
                    facts.insert((
                        CodeDependencyKind::ContextSlot as u16,
                        watch,
                        u64::from(slot),
                    ));
                }
                Kind::CheckArrayBufferProtector if buffer_protected => {
                    facts.insert((
                        CodeDependencyKind::Protector as u16,
                        ARRAY_BUFFER_DETACH_PROTECTOR_IDENTITY,
                        0,
                    ));
                }
                _ => {}
            }
        }
    }
    if facts.is_empty() {
        return Box::new([]);
    }
    let count = graph.blocks.len();
    let checked_out = checked_exits(graph, &transfer);
    let mut tests = Vec::new();
    let mut removed = Vec::new();
    let mut guarded_loads = Vec::new();
    for block in 0..count {
        let mut checked = entry_state(graph, &checked_out, block);
        for &node in &graph.blocks[block].body {
            if is_proof(&graph.node(node).kind, buffer_protected) {
                if checked {
                    removed.push(node);
                } else {
                    tests.push(node);
                    checked = true;
                }
            } else if methods[node.0 as usize] && !checked {
                guarded_loads.push((block, node));
                checked = true;
            }
            // A guarded birth may itself widen observed field summaries;
            // a guarded generated call can execute arbitrary JavaScript.
            if breaks[node.0 as usize] {
                checked = false;
            }
        }
    }
    for node in tests {
        let data = graph.node_mut(node);
        data.kind = Kind::CheckDependencies;
        data.inputs.clear();
        data.repr = Repr::None;
    }
    for (block, load) in guarded_loads {
        let (pc, origin, eager) = {
            let data = graph.node(load);
            (data.pc, data.origin, data.eager)
        };
        let test = graph.add_node(Kind::CheckDependencies, &[], Repr::None);
        let data = graph.node_mut(test);
        data.pc = pc;
        data.origin = origin;
        data.eager = eager;
        data.block = Some(super::ir::BlockId(block as u32));
        let body = &mut graph.blocks[block].body;
        let index = body
            .iter()
            .position(|&node| node == load)
            .expect("a placed method load");
        body.insert(index, test);
    }
    let removed: rustc_hash::FxHashSet<NodeId> = removed.into_iter().collect();
    for &node in &removed {
        let data = graph.node_mut(node);
        data.block = None;
        data.eager = None;
    }
    for block in &mut graph.blocks {
        block.body.retain(|node| !removed.contains(node));
    }
    // Uses in discarded proof states no longer keep methods or their
    // context loads alive. Every admitted chain proof now has its own
    // dominating test, including one inserted directly before a live read.
    for (index, protected) in methods.iter_mut().enumerate() {
        *protected &= matches!(
            graph.nodes[index].kind,
            Kind::LoadGuardedMethod {
                receiver_proved: true,
                ..
            }
        );
    }
    if methods.contains(&true) {
        super::dead_values::remove_after_dependencies(graph, &methods);
    }
    facts
        .into_iter()
        .map(|(kind, identity, expected)| CodeDependency {
            kind: match kind {
                kind if kind == CodeDependencyKind::ShapeStable as u16 => {
                    CodeDependencyKind::ShapeStable
                }
                kind if kind == CodeDependencyKind::FieldType as u16 => {
                    CodeDependencyKind::FieldType
                }
                kind if kind == CodeDependencyKind::ContextSlot as u16 => {
                    CodeDependencyKind::ContextSlot
                }
                kind if kind == CodeDependencyKind::ClosureContext as u16 => {
                    CodeDependencyKind::ClosureContext
                }
                kind if kind == CodeDependencyKind::Protector as u16 => {
                    CodeDependencyKind::Protector
                }
                _ => CodeDependencyKind::PrototypeValidity,
            },
            identity,
            expected,
        })
        .collect()
}

fn entry_state(graph: &Graph, checked_out: &[bool], block: usize) -> bool {
    let predecessors = &graph.blocks[block].predecessors;
    !predecessors.is_empty()
        && predecessors
            .iter()
            .all(|predecessor| checked_out[predecessor.0 as usize])
}

/// Start optimistic away from the entries and lower until no block changes.
fn checked_exits(graph: &Graph, transfer: &[Option<bool>]) -> Vec<bool> {
    let mut checked = vec![true; transfer.len()];
    loop {
        let mut changed = false;
        for (block, &transfer) in transfer.iter().enumerate() {
            let out = transfer.unwrap_or_else(|| entry_state(graph, &checked, block));
            changed |= checked[block] != out;
            checked[block] = out;
        }
        if !changed {
            return checked;
        }
    }
}

/// A merge can reuse its checked paths when the first flag test can resume
/// from an incoming edge. Copy only onto unconditional edges that need it.
pub(super) fn place_on_incoming_paths(graph: &mut Graph, layout: &[BlockId]) {
    let transfer: Vec<_> = graph
        .blocks
        .iter()
        .map(|block| {
            block.body.iter().rev().find_map(|&node| {
                if graph.node(node).kind == Kind::CheckDependencies {
                    Some(true)
                } else if breaks_facts(graph, node) {
                    Some(false)
                } else {
                    None
                }
            })
        })
        .collect();
    if !transfer.contains(&Some(true)) {
        return;
    }
    let checked = checked_exits(graph, &transfer);
    let dominators = Dominators::compute(graph, layout);
    for &block in layout {
        let data = graph.block(block);
        if data.predecessors.len() < 2 || !data.predecessors.iter().any(|p| checked[p.0 as usize]) {
            continue;
        }
        let Some(test) = first_movable_test(graph, &data.body) else {
            continue;
        };
        let Some(state) = graph.node(test).eager else {
            continue;
        };
        let mut edges = Vec::new();
        let admitted = data
            .predecessors
            .iter()
            .copied()
            .enumerate()
            .all(|(index, predecessor)| {
                if checked[predecessor.0 as usize] {
                    return true;
                }
                if !graph
                    .block(predecessor)
                    .control
                    .is_some_and(|control| graph.node(control).kind == Kind::Jump(block))
                {
                    return false;
                }
                let Some(frames) =
                    edge_frames(graph, &dominators, state, (block, predecessor, index))
                else {
                    return false;
                };
                edges.push((predecessor, frames));
                true
            });
        if !admitted {
            continue;
        }
        for (predecessor, frames) in edges {
            let mut caller_state = None;
            for mut frame in frames.into_iter().rev() {
                if let Some(caller) = &mut frame.caller {
                    caller.state = caller_state.expect("cloned caller state");
                }
                caller_state = Some(graph.add_frame_state(frame));
            }
            let copied = graph.add_node(Kind::CheckDependencies, &[], Repr::None);
            let (pc, origin) = (graph.node(test).pc, graph.node(test).origin);
            let data = graph.node_mut(copied);
            data.pc = pc;
            data.origin = origin;
            data.block = Some(predecessor);
            data.eager = caller_state;
            graph.block_mut(predecessor).body.push(copied);
        }
        graph.block_mut(block).body.retain(|&node| node != test);
        let data = graph.node_mut(test);
        data.block = None;
        data.eager = None;
    }
}

fn first_movable_test(graph: &Graph, body: &[NodeId]) -> Option<NodeId> {
    for &node in body {
        let data = graph.node(node);
        if data.kind == Kind::CheckDependencies {
            return Some(node);
        }
        let props = data.kind.properties();
        if breaks_facts(graph, node)
            || data.eager.is_some()
            || data.lazy.is_some()
            || props.may_collect
            || props.writes
        {
            break;
        }
    }
    None
}

fn edge_frames(
    graph: &Graph,
    dominators: &Dominators,
    mut state: FrameStateId,
    (merge, predecessor, index): (BlockId, BlockId, usize),
) -> Option<Vec<FrameState>> {
    let mut frames = Vec::new();
    loop {
        let mut frame = graph.frame_state(state).clone();
        let mut available = true;
        frame.for_each_value_mut(|value| {
            let data = graph.node(*value);
            if data.block == Some(merge) && data.kind == Kind::Phi {
                *value = data.inputs[index];
            }
            let data = graph.node(*value);
            available &= if let Some(block) = data.block {
                dominators.dominates(block, predecessor)
            } else {
                matches!(
                    data.kind,
                    Kind::ConstTagged(_) | Kind::ConstInt32(_) | Kind::ConstFloat64(_)
                )
            };
        });
        if !available {
            return None;
        }
        let caller = frame.caller.as_ref().map(|caller| caller.state);
        frames.push(frame);
        state = match caller {
            Some(state) => state,
            None => return Some(frames),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::field_store::FieldStoreOwner;
    use crate::graph::ir::{BlockId, FrameState};
    use otter_vm::jit::JitFieldTypeGuard;
    use smallvec::smallvec;

    fn append(graph: &mut Graph, block: BlockId, kind: Kind) -> NodeId {
        let node = graph.add_node(kind, &[], Repr::None);
        let state = graph.add_frame_state(FrameState {
            function_id: 1,
            pc: 0,
            byte_pc: 0,
            register_count: 0,
            registers: Vec::new(),
            caller: None,
        });
        let data = graph.node_mut(node);
        data.block = Some(block);
        data.eager = Some(state);
        graph.block_mut(block).body.push(node);
        node
    }

    fn guard(owner_shape: u32, expected: u64) -> JitFieldTypeGuard {
        JitFieldTypeGuard {
            owner_shape,
            expected,
        }
    }

    fn generic() -> Kind {
        Kind::Generic {
            pc: 0,
            registers: Box::new([]),
        }
    }

    fn observing_store() -> Kind {
        Kind::StoreOwnField {
            field: otter_vm::object::FieldLocation::inline(0),
            atom: 0,
            owners: Box::new([(
                40,
                FieldStoreOwner {
                    owner_shape: 48,
                    stored_shapes: SmallVec::new(),
                    nullish_mask: 0,
                    int32: false,
                    double: false,
                    int32_constant: None,
                },
            )]),
        }
    }

    fn kinds(graph: &Graph, block: BlockId) -> Vec<&Kind> {
        graph
            .block(block)
            .body
            .iter()
            .map(|&node| &graph.node(node).kind)
            .collect()
    }

    use smallvec::SmallVec;

    fn view() -> JitCompileSnapshot {
        JitCompileSnapshot::without_feedback(0, 0, 0, vec![])
    }

    #[test]
    fn incoming_tests_rebuild_the_value_from_the_unchecked_path() {
        use crate::graph::ir::{BranchKind, Condition};

        let mut graph = Graph::default();
        let entry = graph.new_block();
        let checked = graph.new_block();
        let unchecked = graph.new_block();
        let merge = graph.new_block();
        let left = graph.constant(Kind::ConstInt32(1));
        let right = graph.constant(Kind::ConstInt32(2));
        let branch = graph.add_node(
            Kind::Branch {
                kind: BranchKind::Int32(Condition::Equal),
                if_true: checked,
                if_false: unchecked,
            },
            &[left, right],
            Repr::None,
        );
        graph.node_mut(branch).block = Some(entry);
        graph.block_mut(entry).control = Some(branch);
        for predecessor in [checked, unchecked] {
            graph.block_mut(predecessor).predecessors.push(entry);
            let jump = graph.add_node(Kind::Jump(merge), &[], Repr::None);
            graph.node_mut(jump).block = Some(predecessor);
            graph.block_mut(predecessor).control = Some(jump);
        }
        graph
            .block_mut(merge)
            .predecessors
            .extend([checked, unchecked]);
        let phi = graph.add_node(Kind::Phi, &[left, right], Repr::Int32);
        graph.node_mut(phi).block = Some(merge);
        graph.block_mut(merge).phis.push(phi);
        append(&mut graph, checked, Kind::CheckDependencies);
        append(&mut graph, unchecked, generic());
        let test = append(&mut graph, merge, Kind::CheckDependencies);
        let state = graph.node(test).eager.unwrap();
        graph.frame_states[state.0 as usize]
            .registers
            .push((0, phi));

        place_on_incoming_paths(&mut graph, &[entry, checked, unchecked, merge]);

        assert!(graph.block(merge).body.is_empty());
        assert_eq!(graph.block(checked).body.len(), 1);
        let &[_, copied] = graph.block(unchecked).body.as_slice() else {
            panic!("test after the unchecked call");
        };
        let copied = graph.node(copied);
        assert_eq!(copied.kind, Kind::CheckDependencies);
        assert_eq!(
            graph.frame_state(copied.eager.unwrap()).registers,
            [(0, right)]
        );
    }

    #[test]
    fn cached_buffer_accesses_subscribe_and_recheck_after_javascript() {
        let mut graph = Graph::default();
        let entry = graph.new_block();
        append(&mut graph, entry, Kind::CheckArrayBufferProtector);
        append(&mut graph, entry, Kind::CheckArrayBufferProtector);
        append(&mut graph, entry, generic());
        append(&mut graph, entry, Kind::CheckArrayBufferProtector);
        let mut view = view();
        view.array_buffer_detach_protected = true;
        let dependencies = place(&mut graph, &view, &[]);
        assert_eq!(
            kinds(&graph, entry),
            [
                &Kind::CheckDependencies,
                &generic(),
                &Kind::CheckDependencies,
            ]
        );
        assert_eq!(
            dependencies.as_ref(),
            &[CodeDependency::epoch(
                CodeDependencyKind::Protector,
                ARRAY_BUFFER_DETACH_PROTECTOR_IDENTITY,
                0,
            )]
        );
    }

    #[test]
    fn one_test_per_effect_region_and_the_facts_are_the_dependencies() {
        let mut graph = Graph::default();
        let entry = graph.new_block();
        append(&mut graph, entry, Kind::CheckStableShapes(smallvec![8]));
        append(
            &mut graph,
            entry,
            Kind::CheckFieldTypes(Box::new([guard(16, 0x184)])),
        );
        append(&mut graph, entry, generic());
        append(&mut graph, entry, Kind::CheckStableShapes(smallvec![8]));
        append(&mut graph, entry, Kind::CheckStableShapes(smallvec![24]));
        let dependencies = place(&mut graph, &view(), &[]);
        assert_eq!(
            kinds(&graph, entry),
            [
                &Kind::CheckDependencies,
                &generic(),
                &Kind::CheckDependencies
            ]
        );
        assert_eq!(
            dependencies
                .iter()
                .map(|dependency| (dependency.kind, dependency.identity, dependency.expected))
                .collect::<Vec<_>>(),
            [
                (CodeDependencyKind::ShapeStable, 8, 1),
                (CodeDependencyKind::ShapeStable, 24, 1),
                (CodeDependencyKind::FieldType, 16, 0x84),
            ]
        );
    }

    #[test]
    fn joins_and_back_edges_stay_checked_only_without_breaking_nodes() {
        // entry -> header <-> body; the body observes a field summary.
        let mut graph = Graph::default();
        let entry = graph.new_block();
        let header = graph.new_block();
        let body = graph.new_block();
        let quiet = graph.new_block();
        append(&mut graph, entry, Kind::CheckStableShapes(smallvec![8]));
        graph.block_mut(header).predecessors = vec![entry, body];
        graph.block_mut(header).is_loop = true;
        append(&mut graph, header, Kind::CheckStableShapes(smallvec![8]));
        graph.block_mut(body).predecessors = vec![header];
        append(&mut graph, body, observing_store());
        // A second loop whose body breaks nothing keeps its entry's test.
        graph.block_mut(quiet).predecessors = vec![body, quiet];
        append(&mut graph, quiet, Kind::CheckStableShapes(smallvec![8]));
        place(&mut graph, &view(), &[]);
        assert_eq!(kinds(&graph, entry), [&Kind::CheckDependencies]);
        assert_eq!(kinds(&graph, header), [&Kind::CheckDependencies]);
        assert_eq!(kinds(&graph, quiet), [&Kind::CheckDependencies]);
        let mut graph = Graph::default();
        let entry = graph.new_block();
        let header = graph.new_block();
        append(&mut graph, entry, Kind::CheckStableShapes(smallvec![8]));
        graph.block_mut(header).predecessors = vec![entry, header];
        append(
            &mut graph,
            header,
            Kind::CheckFieldTypes(Box::new([guard(16, 4)])),
        );
        place(&mut graph, &view(), &[]);
        assert!(kinds(&graph, header).is_empty());
    }

    #[test]
    fn a_context_slot_store_reopens_the_region_of_a_slot_constant() {
        let mut graph = Graph::default();
        let entry = graph.new_block();
        let constant = Kind::CheckContextSlot { watch: 5, slot: 2 };
        append(&mut graph, entry, constant.clone());
        append(
            &mut graph,
            entry,
            Kind::CheckContextSlot { watch: 5, slot: 3 },
        );
        append(&mut graph, entry, Kind::NoteContextWrite(2));
        append(&mut graph, entry, constant);
        let dependencies = place(&mut graph, &view(), &[]);
        assert_eq!(
            kinds(&graph, entry),
            [
                &Kind::CheckDependencies,
                &Kind::NoteContextWrite(2),
                &Kind::CheckDependencies
            ]
        );
        assert_eq!(
            dependencies
                .iter()
                .map(|dependency| (dependency.kind, dependency.identity, dependency.expected))
                .collect::<Vec<_>>(),
            [
                (CodeDependencyKind::ContextSlot, 5, 2),
                (CodeDependencyKind::ContextSlot, 5, 3),
            ]
        );
    }

    #[test]
    fn a_closure_birth_reopens_the_source_context_fact_region() {
        let mut graph = Graph::default();
        let entry = graph.new_block();
        append(&mut graph, entry, Kind::CheckClosureContext(7));
        append(
            &mut graph,
            entry,
            Kind::CheckContextSlot { watch: 5, slot: 2 },
        );
        append(&mut graph, entry, Kind::NewClosure);
        append(&mut graph, entry, Kind::CheckClosureContext(7));
        let dependencies = place(&mut graph, &view(), &[]);
        assert_eq!(
            kinds(&graph, entry),
            [
                &Kind::CheckDependencies,
                &Kind::NewClosure,
                &Kind::CheckDependencies,
            ]
        );
        assert!(dependencies.contains(&CodeDependency {
            kind: CodeDependencyKind::ClosureContext,
            identity: 7,
            expected: 0,
        }));
    }

    #[test]
    fn an_allocation_between_a_proof_and_its_use_adds_no_test() {
        let mut graph = Graph::default();
        let entry = graph.new_block();
        append(&mut graph, entry, Kind::CheckStableShapes(smallvec![8]));
        for kind in [
            Kind::NewObject,
            Kind::NewArrayEmpty,
            Kind::NewArrayLiteral,
            Kind::PrimitiveAdd {
                input_strings: [false; 2],
            },
            Kind::CopyContext,
        ] {
            append(&mut graph, entry, kind);
        }
        append(&mut graph, entry, Kind::CheckStableShapes(smallvec![8]));
        append(
            &mut graph,
            entry,
            Kind::CheckFieldTypes(Box::new([guard(16, 4)])),
        );
        // A literal seeds field summaries; a cached load may run a getter.
        let literal = Kind::NewObjectLiteral { fields: None };
        let load = Kind::LoadPropertyCached {
            pc: 0,
            length: false,
        };
        append(&mut graph, entry, literal.clone());
        append(&mut graph, entry, Kind::CheckStableShapes(smallvec![8]));
        append(&mut graph, entry, load.clone());
        append(&mut graph, entry, Kind::CheckStableShapes(smallvec![8]));
        place(&mut graph, &view(), &[]);
        assert_eq!(
            kinds(&graph, entry),
            [
                &Kind::CheckDependencies,
                &Kind::NewObject,
                &Kind::NewArrayEmpty,
                &Kind::NewArrayLiteral,
                &Kind::PrimitiveAdd {
                    input_strings: [false; 2]
                },
                &Kind::CopyContext,
                &literal,
                &Kind::CheckDependencies,
                &load,
                &Kind::CheckDependencies,
            ]
        );
    }

    #[test]
    fn a_layout_proved_global_read_is_tested_once_per_effect_region() {
        let mut view = view();
        let global = |layout: Option<otter_vm::jit::JitPrototypeValidity>| {
            otter_vm::jit::BindingHitProof::GlobalObject {
                shape: 3,
                dictionary: layout.is_some(),
                field: otter_vm::object::FieldLocation::overflow(2),
                global_lexical_epoch: 0,
                writable: true,
                layout,
            }
        };
        let cell = otter_vm::jit::JitPrototypeValidity {
            address: 0x1000,
            identity: 9,
        };
        view.binding_hit_proofs.insert(12, global(Some(cell)));
        view.binding_hit_proofs.insert(20, global(None));
        let mut graph = Graph::default();
        let entry = graph.new_block();
        for kind in [
            Kind::LoadGlobalBinding(12),
            Kind::LoadGlobalBinding(12),
            generic(),
            Kind::LoadGlobalBinding(20),
            Kind::LoadGlobalBinding(12),
        ] {
            append(&mut graph, entry, kind);
        }
        let dependencies = place(&mut graph, &view, &[]);
        assert_eq!(
            kinds(&graph, entry),
            [
                &Kind::CheckDependencies,
                &Kind::LoadGlobalBinding(12),
                &Kind::LoadGlobalBinding(12),
                &generic(),
                &Kind::LoadGlobalBinding(20),
                &Kind::CheckDependencies,
                &Kind::LoadGlobalBinding(12),
            ]
        );
        assert_eq!(
            dependencies.as_ref(),
            [CodeDependency {
                kind: CodeDependencyKind::PrototypeValidity,
                identity: 0,
                expected: 0x1000,
            }]
        );
    }

    #[test]
    fn a_graph_without_facts_keeps_its_nodes() {
        let mut graph = Graph::default();
        let entry = graph.new_block();
        append(&mut graph, entry, generic());
        assert!(place(&mut graph, &view(), &[]).is_empty());
        assert_eq!(kinds(&graph, entry), [&generic()]);
    }
}
