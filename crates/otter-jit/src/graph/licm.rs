//! Loop-invariant code motion: a node every iteration computes from the
//! same inputs over memory the loop never writes runs once, in a pre-header
//! every entry into the loop passes.
//!
//! # Contents
//! - [`hoist_invariants`] — per loop, innermost first: the pre-header and
//!   the nodes moved into it.
//! - Track constant-index writes to disjoint slots of the same storage.
//!
//! # Invariants
//! - The loop's writes are the union of its nodes' [`effects::clobberize`]
//!   writes. A loop that writes the world (a call, or a slow path that may
//!   run JavaScript) moves nothing. A node moves only when it writes
//!   nothing, reads no heap the loop writes, cannot call, throw or collect,
//!   and every input is defined before the loop, moved before it, or a header
//!   phi the loop never changes, which it reads as the value entering the
//!   loop. A raw element base is read past nothing that collects
//!   ([`effects::AbstractHeap::Movement`]); the back edge's poll is a
//!   no-allocation leaf (`STUB_JIT_BACKEDGE_POLL`).
//! - Reads of the activation record (`this`, window registers, actual
//!   arguments) stay where the builder put them: an entry that resumes an
//!   existing record, the OSR entry among them, reaches the pre-header before
//!   the record holds what the loop reads.
//! - A node that dereferences an input on the strength of an earlier proof
//!   moves only when no guard of that input stays in the loop ahead of it,
//!   and either its block runs on every iteration and before every exit
//!   from the loop, or each input is proved by a guard moved ahead of it or
//!   was itself moved. A tagged own-field read can also use an exact
//!   entry shape when its source's field plan covers that shape and no path
//!   from the guard to the read can change the map word.
//! - The pre-header merges every entering edge, the OSR entry included,
//!   with a phi wherever the edges bring different values; the header's
//!   back edges stay its last predecessors. Nothing moves out of a loop that
//!   an entry, such as the OSR entry into an inner loop, reaches without
//!   passing its header: that entry reaches the header again along a back
//!   edge, past no pre-header, so no value the pre-header defines would
//!   reach the blocks after the header on its path.
//! - For a bitwise-AND index, a nonnegative invariant operand below the
//!   invariant length bounds every result. A failed entry check resumes
//!   the original loop with its unchanged per-access JavaScript semantics.
//! - A moved check leaves to the loop header with the values entering the
//!   loop, so the interpreter runs the iteration the check guarded. A
//!   header that already left optimized code for a reason a check raises
//!   keeps that check in the loop: its next compile checks where the value
//!   is used.
//!
//! # See also
//! - [`super::effects`] — the abstract heaps of reads and writes.
//! - [`super::dominators`] — which loop blocks run every iteration.
//! - [`super::phi_repr`] — checks entry values of untagged phis on their
//!   entering edges.
//! - [`super::builder::LoopHeader`] — the loop facts this pass reads.

use std::sync::Arc;

use otter_vm::JitCompileSnapshot;
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;

use super::builder::LoopHeader;
use super::dominators::{self, Dominators};
use super::effects::{self, AbstractHeap, HeapSet};
use super::element_alias::SlotWrites;
use super::ir::{BlockId, FrameState, FrameStateId, Graph, Kind, NodeId, Repr};
use super::node_set::NodeSet;

/// Move the invariant nodes of every loop in `loop_headers` into a
/// pre-header placed before the loop in `layout`.
pub(crate) fn hoist_invariants(
    graph: &mut Graph,
    layout: &mut Vec<BlockId>,
    loop_headers: &[LoopHeader],
    view: &JitCompileSnapshot,
    inline_views: &[Arc<JitCompileSnapshot>],
) {
    let mut loops: Vec<(&LoopHeader, usize)> = loop_headers
        .iter()
        .map(|header| (header, loop_body(graph, header.block).len()))
        .collect();
    // Inner loops first: what leaves an inner loop, its pre-header
    // included, may leave its outer one too. A prior exit only excludes
    // the checks that can raise its reason, not the whole loop.
    loops.sort_by_key(|&(_, size)| size);
    let mut dominators = None;
    for (header, _) in loops {
        let body = loop_body(graph, header.block);
        hoist_loop(
            graph,
            layout,
            header,
            &body,
            view,
            inline_views,
            &mut dominators,
        );
    }
}

/// The blocks of the loop headed by `header`: the header and every block
/// that reaches one of its back edges without passing the header.
pub(crate) fn loop_body(graph: &Graph, header: BlockId) -> FxHashSet<BlockId> {
    let mut body = FxHashSet::default();
    body.insert(header);
    let mut work: Vec<BlockId> = graph
        .block(header)
        .predecessors
        .iter()
        .copied()
        .filter(|&predecessor| {
            graph.block(predecessor).control.is_some_and(|control| {
                matches!(graph.node(control).kind, Kind::JumpLoop(target) if target == header)
            })
        })
        .collect();
    while let Some(block) = work.pop() {
        if body.insert(block) {
            work.extend(graph.block(block).predecessors.iter().copied());
        }
    }
    body
}

/// Whether an entry reaches a block of `body` without passing `header`:
/// a body block other than the header with no predecessor, such as the OSR
/// entry into an inner loop. Such a loop moves nothing.
fn entry_bypasses_header(graph: &Graph, header: BlockId, body: &FxHashSet<BlockId>) -> bool {
    body.iter()
        .any(|&block| block != header && graph.block(block).predecessors.is_empty())
}

/// Whether a check moved to the pre-header may leave at the loop header: no
/// earlier optimized code left there for a reason this check raises.
fn may_leave_at_header(kind: &Kind, header: &LoopHeader) -> bool {
    use otter_vm::native_abi::ExitReason as R;
    let reasons: &[R] = match kind {
        Kind::CheckShapes { .. }
        | Kind::CheckArrayBufferProtector
        | Kind::CheckArrayIndexProtector
        | Kind::CheckElements { .. }
        | Kind::LoadArrayLength { .. }
        | Kind::LoadTypedArrayLength
        | Kind::LoadGuardedMethod { .. }
        | Kind::LoadNamedProperty { .. }
        | Kind::LoadGlobalBinding(_)
        | Kind::LoadArrayExpando(_)
        | Kind::LoadFunctionBag
        | Kind::LoadFunctionBagCell(_) => return header.hoist,
        Kind::LoadShapedProperty { .. } => &[R::OwnDataMiss],
        Kind::CheckedNumberToInt32
        | Kind::CheckedTaggedToFloat64
        | Kind::CheckedFloat64ToInt32
        | Kind::CheckNumber
        | Kind::CheckString => return header.speculate,
        Kind::CheckedTaggedToIndex | Kind::CheckedFloat64ToIndex => {
            if !header.speculate {
                return false;
            }
            &[R::InvalidElementIndex]
        }
        Kind::CheckBounds => &[R::BoundsGuard],
        Kind::LoadStringLength => &[R::TypeMismatch],
        Kind::Int32Add | Kind::Int32Sub | Kind::Int32Negate => &[R::Int32Overflow, R::NegativeZero],
        Kind::Int32Mul
        | Kind::Int32MulIdentifyZeros
        | Kind::Int32Div
        | Kind::Int32Mod
        | Kind::Int32ShiftRightLogical => &[R::Int32Overflow, R::NegativeZero, R::TypeMismatch],
        Kind::CheckFunction { .. }
        | Kind::LoadClassConstructor
        | Kind::CheckCellValue(_)
        | Kind::CheckSymbolAtom(_)
        | Kind::CheckTaggedBits(_)
        | Kind::CheckNative(..)
        | Kind::CheckFunctionPrototypeCall(_)
        | Kind::CheckGuardedMethod(_)
        | Kind::CheckClosureContext(_) => &[R::IdentityGuard],
        Kind::CheckFieldTypes(_)
        | Kind::CheckContextSlot { .. }
        | Kind::CheckStableShapes(_)
        | Kind::CheckDependencies => &[R::DependencyChanged],
        // A check whose reasons are not listed moves only out of a header
        // that never left.
        _ => return header.exit_reasons.is_empty(),
    };
    !reasons
        .iter()
        .any(|reason| header.exit_reasons.contains(reason))
}

/// Every heap a node of the loop body may write.
fn loop_writes(graph: &Graph, body: &FxHashSet<BlockId>) -> (HeapSet, SlotWrites) {
    let mut writes = HeapSet::default();
    let mut slots = SlotWrites::default();
    for &block in body {
        for &node in &graph.block(block).body {
            for heap in effects::clobberize(&graph.node(node).kind).writes {
                writes.add(heap);
                if heap == AbstractHeap::World {
                    return (writes, SlotWrites::Unknown);
                }
                if heap.overlaps(AbstractHeap::Elements) {
                    slots.record(graph, node);
                }
            }
        }
    }
    (writes, slots)
}

/// Whether `block` runs on every iteration that reaches a back edge and on
/// no path that leaves the loop before it: it dominates every back edge, and
/// no edge out of the body is reachable from the header around it.
fn control_equivalent(
    graph: &Graph,
    dominators: &Dominators,
    header: BlockId,
    body: &FxHashSet<BlockId>,
    latches: &[BlockId],
    block: BlockId,
) -> bool {
    if !latches
        .iter()
        .all(|&latch| dominators.dominates(block, latch))
    {
        return false;
    }
    if block == header {
        return true;
    }
    let mut seen: FxHashSet<BlockId> = FxHashSet::default();
    let mut work = vec![header];
    while let Some(current) = work.pop() {
        if current == block || !seen.insert(current) {
            continue;
        }
        let next = dominators::successors(graph, current);
        let leaves = graph.block(current).control.is_some_and(|control| {
            matches!(graph.node(control).kind, Kind::Return | Kind::Deopt(_))
        });
        if leaves || next.iter().any(|successor| !body.contains(successor)) {
            return false;
        }
        work.extend(next.into_iter().filter(|&successor| successor != header));
    }
    true
}

/// Walk back through the single entry edge while the map words stay
/// unchanged. A nearer exact check wins if a value had several checks.
fn entry_shape_checks(
    graph: &Graph,
    mut entry: BlockId,
    dominators: &Dominators,
) -> FxHashMap<NodeId, NodeId> {
    let mut result = FxHashMap::default();
    if !dominators.reachable(entry) {
        return result;
    }
    loop {
        for &node in graph.block(entry).body.iter().rev() {
            let data = graph.node(node);
            if let Kind::CheckShapes { .. } = data.kind {
                result.entry(data.inputs[0]).or_insert(node);
            } else if effects::clobberize(&data.kind)
                .writes
                .iter()
                .any(|heap| heap.overlaps(AbstractHeap::MapWords))
            {
                return result;
            }
        }
        let [predecessor] = graph.block(entry).predecessors.as_slice() else {
            return result;
        };
        if dominators.immediate(entry) != Some(*predecessor) {
            return result;
        }
        entry = *predecessor;
    }
}

fn entry_proves_field(
    graph: &Graph,
    node: NodeId,
    checks: &FxHashMap<NodeId, NodeId>,
    view: &JitCompileSnapshot,
    inline_views: &[Arc<JitCompileSnapshot>],
) -> bool {
    let data = graph.node(node);
    let Kind::LoadOwnField { field, atom } = data.kind else {
        return false;
    };
    // Int32 fields also rely on a semantic field-type dependency. The
    // exact layout alone is enough to read the full tagged word.
    if data.repr != Repr::Tagged {
        return false;
    }
    let Some(&check) = checks.get(&data.inputs[0]) else {
        return false;
    };
    let Kind::CheckShapes { shapes, .. } = &graph.node(check).kind else {
        unreachable!("entry shape check");
    };
    let source = super::metadata::source_view(view, inline_views, graph, node);
    let Some(instruction) = source.instructions.get(data.pc as usize) else {
        return false;
    };
    super::feedback::own_data_load(source, instruction.byte_pc, Some(shapes)).is_some_and(|plan| {
        plan.projection == otter_vm::jit::PropertyStorageProjection::Receiver
            && field == plan.field
            && atom == plan.atom
            && shapes.iter().all(|shape| plan.shapes.contains(shape))
    })
}

fn hoist_loop(
    graph: &mut Graph,
    layout: &mut Vec<BlockId>,
    header: &LoopHeader,
    body: &FxHashSet<BlockId>,
    view: &JitCompileSnapshot,
    inline_views: &[Arc<JitCompileSnapshot>],
    dominance: &mut Option<Dominators>,
) {
    // An entry into the body that bypasses the header, the OSR entry into an
    // inner loop among them, reaches every block of the loop without the
    // pre-header: nothing moves.
    if entry_bypasses_header(graph, header.block, body) {
        return;
    }
    let (writes, slots) = loop_writes(graph, body);
    if writes.is_world() {
        return;
    }
    let predecessors = graph.block(header.block).predecessors.clone();
    let entering: SmallVec<[usize; 2]> = (0..predecessors.len())
        .filter(|&index| !body.contains(&predecessors[index]))
        .collect();
    if entering.is_empty() {
        return;
    }
    let latches: SmallVec<[BlockId; 2]> = predecessors
        .iter()
        .copied()
        .filter(|block| body.contains(block))
        .collect();
    let dominators = dominance.get_or_insert_with(|| Dominators::compute(graph, layout));
    let entry = match entering.as_slice() {
        [index] if !writes.overlaps(AbstractHeap::MapWords) => Some(predecessors[*index]),
        _ => None,
    };
    let mut entry_checks = None;
    // A header phi the loop never changes holds its entering value.
    let unchanged_phi = |graph: &Graph, value: NodeId| -> bool {
        let data = graph.node(value);
        data.kind == Kind::Phi
            && data.block == Some(header.block)
            && data
                .inputs
                .iter()
                .enumerate()
                .all(|(index, &input)| entering.contains(&index) || input == value)
    };
    let ordered: Vec<BlockId> = layout
        .iter()
        .copied()
        .filter(|block| body.contains(block))
        .collect();
    let mut moved: Vec<NodeId> = Vec::new();
    let mut moved_set = NodeSet::default();
    let mut checks: Vec<NodeId> = Vec::new();
    let mut masked_bounds = FxHashMap::default();
    // Values a guard that stays in the loop proves: what reads through them
    // stays behind that guard.
    let mut guarded_in_loop = NodeSet::default();
    // Values a guard moved to the pre-header proves there.
    let mut proved = NodeSet::default();
    for &block in &ordered {
        let mut equivalent = None;
        let nodes = &graph.block(block).body;
        let mut kept: Option<Vec<NodeId>> = None;
        for (index, &node) in nodes.iter().enumerate() {
            let data = graph.node(node);
            let effects = effects::clobberize(&data.kind);
            let properties = data.kind.properties();
            // A raw base input names movable storage only while nothing
            // collects; the move keeps tagged inputs alone.
            let raw_base = matches!(data.kind, Kind::LoadTaggedField(_))
                && data
                    .inputs
                    .first()
                    .is_some_and(|&input| graph.node(input).repr != Repr::Tagged);
            let movable = effects.writes.is_empty()
                && !properties.call
                && !properties.lazy_deopt
                && !properties.can_throw
                && !properties.may_collect
                && !raw_base
                && !matches!(data.kind, Kind::Generic { .. })
                && (!effects.reads_overlap(&writes)
                    || (effects.reads.as_slice() == [AbstractHeap::Elements]
                        && slots.disjoint(graph, &data.kind, &data.inputs)))
                && !effects.reads.contains(&AbstractHeap::Frame)
                && (!properties.eager_deopt || may_leave_at_header(&data.kind, header))
                && (!effects.derefs
                    || (data
                        .inputs
                        .iter()
                        .all(|input| !guarded_in_loop.contains(input))
                        && (data.inputs.iter().all(|input| {
                            proved.contains(input)
                                || moved_set.contains(input)
                                || graph.node(*input).block.is_none()
                        }) || *equivalent.get_or_insert_with(|| {
                            control_equivalent(
                                graph,
                                dominators,
                                header.block,
                                body,
                                &latches,
                                block,
                            )
                        })))
                    || (data.repr == Repr::Tagged
                        && matches!(data.kind, Kind::LoadOwnField { .. })
                        && entry.is_some_and(|entry| {
                            let checks = entry_checks.get_or_insert_with(|| {
                                entry_shape_checks(graph, entry, dominators)
                            });
                            entry_proves_field(graph, node, checks, view, inline_views)
                        })));
            let invariant_input = |&input: &NodeId| {
                graph
                    .node(input)
                    .block
                    .is_none_or(|block| !body.contains(&block))
                    || moved_set.contains(&input)
                    || unchanged_phi(graph, input)
            };
            let mut invariant = movable && data.inputs.iter().all(invariant_input);
            let mut mask = None;
            if !invariant && movable && data.kind == Kind::CheckBounds {
                let index = graph.node(data.inputs[0]);
                if index.kind == Kind::Int32BitAnd && invariant_input(&data.inputs[1]) {
                    mask = index.inputs.iter().copied().find(|id| {
                        invariant_input(id)
                            && !matches!(graph.node(*id).kind, Kind::ConstInt32(n) if n < 0)
                    });
                    invariant = mask.is_some();
                }
            }
            if !invariant {
                if effects.guard {
                    for &input in &data.inputs {
                        guarded_in_loop.insert(input);
                    }
                }
                if let Some(kept) = &mut kept {
                    kept.push(node);
                }
                continue;
            }
            kept.get_or_insert_with(|| nodes[..index].to_vec());
            if data.repr == Repr::None {
                if checks.iter().any(|&check| {
                    let previous = graph.node(check);
                    previous.kind == data.kind && previous.inputs == data.inputs
                }) {
                    continue;
                }
                checks.push(node);
            }
            if let Some(mask) = mask {
                // CheckBounds sign-extends before an unsigned comparison. A
                // successful check proves 0 <= (x & mask) <= mask < length.
                masked_bounds.insert(node, mask);
            } else if effects.guard {
                for &input in &data.inputs {
                    proved.insert(input);
                }
            }
            moved_set.insert(node);
            moved.push(node);
        }
        if let Some(kept) = kept {
            graph.block_mut(block).body = kept;
        }
    }
    if moved.is_empty() {
        return;
    }
    *dominance = None;
    let preheader = insert_preheader(graph, layout, header, &entering);
    let state = entry_state(graph, header);
    for node in moved {
        // A header phi the loop never changes is, here, the value the
        // pre-header brings it: its first input.
        let mut inputs = graph.node(node).inputs.clone();
        if let Some(&mask) = masked_bounds.get(&node) {
            inputs[0] = mask;
        }
        let rewired: SmallVec<[NodeId; 3]> = inputs
            .iter()
            .map(|&input| {
                let data = graph.node(input);
                let unchanged = data.kind == Kind::Phi
                    && data.block == Some(header.block)
                    && data.inputs[1..].iter().all(|&back| back == input);
                if unchanged { data.inputs[0] } else { input }
            })
            .collect();
        let data = graph.node_mut(node);
        data.inputs = rewired;
        data.block = Some(preheader);
        if data.eager.is_some() {
            data.eager = Some(state);
        }
        graph.block_mut(preheader).body.push(node);
    }
}

/// A block every entering edge of the loop goes through, placed just
/// before the header: the header's first predecessor, ahead of its back
/// edges, with a phi for each header phi whose entering values differ.
fn insert_preheader(
    graph: &mut Graph,
    layout: &mut Vec<BlockId>,
    header: &LoopHeader,
    entering: &[usize],
) -> BlockId {
    let preheader = graph.new_block();
    let predecessors = graph.block(header.block).predecessors.clone();
    let back_edges: SmallVec<[BlockId; 2]> = (0..predecessors.len())
        .filter(|index| !entering.contains(index))
        .map(|index| predecessors[index])
        .collect();
    graph.position = graph.frame_state(header.state).pc;
    graph.origin = 0;
    for phi in graph.block(header.block).phis.clone() {
        let inputs = graph.node(phi).inputs.clone();
        let entry: SmallVec<[NodeId; 2]> = entering.iter().map(|&index| inputs[index]).collect();
        let from_preheader = if entry.iter().all(|&value| value == entry[0]) {
            entry[0]
        } else {
            let repr = graph.node(phi).repr;
            let merged = graph.add_node(Kind::Phi, &entry, repr);
            graph.node_mut(merged).block = Some(preheader);
            graph.block_mut(preheader).phis.push(merged);
            merged
        };
        let mut rewired: SmallVec<[NodeId; 3]> = SmallVec::new();
        rewired.push(from_preheader);
        rewired.extend(
            (0..inputs.len())
                .filter(|index| !entering.contains(index))
                .map(|index| inputs[index]),
        );
        graph.node_mut(phi).inputs = rewired;
    }
    graph.block_mut(preheader).predecessors =
        entering.iter().map(|&index| predecessors[index]).collect();
    let mut header_predecessors = vec![preheader];
    header_predecessors.extend(back_edges);
    graph.block_mut(header.block).predecessors = header_predecessors;
    for &index in entering {
        let block = predecessors[index];
        let control = graph
            .block(block)
            .control
            .expect("an entering edge ends its block");
        match &mut graph.node_mut(control).kind {
            Kind::Jump(target) if *target == header.block => *target = preheader,
            Kind::Branch {
                if_true, if_false, ..
            } => {
                if *if_true == header.block {
                    *if_true = preheader;
                }
                if *if_false == header.block {
                    *if_false = preheader;
                }
            }
            other => unreachable!("an entering edge ends in {other:?}"),
        }
    }
    let jump = graph.add_node(Kind::Jump(header.block), &[], Repr::None);
    graph.node_mut(jump).block = Some(preheader);
    graph.block_mut(preheader).control = Some(jump);
    let position = layout
        .iter()
        .position(|&block| block == header.block)
        .expect("the header is laid out");
    layout.insert(position, preheader);
    preheader
}

/// The interpreter state at the loop header as the pre-header enters it:
/// the back edge's state with each phi bound to the pre-header's input.
pub(super) fn entry_state(graph: &mut Graph, header: &LoopHeader) -> FrameStateId {
    let back_edge = graph.frame_state(header.state).clone();
    let registers = back_edge
        .registers
        .iter()
        .map(|&(register, value)| {
            let entry_value = header
                .phis
                .iter()
                .find(|&&(phi_register, _)| phi_register == register)
                .map_or(value, |&(_, phi)| graph.node(phi).inputs[0]);
            (register, entry_value)
        })
        .collect();
    graph.add_frame_state(FrameState {
        registers,
        ..back_edge
    })
}
