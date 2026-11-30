//! Native sequential numeric writes to an otherwise private Array.
//!
//! # Contents
//! - Recognize a fresh array filled by a single-latch, unit-step loop.
//! - Allow consumers after the last store, including method resolution.
//! - Preserve the original store's eager state and install the prototype guard.
//! - Carry the known loop bound to the first collecting capacity reservation.
//! - Classify loop-invariant source arrays once for direct Int32 reads.
//! - Batch the stores of one immutable String into consecutive Int32 slots.
//! - Batch discarded native pushes of a bounded Latin-1 string span.
//!
//! # Invariants
//! A fresh array's sequential writes start at zero, including an optional
//! peeled first store. It cannot escape before that loop finishes, so its
//! length equals the induction variable. A push loop instead reads the
//! destination's own length and advances by the number of appended units.
//! A batch runs no JavaScript or GC between writes. Prototype effects remain
//! guarded, and an allocating miss keeps the original source state.
//!
//! # See also
//! - `super::keyed_indices` preserves unboxed operands for other keyed sites.

use super::builder::LoopHeader;
use super::dominators::Dominators;
use super::ir::{BlockId, BranchKind, Condition, FrameState, Graph, Kind, NodeId, Repr};
use rustc_hash::FxHashSet;
use smallvec::SmallVec;

struct AppendLoop {
    bound: NodeId,
    store: NodeId,
    peeled: Option<NodeId>,
}

pub(super) fn specialize(
    graph: &mut Graph,
    layout: &[BlockId],
    headers: &[LoopHeader],
    osr_entry: Option<BlockId>,
) -> bool {
    let mut changed = false;
    let dominators = Dominators::compute(graph, layout);
    for header in headers {
        if let Some(plan) = recognize(graph, layout, &dominators, header.block) {
            apply_store(graph, plan.store, plan.bound, true);
            if let Some(store) = plan.peeled {
                apply_store(graph, store, plan.bound, true);
            }
            changed = true;
        } else if let Some(osr) = osr_entry {
            changed |= specialize_resumed(graph, &dominators, header, osr);
        }
    }
    changed
}

fn apply_store(graph: &mut Graph, store: NodeId, bound: NodeId, needs_protector: bool) {
    let data = graph.node(store);
    let block = data.block.expect("placed store");
    let eager = data.eager;
    let [array, key, value] = data.inputs[..] else {
        unreachable!("keyed store operands")
    };
    let (pc, origin) = (data.pc, data.origin);
    let key = raw_index(graph, key);
    let value = int32(graph, value).expect("recognized numeric value");
    if needs_protector {
        graph.position = pc;
        graph.origin = origin;
        let guard = graph.add_node(Kind::CheckArrayIndexProtector, &[], Repr::None);
        graph.node_mut(guard).eager = eager;
        graph.node_mut(guard).block = Some(block);
        let body = &mut graph.block_mut(block).body;
        let position = body
            .iter()
            .position(|&value| value == store)
            .expect("placed store");
        body.insert(position, guard);
    }
    let data = graph.node_mut(store);
    data.kind = Kind::StorePackedAppend { string_copy: false };
    data.lazy = None;
    data.inputs = [array, key, value, bound].into_iter().collect();
}

#[derive(Clone, Copy)]
struct SequentialStore {
    body: BlockId,
    index: NodeId,
    bound: NodeId,
    store: NodeId,
    array: NodeId,
}

fn sequential_store(graph: &Graph, header: BlockId) -> Option<SequentialStore> {
    let head = graph.block(header);
    let branch = graph.node(head.control?);
    let Kind::Branch {
        kind: BranchKind::Int32(Condition::Less),
        if_true: body,
        if_false,
    } = branch.kind
    else {
        return None;
    };
    if body == header || body == if_false || graph.block(body).predecessors.as_slice() != [header] {
        return None;
    }
    let [index, bound] = branch.inputs[..] else {
        return None;
    };
    if head.predecessors.last().copied() != Some(body)
        || graph.node(graph.block(body).control?).kind != Kind::JumpLoop(header)
    {
        return None;
    }
    let index_data = graph.node(index);
    if index_data.kind != Kind::Phi
        || index_data.block != Some(header)
        || index_data.repr != Repr::Int32
    {
        return None;
    }
    let increment = *index_data.inputs.last()?;
    let change = graph.node(increment);
    if change.block != Some(body)
        || !matches!(change.kind, Kind::Int32Add | Kind::Int32AddWrapping)
        || !change.inputs.contains(&index)
        || !change
            .inputs
            .iter()
            .any(|&input| constant(graph, input) == Some(1))
    {
        return None;
    }
    // The body is the entire cycling path. It runs the store identified by
    // its induction index, with any independent work before or after it.
    let (store, array) = find_store(graph, body, |value| value == index)?;
    Some(SequentialStore {
        body,
        index,
        bound,
        store,
        array,
    })
}

fn recognize(
    graph: &Graph,
    layout: &[BlockId],
    dominators: &Dominators,
    header: BlockId,
) -> Option<AppendLoop> {
    let SequentialStore {
        index,
        bound,
        store,
        array,
        ..
    } = sequential_store(graph, header)?;
    let [entry, _] = graph.block(header).predecessors[..] else {
        return None;
    };
    let [init, _] = graph.node(index).inputs[..] else {
        return None;
    };
    let allocation = graph.node(array);
    let allocation_block = allocation.block?;
    if allocation.kind != Kind::NewArrayEmpty || !dominators.dominates(allocation_block, entry) {
        return None;
    }
    let peeled = match constant(graph, init)? {
        0 => None,
        1 => {
            let (first, first_array) =
                find_store(graph, entry, |value| constant(graph, value) == Some(0))?;
            if first_array != array {
                return None;
            }
            Some(first)
        }
        _ => return None,
    };
    // An external consumer is safe once the loop has finished and another
    // visit has to allocate a new array. For example, a final slice may
    // invoke user code on the completed prefix before returning it.
    let Kind::Branch { if_false: exit, .. } = graph.node(graph.block(header).control?).kind else {
        return None;
    };
    let mut reaches_store = FxHashSet::default();
    let mut pending = vec![header];
    while let Some(block) = pending.pop() {
        if reaches_store.insert(block) && block != allocation_block {
            pending.extend(graph.block(block).predecessors.iter().copied());
        }
    }
    for &block in layout {
        if !reaches_store.contains(&block) && dominators.dominates(exit, block) {
            continue;
        }
        let data = graph.block(block);
        for &node in data.phis.iter().chain(&data.body).chain(&data.control) {
            if node != store
                && Some(node) != peeled
                && graph.node(node).kind != Kind::Return
                && graph.node(node).inputs.contains(&array)
            {
                return None;
            }
        }
    }

    Some(AppendLoop {
        bound,
        store,
        peeled,
    })
}

/// Re-prove the prefix for a loop that can enter with interpreter-owned
/// storage. Both entry paths check their exact length, kind and source
/// protector. Between checks and stores, the cycling path may neither
/// publish another mutation nor call out to code that could change either
/// array, its layout or the prototype proof.
fn specialize_resumed(
    graph: &mut Graph,
    dominators: &Dominators,
    header: &LoopHeader,
    osr: BlockId,
) -> bool {
    let Some(plan) = sequential_store(graph, header.block) else {
        return false;
    };
    let Some(entries) = resumed_entries(graph, dominators, header, osr, plan) else {
        return false;
    };
    let origin = graph.node(plan.store).origin;
    for (block, array, index, state) in entries {
        graph.position = state.pc;
        graph.origin = origin;
        let state = graph.add_frame_state(state);
        let guard = graph.add_node(Kind::CheckPackedAppendEntry, &[array, index], Repr::None);
        let data = graph.node_mut(guard);
        data.eager = Some(state);
        data.block = Some(block);
        graph.block_mut(block).body.push(guard);
    }
    apply_store(graph, plan.store, plan.bound, false);
    true
}

type ResumedEntry = (BlockId, NodeId, NodeId, FrameState);

fn resumed_entries(
    graph: &Graph,
    dominators: &Dominators,
    header: &LoopHeader,
    osr: BlockId,
    plan: SequentialStore,
) -> Option<SmallVec<[ResumedEntry; 2]>> {
    let SequentialStore {
        body,
        index,
        store,
        array,
        ..
    } = plan;
    let head = graph.block(header.block);
    let parents = head.predecessors.as_slice();
    let [a, b, _] = *parents else {
        return None;
    };
    let outer_state = graph.frame_state(header.state);
    let receiver = graph.node(array);
    if !header.hoist
        || outer_state.caller.is_some()
        || ![a, b].contains(&osr)
        || receiver.kind != Kind::Phi
        || receiver.block != Some(header.block)
        || receiver.inputs.last() != Some(&array)
        || head
            .body
            .iter()
            .chain(&graph.block(body).body)
            .any(|&node| {
                let props = graph.node(node).kind.properties();
                node != store && (props.call || props.runs_js || props.writes || props.may_collect)
            })
    {
        return None;
    }
    let mut result = SmallVec::new();
    for (edge, predecessor) in [a, b].into_iter().enumerate() {
        if graph.node(graph.block(predecessor).control?).kind != Kind::Jump(header.block) {
            return None;
        }
        let receiver_input = receiver.inputs[edge];
        let index_input = graph.node(index).inputs[edge];
        let kind = &graph.node(receiver_input).kind;
        let admitted = if predecessor == osr {
            matches!(kind, Kind::InitialRegister(_))
        } else {
            *kind == Kind::NewArrayEmpty
        };
        if !admitted {
            return None;
        }
        let mut state = outer_state.clone();
        for (register, value) in &mut state.registers {
            if let Some(&(_, phi)) = header.phis.iter().find(|&&(r, _)| r == *register) {
                *value = graph.node(phi).inputs[edge];
            }
            if let Some(definition) = graph.node(*value).block
                && !dominators.dominates(definition, predecessor)
            {
                return None;
            }
        }
        result.push((predecessor, receiver_input, index_input, state));
    }
    Some(result)
}

fn find_store(
    graph: &Graph,
    block: BlockId,
    index: impl Fn(NodeId) -> bool,
) -> Option<(NodeId, NodeId)> {
    let mut candidates = graph.block(block).body.iter().filter_map(|&node| {
        let data = graph.node(node);
        if !matches!(data.kind, Kind::StoreKeyedCached { .. }) {
            return None;
        }
        let [array, key, value] = data.inputs[..] else {
            return None;
        };
        (index(int32(graph, key).unwrap_or(key)) && int32(graph, value).is_some())
            .then_some((node, array))
    });
    let candidate = candidates.next()?;
    candidates.next().is_none().then_some(candidate)
}

fn raw_index(graph: &mut Graph, key: NodeId) -> NodeId {
    if let Some(index) = int32(graph, key) {
        index
    } else {
        let value = constant(graph, key).expect("recognized constant index");
        graph.constant(Kind::ConstInt32(value))
    }
}

fn int32(graph: &Graph, id: NodeId) -> Option<NodeId> {
    let data = graph.node(id);
    if data.kind == Kind::Int32ToTagged {
        Some(data.inputs[0])
    } else if data.repr == Repr::Int32 {
        Some(id)
    } else {
        None
    }
}

fn constant(graph: &Graph, id: NodeId) -> Option<i32> {
    match graph.node(id).kind {
        Kind::ConstInt32(value) => Some(value),
        Kind::ConstTagged(bits) => otter_vm::Value::from_bits(bits).as_number()?.as_exact_i32(),
        _ => None,
    }
}

/// The private destination was allocated after the incoming source value.
/// A loop whose only mutation is the packed store cannot change that source
/// through an alias. Its layout stays valid over GC, while each load reads
/// the freshly relocated base. Unknown layouts keep the full read path.
pub(super) fn classify_reads(graph: &mut Graph, layout: &[BlockId], headers: &[LoopHeader]) {
    let dominators = Dominators::compute(graph, layout);
    for header in headers {
        let head = graph.block(header.block);
        let Some(branch) = head.control else { continue };
        let branch = graph.node(branch);
        let Kind::Branch {
            kind: BranchKind::Int32(Condition::Less),
            if_true: body,
            ..
        } = branch.kind
        else {
            continue;
        };
        let [index, bound] = branch.inputs[..] else {
            continue;
        };
        let [entry, back] = head.predecessors[..] else {
            continue;
        };
        if back != body
            || graph.block(body).predecessors.as_slice() != [header.block]
            || !graph
                .block(body)
                .control
                .is_some_and(|node| graph.node(node).kind == Kind::JumpLoop(header.block))
            || !graph
                .node(bound)
                .block
                .is_none_or(|block| dominators.dominates(block, entry))
        {
            continue;
        }
        let data = graph.node(index);
        if data.kind != Kind::Phi
            || data.block != Some(header.block)
            || constant(graph, data.inputs[0]) != Some(0)
        {
            continue;
        }
        let nodes = &graph.block(body).body;
        let mut stores = nodes.iter().copied().filter(|&node| {
            matches!(
                graph.node(node).kind,
                Kind::StorePackedAppend { string_copy: false }
            )
        });
        let Some(store) = stores.next() else { continue };
        let output = graph.node(store).inputs[0];
        if stores.next().is_some()
            || graph.node(store).inputs[1] != index
            || graph.node(store).inputs[3] != bound
            || graph.node(output).kind != Kind::NewArrayEmpty
            || head.body.iter().chain(nodes).any(|&node| {
                let props = graph.node(node).kind.properties();
                node != store && (props.call || props.runs_js || props.writes || props.may_collect)
            })
        {
            continue;
        }
        let reads = nodes
            .iter()
            .copied()
            .filter(|&node| {
                let data = graph.node(node);
                data.kind == Kind::LoadOwnInt32Element
                    && data.inputs.len() == 2
                    && data.inputs[1] == index
                    && matches!(graph.node(data.inputs[0]).kind, Kind::InitialRegister(_))
                    && graph
                        .node(data.inputs[0])
                        .block
                        .is_some_and(|block| dominators.dominates(block, entry))
            })
            .collect::<SmallVec<[NodeId; 2]>>();
        for read in reads {
            let data = graph.node(read);
            let source = data.inputs[0];
            (graph.position, graph.origin) = (data.pc, data.origin);
            let mode = graph.add_node(Kind::DenseInt32ReadMode, &[source, bound], Repr::Int32);
            graph.node_mut(mode).block = Some(entry);
            graph.block_mut(entry).body.push(mode);
            graph.node_mut(read).inputs.push(mode);
        }
    }
}

/// Consume at most this many source backedges between normal poll checks.
pub(super) const MAX_STRING_COPY_STEP: u8 = 64;

/// Batch loops whose sole effect is writing charCodeAt(i) to a fresh Array.
/// The scalar read and store remain as the fallback for ropes, interrupted
/// work or a full slab. A wide sequential string copies UTF-16 units exactly.
pub(super) fn batch_string_copies(graph: &mut Graph, headers: &[LoopHeader]) {
    for header in headers {
        let Some((store, step, source)) = string_copy(graph, header.block) else {
            continue;
        };
        let node = graph.node_mut(store);
        node.kind = Kind::StorePackedAppend { string_copy: true };
        node.repr = Repr::Int32;
        node.inputs.push(source);
        let position = usize::from(constant_input_is_one(graph, step, 1));
        let node = graph.node_mut(step);
        node.inputs[position] = store;
        node.kind = Kind::Int32AddWrapping;
        node.eager = None;
    }
}

/// A counted loop of exact native pushes can append several checked
/// Latin-1 units to the same tagged slab. The scalar operation stays the
/// fallback and supplies the single step when the span is unavailable.
pub(super) fn batch_string_pushes(graph: &mut Graph, headers: &[LoopHeader]) {
    for header in headers {
        let Some((push, increment, source, index, bound)) = string_push(graph, header.block) else {
            continue;
        };
        let replacement = graph.node_mut(push);
        replacement.kind = Kind::ArrayPushStringSpan;
        replacement.repr = Repr::Int32;
        replacement.inputs.extend([index, bound, source]);
        let step = graph.node_mut(increment);
        step.inputs = [index, push].into_iter().collect();
        step.kind = Kind::Int32AddWrapping;
        step.eager = None;
    }
}

fn string_push(graph: &Graph, header: BlockId) -> Option<(NodeId, NodeId, NodeId, NodeId, NodeId)> {
    let head = graph.block(header);
    let branch = graph.node(head.control?);
    let Kind::Branch {
        kind: BranchKind::Int32(Condition::Less),
        if_true: body,
        ..
    } = branch.kind
    else {
        return None;
    };
    let [index, bound] = branch.inputs[..] else {
        return None;
    };
    let induction = graph.node(index);
    let data = graph.block(body);
    if !head.body.is_empty()
        || data.predecessors.as_slice() != [header]
        || head.predecessors.last().copied() != Some(body)
        || graph.node(data.control?).kind != Kind::JumpLoop(header)
        || !graph.node(data.control?).inputs.is_empty()
        || induction.kind != Kind::Phi
        || induction.block != Some(header)
    {
        return None;
    }
    let increment = *induction.inputs.last()?;
    let step = graph.node(increment);
    if step.block != Some(body)
        || !matches!(step.kind, Kind::Int32Add | Kind::Int32AddWrapping)
        || !step.inputs.contains(&index)
        || !step.inputs.iter().any(|&x| constant(graph, x) == Some(1))
    {
        return None;
    }
    let push = *data
        .body
        .iter()
        .find(|&&id| graph.node(id).kind == Kind::ArrayPush(None))?;
    let [array, boxed] = graph.node(push).inputs[..] else {
        return None;
    };
    let boxed_result = graph.node(boxed);
    if boxed_result.kind != Kind::Int32ToTagged || boxed_result.block != Some(body) {
        return None;
    }
    let code = boxed_result.inputs[0];
    let character = graph.node(code);
    let [source, position] = character.inputs[..] else {
        return None;
    };
    if position != index
        || character.block != Some(body)
        || !matches!(
            character.kind,
            Kind::StringCharCodeAt {
                code_point: false,
                ..
            }
        )
    {
        return None;
    }
    for &node in &data.body {
        let data = graph.node(node);
        match data.kind {
            Kind::LoadNamedProperty { .. } if data.inputs.as_slice() == [array] => {}
            Kind::CheckGuardedMethod(_) if data.inputs.as_slice() == [source] => {}
            Kind::CheckDependencies => {}
            Kind::CheckNative(..) if data.inputs.len() == 1 => {
                let method = graph.node(data.inputs[0]);
                if method.block != Some(body)
                    || !matches!(method.kind, Kind::LoadNamedProperty { .. })
                    || method.inputs.as_slice() != [array]
                {
                    return None;
                }
            }
            _ if [code, boxed, push, increment].contains(&node) => {}
            _ => return None,
        }
    }
    // Replacing a discarded push result with a step must leave the original
    // Number available to every real consumer and frame reconstruction.
    let mut read = graph
        .nodes
        .iter()
        .any(|node| node.block.is_some() && node.inputs.contains(&push));
    for frame in &graph.frame_states {
        let mut frame = frame.clone();
        frame.for_each_value_mut(|value| read |= *value == push);
    }
    (!read).then_some((push, increment, source, index, bound))
}

fn constant_input_is_one(graph: &Graph, node: NodeId, position: usize) -> bool {
    constant(graph, graph.node(node).inputs[position]) == Some(1)
}

fn string_copy(graph: &Graph, header: BlockId) -> Option<(NodeId, NodeId, NodeId)> {
    let head = graph.block(header);
    let test = graph.node(head.control?);
    let Kind::Branch {
        kind: BranchKind::Int32(Condition::Less),
        if_true: body,
        ..
    } = test.kind
    else {
        return None;
    };
    let [index, bound] = test.inputs[..] else {
        return None;
    };
    let length = graph.node(bound);
    if length.kind != Kind::LoadStringLength
        || graph.node(index).kind != Kind::Phi
        || graph.node(index).block != Some(header)
    {
        return None;
    }
    let source = length.inputs[0];
    let data = graph.block(body);
    if data.predecessors.as_slice() != [header]
        || graph.node(data.control?).kind != Kind::JumpLoop(header)
        || !graph.node(data.control?).inputs.is_empty()
    {
        return None;
    }
    let [.., step] = graph.node(index).inputs[..] else {
        return None;
    };
    if graph.node(step).block != Some(body)
        || !matches!(
            graph.node(step).kind,
            Kind::Int32Add | Kind::Int32AddWrapping
        )
        || !graph.node(step).inputs.contains(&index)
        || !(constant_input_is_one(graph, step, 0) || constant_input_is_one(graph, step, 1))
    {
        return None;
    }
    let mut store = None;
    for &node in &data.body {
        let instr = graph.node(node);
        match instr.kind {
            Kind::StorePackedAppend { string_copy: false }
                if store.is_none() && instr.inputs[1] == index && instr.inputs[3] == bound =>
            {
                store = Some(node);
            }
            Kind::StringCharCodeAt {
                code_point: false, ..
            } if instr.inputs.as_slice() == [source, index] => {}
            Kind::CheckGuardedMethod(_) if instr.inputs.as_slice() == [source] => {}
            Kind::CheckArrayIndexProtector => {}
            _ if node == step => {}
            _ => return None,
        }
    }
    let store = store?;
    let unit = graph.node(graph.node(store).inputs[2]);
    (matches!(
        unit.kind,
        Kind::StringCharCodeAt {
            code_point: false,
            ..
        }
    ) && unit.block == Some(body)
        && unit.inputs.as_slice() == [source, index])
    .then_some((store, step, source))
}
