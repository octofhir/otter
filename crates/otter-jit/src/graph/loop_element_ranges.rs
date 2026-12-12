//! Prove dense element bounds and unit-stride integer updates at loop entry.
//!
//! # Contents
//! - Recognize increasing and predecremented counted loops and their parallel
//!   Int32 inductions, including bodies with guarded branches.
//! - Check the first and last access to each invariant element length.
//! - Remove overflow guards on offsets proved by the incoming Int32 branch.
//! - Reuse a strict upper bound on reads of the same immutable String.
//! - Classify invariant dense arrays for exact Int32 reads once at loop entry.
//! - Start independent numeric loads ahead of the dependent arithmetic.
//!
//! # Invariants
//! - A dedicated entry edge dominates the loop, including an OSR entry that
//!   lands at its header. The original header state owns every failed proof.
//! - The body cannot call JavaScript, collect or alter element geometry.
//!   Dense storage, presence, ownership and write barriers keep their proofs.
//! - All endpoints are computed in signed 64-bit arithmetic. The final
//!   update of any rewritten induction fits Int32, including the backedge
//!   that exits. A loop with no trips needs no element bounds.
//! - Loads move only in a prefix with no guard, write or call. Memory reads
//!   remain in source order, including reads through shared buffer views.
//!
//! # See also
//! - `super::licm` hoists the element geometry and builds the entry state.
//! - `super::backedge_fuel` keeps the normal backedge budget and polls.

use super::builder::LoopHeader;
use super::dominators::Dominators;
use super::effects::{self, AbstractHeap};
use super::ir::{BlockId, BranchKind, Condition, FrameStateId, Graph, Kind, NodeId, Repr};
use otter_vm::{jit::JitElementRepr, native_abi::ExitReason};
use rustc_hash::FxHashSet;
use smallvec::SmallVec;

#[derive(Clone, Copy)]
struct Induction {
    phi: NodeId,
    first: NodeId,
    update: NodeId,
}

struct Range {
    index: Induction,
    length: NodeId,
    min_offset: i64,
    max_offset: i64,
}

struct CountedLoop {
    entry: BlockId,
    latch: BlockId,
    blocks: SmallVec<[BlockId; 8]>,
    origin: u16,
    first: NodeId,
    end: NodeId,
    inclusive: bool,
    counter_update: Option<NodeId>,
    stable_maps: bool,
}

pub(super) fn hoist(graph: &mut Graph, layout: &[BlockId], headers: &[LoopHeader]) {
    let dominators = Dominators::compute(graph, layout);
    let saved = (graph.position, graph.origin);
    for header in headers {
        if header.exit_reasons.contains(&ExitReason::BoundsGuard) {
            continue;
        }
        let Some(loop_) = counted_loop(graph, &dominators, header.block) else {
            continue;
        };
        let mut ranges: SmallVec<[Range; 4]> = SmallVec::new();
        let mut redundant: SmallVec<[(NodeId, Option<NodeId>); 8]> = SmallVec::new();
        let mut dense_reads: SmallVec<[(NodeId, Induction); 4]> = SmallVec::new();
        for &node in loop_
            .blocks
            .iter()
            .flat_map(|&block| &graph.block(block).body)
        {
            let check = graph.node(node);
            if loop_.stable_maps
                && check.kind == Kind::LoadOwnInt32Element
                && let [receiver, index] = check.inputs[..]
                && available(graph, &dominators, receiver, loop_.entry)
                && let Some(index) = induction(graph, header.block, loop_.latch, index)
                && available(graph, &dominators, index.first, loop_.entry)
            {
                dense_reads.push((node, index));
            }
            if check.kind != Kind::CheckBounds {
                continue;
            }
            let [index, length] = check.inputs[..] else {
                unreachable!("indexed bounds operands");
            };
            if !available(graph, &dominators, length, loop_.entry) {
                continue;
            }
            let (phi, offset, adjustment) = constant_offset(graph, index)
                .map_or((index, 0, None), |(phi, offset)| (phi, offset, Some(index)));
            let Some(index) = induction(graph, header.block, loop_.latch, phi) else {
                continue;
            };
            if !available(graph, &dominators, index.first, loop_.entry)
                || adjustment.is_some_and(|value| graph.node(value).block != check.block)
            {
                continue;
            }
            if let Some(range) = ranges
                .iter_mut()
                .find(|range| range.index.phi == phi && range.length == length)
            {
                range.min_offset = range.min_offset.min(offset);
                range.max_offset = range.max_offset.max(offset);
            } else {
                ranges.push(Range {
                    index,
                    length,
                    min_offset: offset,
                    max_offset: offset,
                });
            }
            redundant.push((node, adjustment));
        }
        let multiple_blocks = loop_.blocks.len() > 1;
        if redundant.len() < (if multiple_blocks { 1 } else { 2 }) && dense_reads.is_empty() {
            continue;
        }
        let state = super::licm::entry_state(graph, header);
        if !graph.all_state_operands(state, |value| {
            available(graph, &dominators, value, loop_.entry)
        }) {
            continue;
        }
        (graph.position, graph.origin) = (graph.frame_state(state).pc, loop_.origin);
        let trips = append_guard(
            graph,
            loop_.entry,
            state,
            Kind::CheckLoopTripCount {
                inclusive: loop_.inclusive,
            },
            &[loop_.first, loop_.end],
            Repr::Word,
        );
        if let Some(update) = loop_.counter_update
            && !ranges.is_empty()
        {
            // Each range guard consumes the trip count and rules out a
            // counter wrap, even on the final backedge.
            prove_offset(graph, update);
        }
        for range in ranges {
            append_guard(
                graph,
                loop_.entry,
                state,
                Kind::CheckLoopIndexRange {
                    min_offset: range.min_offset,
                    max_offset: range.max_offset,
                },
                &[range.index.first, trips, range.length],
                Repr::None,
            );
            prove_offset(graph, range.index.update);
        }
        for adjustment in redundant.iter().filter_map(|&(_, adjustment)| adjustment) {
            prove_offset(graph, adjustment);
        }
        for (read, index) in dense_reads {
            super::checked_element_load::classify_dense_read(
                graph,
                loop_.entry,
                read,
                index.first,
                trips,
            );
        }
        for body in loop_.blocks {
            graph
                .block_mut(body)
                .body
                .retain(|node| redundant.iter().all(|(check, _)| node != check));
            schedule_loads(graph, body);
        }
    }
    (graph.position, graph.origin) = saved;
}

fn counted_loop(graph: &Graph, dom: &Dominators, header: BlockId) -> Option<CountedLoop> {
    let head = graph.block(header);
    let [entry, latch] = head.predecessors[..] else {
        return None;
    };
    if graph.node(graph.block(latch).control?).kind != Kind::JumpLoop(header)
        || graph.node(graph.block(entry).control?).kind != Kind::Jump(header)
    {
        return None;
    }
    let members = super::licm::loop_body(graph, header);
    let mut condition_block = header;
    let branch = loop {
        let control = graph.node(graph.block(condition_block).control?);
        let Kind::Jump(next) = control.kind else {
            break control;
        };
        if next == header
            || !members.contains(&next)
            || graph.block(next).predecessors.as_slice() != [condition_block]
        {
            return None;
        }
        condition_block = next;
    };
    let Kind::Branch {
        kind: BranchKind::Int32(condition),
        if_true: body,
        if_false,
    } = branch.kind
    else {
        return None;
    };
    if !members.contains(&body)
        || members.contains(&if_false)
        || !dom.dominates(body, latch)
        || graph.block(body).predecessors.as_slice() != [condition_block]
    {
        return None;
    }
    let [left, right] = branch.inputs[..] else {
        return None;
    };
    let mut stable_maps = true;
    for &node in members.iter().flat_map(|&block| &graph.block(block).body) {
        let kind = &graph.node(node).kind;
        let props = kind.properties();
        if props.call || props.runs_js || props.may_collect {
            return None;
        }
        for &write in effects::clobberize(kind).writes.iter() {
            if write.overlaps(AbstractHeap::ElementStorage)
                || write.overlaps(AbstractHeap::ArrayLengths)
            {
                return None;
            }
            stable_maps &= !write.overlaps(AbstractHeap::MapWords);
        }
    }
    let (first, end, inclusive, counter_update) = match condition {
        Condition::Less | Condition::LessEqual => {
            let counter = induction(graph, header, latch, left)?;
            let mut limit = right;
            let bound = graph.node(limit);
            if bound.kind == Kind::Phi && bound.block == Some(header) && bound.inputs[1] == limit {
                limit = bound.inputs[0];
            }
            (
                counter.first,
                limit,
                condition == Condition::LessEqual,
                Some(counter.update),
            )
        }
        Condition::GreaterEqual if graph.node(right).kind == Kind::ConstInt32(0) => {
            // `while (--remaining >= 0)` takes exactly the positive entry
            // count. Leave the predecrement checked for an entry of MIN.
            let (counter, -1) = constant_offset(graph, left)? else {
                return None;
            };
            let phi = graph.node(counter);
            let [count, update] = phi.inputs[..] else {
                return None;
            };
            if phi.kind != Kind::Phi
                || phi.repr != Repr::Int32
                || phi.block != Some(header)
                || update != left
                || graph.node(update).block != Some(condition_block)
            {
                return None;
            }
            (right, count, false, None)
        }
        _ => return None,
    };
    if !available(graph, dom, first, entry) || !available(graph, dom, end, entry) {
        return None;
    }
    let mut blocks: SmallVec<_> = members
        .into_iter()
        .filter(|&block| dom.dominates(body, block))
        .collect();
    blocks.sort_unstable();
    Some(CountedLoop {
        entry,
        latch,
        blocks,
        origin: branch.origin,
        first,
        end,
        inclusive,
        counter_update,
        stable_maps,
    })
}

fn induction(graph: &Graph, header: BlockId, latch: BlockId, phi: NodeId) -> Option<Induction> {
    let node = graph.node(phi);
    if node.kind != Kind::Phi || node.repr != Repr::Int32 || node.block != Some(header) {
        return None;
    }
    let [first, update] = node.inputs[..] else {
        return None;
    };
    (graph.node(update).block == Some(latch) && constant_offset(graph, update) == Some((phi, 1)))
        .then_some(Induction { phi, first, update })
}

fn constant_offset(graph: &Graph, update: NodeId) -> Option<(NodeId, i64)> {
    let node = graph.node(update);
    let [left, right] = node.inputs[..] else {
        return None;
    };
    let constant = |value| match graph.node(value).kind {
        Kind::ConstInt32(n) => Some(i64::from(n)),
        _ => None,
    };
    match node.kind {
        Kind::Int32Add | Kind::Int32AddWrapping => constant(right)
            .map(|offset| (left, offset))
            .or_else(|| constant(left).map(|offset| (right, offset))),
        Kind::Int32Sub | Kind::Int32SubWrapping => constant(right).map(|offset| (left, -offset)),
        _ => None,
    }
}

fn available(graph: &Graph, dom: &Dominators, value: NodeId, entry: BlockId) -> bool {
    graph.node(value).block.map_or_else(
        || graph.node(value).kind.is_constant(),
        |def| dom.dominates(def, entry),
    )
}

fn append_guard(
    graph: &mut Graph,
    entry: BlockId,
    state: FrameStateId,
    kind: Kind,
    inputs: &[NodeId],
    repr: Repr,
) -> NodeId {
    let guard = graph.add_node(kind, inputs, repr);
    let node = graph.node_mut(guard);
    node.block = Some(entry);
    node.eager = Some(state);
    graph.block_mut(entry).body.push(guard);
    guard
}

fn prove_offset(graph: &mut Graph, update: NodeId) {
    let node = graph.node_mut(update);
    node.kind = match node.kind {
        Kind::Int32Add | Kind::Int32AddWrapping => Kind::Int32AddWrapping,
        Kind::Int32Sub | Kind::Int32SubWrapping => Kind::Int32SubWrapping,
        _ => unreachable!("checked induction offset"),
    };
    node.eager = None;
}

/// On an edge proving x < y, x+1 and y-1 cannot overflow. Constant
/// endpoints also bound larger offsets. This proof names the compared SSA
/// definitions, so another definition of the induction is never covered.
pub(super) fn prove_branch_offsets(graph: &mut Graph, layout: &[BlockId]) {
    for &pred in layout {
        let Some(control) = graph.block(pred).control else {
            continue;
        };
        let branch = graph.node(control);
        let Kind::Branch {
            kind: BranchKind::Int32(condition),
            if_true,
            if_false,
        } = branch.kind
        else {
            continue;
        };
        if if_true == if_false {
            continue;
        }
        let [left, right] = branch.inputs[..] else {
            continue;
        };
        for (edge, cmp) in [(if_true, condition), (if_false, condition.negate())] {
            if graph.block(edge).predecessors != [pred] || edge == pred {
                continue;
            }
            let (lo, hi) = match cmp {
                Condition::Less | Condition::LessEqual => (left, right),
                Condition::Greater | Condition::GreaterEqual => (right, left),
                _ => continue,
            };
            let gap = i64::from(matches!(cmp, Condition::Less | Condition::Greater));
            let upper = match graph.node(hi).kind {
                Kind::ConstInt32(limit) => limit,
                _ => i32::MAX,
            };
            let lower = match graph.node(lo).kind {
                Kind::ConstInt32(limit) => limit,
                _ => i32::MIN,
            };
            let up = i64::from(i32::MAX) - i64::from(upper) + gap;
            let down = i64::from(i32::MIN) - i64::from(lower) - gap;
            if up == 0 && down == 0 {
                continue;
            }
            for position in 0..graph.block(edge).body.len() {
                let id = graph.block(edge).body[position];
                // A signed comparison still admits negative indices. Keep
                // their slow path, including NaN or undefined at the call.
                if gap == 1
                    && graph.node(hi).kind == Kind::LoadStringLength
                    && graph.node(id).inputs[..] == [graph.node(hi).inputs[0], lo]
                    && let Kind::StringCharCodeAt { guard, .. } = &mut graph.node_mut(id).kind
                {
                    *guard = super::ir::StringIndexGuard::NonNegative;
                }
                if matches!(graph.node(id).kind, Kind::Int32Add | Kind::Int32Sub)
                    && let Some((value, offset)) = constant_offset(graph, id)
                    && ((value == lo && offset > 0 && offset <= up)
                        || (value == hi && offset < 0 && offset >= down))
                {
                    prove_offset(graph, id);
                }
            }
        }
    }
}

fn schedule_loads(graph: &mut Graph, block: BlockId) {
    let body = &graph.block(block).body;
    let prefix = body
        .split_at(
            body.iter()
                .position(|&node| {
                    let props = graph.node(node).kind.properties();
                    props.effectful || props.eager_deopt || props.call || props.may_collect
                })
                .unwrap_or(body.len()),
        )
        .0;
    let mut work: SmallVec<[NodeId; 8]> = prefix
        .iter()
        .copied()
        .filter(|&node| graph.node(node).kind == Kind::LoadElement(JitElementRepr::Float64))
        .collect();
    if !(3..=8).contains(&work.len()) {
        return;
    }
    // Keep every earlier memory read before these loads. The allocator
    // can then overlap the loads by giving them independent FP registers.
    work.extend(prefix.iter().copied().filter(|&node| {
        let kind = &graph.node(node).kind;
        *kind != Kind::LoadElement(JitElementRepr::Float64)
            && !effects::clobberize(kind).reads.is_empty()
    }));
    let mut early = FxHashSet::default();
    while let Some(node) = work.pop() {
        if graph.node(node).block == Some(block) && early.insert(node) {
            work.extend(graph.node(node).inputs.iter().copied());
        }
    }
    let prefix_len = prefix.len();
    graph.block_mut(block).body[..prefix_len].sort_by_key(|node| !early.contains(node));
}
