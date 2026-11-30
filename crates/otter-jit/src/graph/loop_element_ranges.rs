//! Prove dense element bounds and unit-stride integer updates at loop entry.
//!
//! # Contents
//! - Recognize ordered counted loops and their parallel Int32 inductions.
//! - Check the first and last access to each invariant element length.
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
    body: BlockId,
    origin: u16,
    counter: Induction,
    limit: NodeId,
    inclusive: bool,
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
        for &node in &graph.block(loop_.body).body {
            let check = graph.node(node);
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
            let Some(index) = induction(graph, header.block, loop_.body, phi) else {
                continue;
            };
            if !available(graph, &dominators, index.first, loop_.entry)
                || adjustment.is_some_and(|value| graph.node(value).block != Some(loop_.body))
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
        if redundant.len() < 2 {
            continue;
        }
        let state = super::licm::entry_state(graph, header);
        if !graph
            .state_values(state)
            .into_iter()
            .all(|value| available(graph, &dominators, value, loop_.entry))
        {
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
            &[loop_.counter.first, loop_.limit],
            Repr::Word,
        );
        prove_offset(graph, loop_.counter.update);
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
        graph
            .block_mut(loop_.body)
            .body
            .retain(|node| redundant.iter().all(|(check, _)| node != check));
        schedule_loads(graph, loop_.body);
    }
    (graph.position, graph.origin) = saved;
}

fn counted_loop(graph: &Graph, dom: &Dominators, header: BlockId) -> Option<CountedLoop> {
    let head = graph.block(header);
    let branch = graph.node(head.control?);
    let Kind::Branch {
        kind: BranchKind::Int32(condition @ (Condition::Less | Condition::LessEqual)),
        if_true: body,
        if_false,
    } = branch.kind
    else {
        return None;
    };
    let [entry, back] = head.predecessors[..] else {
        return None;
    };
    let inner = graph.block(body);
    if body == header
        || body == if_false
        || back != body
        || inner.predecessors.as_slice() != [header]
        || graph.node(inner.control?).kind != Kind::JumpLoop(header)
        || graph.node(graph.block(entry).control?).kind != Kind::Jump(header)
    {
        return None;
    }
    let [counter, mut limit] = branch.inputs[..] else {
        return None;
    };
    let bound = graph.node(limit);
    if bound.kind == Kind::Phi && bound.block == Some(header) && bound.inputs[1] == limit {
        limit = bound.inputs[0];
    }
    if !available(graph, dom, limit, entry)
        || head.body.iter().chain(&inner.body).any(|&node| {
            let kind = &graph.node(node).kind;
            let props = kind.properties();
            props.call
                || props.runs_js
                || props.may_collect
                || effects::clobberize(kind).writes.iter().any(|&write| {
                    write.overlaps(AbstractHeap::ElementStorage)
                        || write.overlaps(AbstractHeap::ArrayLengths)
                })
        })
    {
        return None;
    }
    let counter = induction(graph, header, body, counter)?;
    if !available(graph, dom, counter.first, entry) {
        return None;
    }
    Some(CountedLoop {
        entry,
        body,
        origin: branch.origin,
        counter,
        limit,
        inclusive: condition == Condition::LessEqual,
    })
}

fn induction(graph: &Graph, header: BlockId, body: BlockId, phi: NodeId) -> Option<Induction> {
    let node = graph.node(phi);
    if node.kind != Kind::Phi || node.repr != Repr::Int32 || node.block != Some(header) {
        return None;
    }
    let [first, update] = node.inputs[..] else {
        return None;
    };
    (graph.node(update).block == Some(body) && constant_offset(graph, update) == Some((phi, 1)))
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
