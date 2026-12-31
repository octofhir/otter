//! Reuse a Latin-1 append accumulator inside a closed loop.
//!
//! # Contents
//! - Select a single-latch loop with no surviving aliases of its accumulator.
//! - Track purely local accumulators across diamonds and single-exit bodies.
//! - Keep ownership through several appends and their local joins.
//! - Carry ownership selectively across reset and publishing branches.
//! - Carry the fresh-result proof on the optimized backedge.
//! - Admit a character or a literal replacement selected by a branch.
//!
//! # Invariants
//! External entries, including OSR, have no ownership proof. They create an
//! ordinary result. On an owned backedge the latest result has no
//! surviving earlier version in a phi, an instruction or a frame state.
//! The runtime miss does not publish private results to the concat cache.
//! Reentrant operations can run around a purely local accumulator as long
//! as they never receive a version that later code may mutate.
//!
//! # See also
//! - `super::field_joins` finds accumulators stored in captured slots.

use super::builder::LoopHeader;
use super::dominators::{Dominators, successors};
use super::ir::{BlockId, Graph, Kind, NodeId, Repr};
use super::string_values::{exact_unit, fixed_latin1_width};
use otter_vm::{JitCompileSnapshot, native_abi::ExitReason};
use rustc_hash::FxHashSet;
use smallvec::SmallVec;
use std::sync::Arc;

mod resettable;

pub(super) fn select(
    graph: &mut Graph,
    layout: &[BlockId],
    headers: &[LoopHeader],
    view: &JitCompileSnapshot,
    inlined: &[Arc<JitCompileSnapshot>],
) {
    if headers.is_empty() {
        return;
    }
    let dominators = Dominators::compute(graph, layout);
    for header in headers {
        let block = header.block;
        let Some(branch) = graph.block(block).control else {
            continue;
        };
        let mut backedges = graph
            .block(block)
            .predecessors
            .iter()
            .copied()
            .enumerate()
            .filter(|&(_, pred)| {
                graph
                    .block(pred)
                    .control
                    .is_some_and(|node| graph.node(node).kind == Kind::JumpLoop(block))
            });
        let Some((back, latch)) = backedges.next() else {
            continue;
        };
        if backedges.next().is_some() {
            continue;
        }
        let simple = matches!(graph.node(branch).kind,
            Kind::Branch { if_true, if_false, .. } if if_true == latch && if_false != latch
        ) && graph.block(latch).predecessors.as_slice() == [block];
        let append = if simple {
            private_accumulator(graph, block, latch, back)
                .or_else(|| local_accumulator(graph, &dominators, block, latch, back))
        } else {
            local_accumulator(graph, &dominators, block, latch, back)
        };
        let mut selective = None;
        let appends = if let Some(append) = append {
            vec![(append, false)]
        } else if let Some(chain) = local_chain(graph, &dominators, block, latch, back) {
            chain
        } else if let Some(reset) = resettable::select(graph, &dominators, block, latch, back) {
            let append = reset.append;
            selective = Some(reset);
            vec![(append, false)]
        } else {
            continue;
        };
        if appends.iter().any(|&(append, _)| {
            let data = graph.node(append);
            fixed_latin1_width(graph, data.inputs[1]) == 0
                && super::metadata::source_view(view, inlined, graph, append)
                    .optimized_exit_reasons
                    .get(&data.pc)
                    .is_some_and(|reasons| reasons.contains(&ExitReason::TypeMismatch))
        }) {
            continue;
        }
        let entry = graph.constant(Kind::ConstInt32(0));
        let owned = graph.constant(Kind::ConstInt32(1));
        let cycling = selective.map_or(owned, |reset| reset.place(graph, entry, owned));
        let inputs: SmallVec<[NodeId; 3]> = graph
            .block(block)
            .predecessors
            .iter()
            .map(|&pred| if pred == latch { cycling } else { entry })
            .collect();
        graph.position = graph.node(branch).pc;
        graph.origin = graph.node(branch).origin;
        let proof = graph.add_node(Kind::Phi, &inputs, Repr::Int32);
        graph.node_mut(proof).block = Some(block);
        graph.block_mut(block).phis.push(proof);
        for (append, owned_in_iteration) in appends {
            // A boxed indexed read proved this UTF-16 unit fits a byte.
            // Keep the boxed input for fallback and frame reconstruction.
            let unit = exact_unit(graph, graph.node(append).inputs[1]);
            let inputs = &mut graph.node_mut(append).inputs;
            inputs.push(if owned_in_iteration { owned } else { proof });
            inputs.extend(unit);
        }
    }
}

/// Trace the latch's current accumulator back through appends and join
/// edges. Each latch path produces an append result before ownership can
/// become true. Each intermediate version must die at its next append.
fn local_chain(
    graph: &Graph,
    dominators: &Dominators,
    header: BlockId,
    latch: BlockId,
    back: usize,
) -> Option<Vec<(NodeId, bool)>> {
    let cycle = natural_loop(graph, dominators, header, latch)?;
    graph.block(header).phis.iter().find_map(|&accumulator| {
        let root = graph.node(accumulator).inputs[back];
        let mut chain = AppendChain {
            graph,
            cycle: &cycle,
            accumulator,
            active: FxHashSet::default(),
            appends: FxHashSet::default(),
            joins: FxHashSet::default(),
        };
        chain.trace(root)?;
        let AppendChain { appends, joins, .. } = chain;
        if appends.len() < 2 {
            return None;
        }
        let is_version =
            |value| value == accumulator || appends.contains(&value) || joins.contains(&value);
        for &block in &cycle {
            let code = graph.block(block);
            for &user in code.phis.iter().chain(&code.body).chain(&code.control) {
                let data = graph.node(user);
                for (index, &value) in data.inputs.iter().enumerate() {
                    if is_version(value)
                        && user != accumulator
                        && !joins.contains(&user)
                        && !(appends.contains(&user) && index == 0)
                        && data.kind != Kind::CheckString
                    {
                        return None;
                    }
                }
            }
        }
        let mut result = Vec::with_capacity(appends.len());
        for append in appends {
            let left = graph.node(append).inputs[0];
            if observes_after(graph, header, append, left) {
                return None;
            }
            result.push((append, left != accumulator));
        }
        result.sort_unstable_by_key(|&(append, _)| append.0);
        Some(result)
    })
}

struct AppendChain<'a> {
    graph: &'a Graph,
    cycle: &'a FxHashSet<BlockId>,
    accumulator: NodeId,
    active: FxHashSet<NodeId>,
    appends: FxHashSet<NodeId>,
    joins: FxHashSet<NodeId>,
}

impl AppendChain<'_> {
    fn trace(&mut self, value: NodeId) -> Option<()> {
        if self.appends.contains(&value) || self.joins.contains(&value) {
            return Some(());
        }
        let data = self.graph.node(value);
        if !self.cycle.contains(&data.block?)
            || self.active.len() + self.appends.len() + self.joins.len() >= 32
            || !self.active.insert(value)
        {
            return None;
        }
        match data.kind {
            Kind::Phi if data.block != self.graph.node(self.accumulator).block => {
                for &input in &data.inputs {
                    self.trace(input)?;
                }
                self.joins.insert(value);
            }
            Kind::PrimitiveAdd {
                input_strings: [true, true],
            } => {
                let [left, suffix] = data.inputs[..] else {
                    return None;
                };
                if fixed_latin1_width(self.graph, suffix) == 0
                    && !matches!(
                        self.graph.node(suffix).kind,
                        Kind::LoadPresentElement { .. }
                            | Kind::LoadKeyedCached { .. }
                            | Kind::LoadLiteral {
                                is_string: true,
                                ..
                            }
                            | Kind::PrimitiveAdd { .. }
                    )
                {
                    return None;
                }
                if left != self.accumulator {
                    self.trace(left)?;
                }
                self.appends.insert(value);
            }
            _ => return None,
        }
        self.active.remove(&value);
        Some(())
    }
}

fn observes_after(graph: &Graph, header: BlockId, append: NodeId, earlier: NodeId) -> bool {
    let block = graph.node(append).block.expect("located append");
    let reads_earlier = |&node| {
        let data = graph.node(node);
        data.inputs.contains(&earlier)
            || [data.eager, data.lazy]
                .into_iter()
                .flatten()
                .any(|state| graph.state_reads(state, earlier))
    };
    let data = graph.block(block);
    if data
        .body
        .iter()
        .skip_while(|&&node| node != append)
        .skip(1)
        .chain(&data.control)
        .any(reads_earlier)
    {
        return true;
    }
    let mut pending = successors(graph, block).to_vec();
    let mut checked = FxHashSet::default();
    while let Some(next) = pending.pop() {
        if next == header || !checked.insert(next) {
            continue;
        }
        let data = graph.block(next);
        if next == block
            || data
                .phis
                .iter()
                .chain(&data.body)
                .chain(&data.control)
                .any(reads_earlier)
        {
            return true;
        }
        pending.extend(successors(graph, next));
    }
    false
}

fn natural_loop(
    graph: &Graph,
    dominators: &Dominators,
    header: BlockId,
    latch: BlockId,
) -> Option<FxHashSet<BlockId>> {
    let mut cycle = FxHashSet::default();
    let mut pending = vec![latch];
    while let Some(block) = pending.pop() {
        if !cycle.insert(block) {
            continue;
        }
        if !dominators.dominates(header, block) {
            return None;
        }
        if block != header {
            pending.extend(&graph.block(block).predecessors);
        }
    }
    Some(cycle)
}

fn private_accumulator(
    graph: &Graph,
    header: BlockId,
    body: BlockId,
    back: usize,
) -> Option<NodeId> {
    let body_data = graph.block(body);
    let header_data = graph.block(header);
    let mut appends = body_data.body.iter().copied().filter(|&node| {
        matches!(
            graph.node(node).kind,
            Kind::PrimitiveAdd {
                input_strings: [true, true]
            }
        )
    });
    let append = appends.next()?;
    if appends.next().is_some() {
        return None;
    }
    let [accumulator, suffix] = graph.node(append).inputs[..] else {
        return None;
    };
    let phi = graph.node(accumulator);
    if phi.kind != Kind::Phi
        || phi.block != Some(header)
        || phi.inputs[back] != append
        || fixed_latin1_width(graph, suffix) == 0
        || header_data.phis.iter().any(|&node| {
            node != accumulator
                && graph
                    .node(node)
                    .inputs
                    .iter()
                    .any(|&input| input == accumulator || input == append)
        })
    {
        return None;
    }

    // A captured accumulator is already reachable through its context. Its
    // bytecode store must immediately follow the append, so no exit can
    // observe the updated contents before the slot is logically updated.
    let position = body_data.body.iter().position(|&node| node == append)?;
    let mut stores = body_data.body.iter().copied().filter(|&node| {
        let data = graph.node(node);
        matches!(data.kind, Kind::StoreContextSlot(_)) && data.inputs.contains(&append)
    });
    let context_store = stores.next();
    if let Some(store) = context_store
        && (body_data.body.get(position + 1) != Some(&store) || stores.next().is_some())
    {
        return None;
    }

    let mut after_append = false;
    for &node in header_data
        .body
        .iter()
        .chain(header_data.control.iter())
        .chain(&body_data.body)
        .chain(body_data.control.iter())
    {
        let data = graph.node(node);
        let properties = data.kind.properties();
        if (properties.runs_js || properties.call)
            && (context_store.is_some()
                || after_append
                || !matches!(data.kind, Kind::LoadKeyedCached { .. }))
        {
            return None;
        }
        if data.inputs.contains(&accumulator)
            && node != append
            && !matches!(data.kind, Kind::CheckString)
        {
            return None;
        }
        if data.inputs.contains(&append)
            && !matches!(data.kind, Kind::StoreContextSlot(_) | Kind::WriteBarrier)
        {
            return None;
        }
        if after_append
            && [data.eager, data.lazy]
                .into_iter()
                .flatten()
                .any(|state| graph.state_reads(state, accumulator))
        {
            return None;
        }
        after_append |= node == append;
    }
    Some(append)
}

/// Tokenizers choose between a scanned character and a literal such as a
/// replacement space. Both encoders check the merged suffix's live width
/// and representation before reusing a tail when no fixed width is known.
fn character_choice(graph: &Graph, suffix: NodeId) -> bool {
    let choice = graph.node(suffix);
    choice.kind == Kind::Phi
        && choice
            .inputs
            .iter()
            .any(|&value| exact_unit(graph, value).is_some())
        && choice.inputs.iter().all(|&value| {
            matches!(
                graph.node(value).kind,
                Kind::StringFromCharCode
                    | Kind::LoadLiteral {
                        is_string: true,
                        ..
                    }
            )
        })
}

/// A purely local result can flow through a join between its append and the
/// latch. The backward walk includes every block that can feed this iteration
/// and the forward walk rejects exits that still read the old value.
fn local_accumulator(
    graph: &Graph,
    dominators: &Dominators,
    header: BlockId,
    latch: BlockId,
    back: usize,
) -> Option<NodeId> {
    let cycle = natural_loop(graph, dominators, header, latch)?;
    graph.block(header).phis.iter().find_map(|&accumulator| {
        let append = graph.node(accumulator).inputs[back];
        let data = graph.node(append);
        let Kind::PrimitiveAdd {
            input_strings: [true, true],
        } = data.kind
        else {
            return None;
        };
        let [left, suffix] = data.inputs[..] else {
            return None;
        };
        let block = data.block?;
        if left != accumulator
            || (fixed_latin1_width(graph, suffix) == 0 && !character_choice(graph, suffix))
            || !cycle.contains(&block)
            || !dominators.dominates(block, latch)
        {
            return None;
        }

        let copy = |node| {
            graph
                .node(node)
                .inputs
                .iter()
                .any(|&value| value == accumulator || value == append)
        };
        // An extra phi, store or argument can publish either version while
        // this iteration still owns it. The original String check is pure.
        for &current in &cycle {
            let data = graph.block(current);
            if data
                .phis
                .iter()
                .any(|&node| node != accumulator && copy(node))
                || data.body.iter().chain(&data.control).any(|&node| {
                    node != append
                        && copy(node)
                        && !(graph.node(node).kind == Kind::CheckString
                            && graph.node(node).inputs[0] == accumulator)
                })
            {
                return None;
            }
        }

        let after_append = graph
            .block(block)
            .body
            .iter()
            .skip_while(|&&node| node != append)
            .skip(1)
            .chain(&graph.block(block).control);
        let reads_earlier = |&node| {
            let data = graph.node(node);
            data.inputs.contains(&accumulator)
                || [data.eager, data.lazy]
                    .into_iter()
                    .flatten()
                    .any(|state| graph.state_reads(state, accumulator))
        };
        if after_append.into_iter().any(reads_earlier) {
            return None;
        }
        let append_block = block;
        let mut pending = successors(graph, append_block).to_vec();
        let mut checked = FxHashSet::default();
        while let Some(block) = pending.pop() {
            if block == header || !checked.insert(block) {
                continue;
            }
            if block == append_block {
                return None;
            }
            let data = graph.block(block);
            if data
                .phis
                .iter()
                .chain(&data.body)
                .chain(&data.control)
                .any(reads_earlier)
            {
                return None;
            }
            pending.extend(successors(graph, block));
        }
        Some(append)
    })
}
