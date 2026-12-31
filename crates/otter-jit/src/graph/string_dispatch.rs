//! Dispatch a chain of strict string-literal comparisons by length.
//!
//! # Contents
//! - Recognize one string operand tested by a single-entry comparison chain.
//! - Route each length to its original cases and guard the length once there.
//!
//! # Invariants
//! Tests are pure, their results are used only by the corresponding branches,
//! and the original order is preserved among literals of equal length. The
//! original match and fallback edges retain their predecessor-indexed values.
//! Every grouped content check is reached only after an exact length test.
//!
//! # See also
//! - `super::string_values` removes materialization of the literal itself.

use super::ir::{BlockId, BranchKind, Condition, Graph, Kind, NodeId, Repr};
use super::{dead_values, metadata, string_values};
use otter_vm::JitCompileSnapshot;
use std::collections::BTreeMap;
use std::sync::Arc;

struct Case {
    block: BlockId,
    test: NodeId,
    branch: NodeId,
    matched: BlockId,
    next: BlockId,
    literal: NodeId,
}

impl Case {
    fn at(graph: &Graph, block: BlockId, uses: &[u8]) -> Option<Self> {
        let data = graph.block(block);
        let branch = data.control?;
        let Kind::Branch {
            kind: BranchKind::Truthy,
            if_true,
            if_false,
        } = graph.node(branch).kind
        else {
            return None;
        };
        let test = *data.body.last()?;
        let Kind::StringEqualsLiteral {
            literal,
            negate: false,
            length_proved: false,
            ..
        } = graph.node(test).kind
        else {
            return None;
        };
        if graph.node(branch).inputs.as_slice() != [test]
            || uses[test.0 as usize] != 1
            || graph.node(test).inputs.len() != 2
            || if_true == if_false
        {
            return None;
        }
        Some(Self {
            block,
            test,
            branch,
            matched: if_true,
            next: if_false,
            literal,
        })
    }
}

pub(super) fn group(
    graph: &mut Graph,
    layout: &mut Vec<BlockId>,
    view: &JitCompileSnapshot,
    inline_views: &[Arc<JitCompileSnapshot>],
) {
    let uses = dead_values::use_counts(graph);
    let initial_layout = layout.clone();
    let mut created_at = rustc_hash::FxHashMap::default();
    let mut moved = rustc_hash::FxHashSet::default();
    for root in initial_layout {
        if moved.contains(&root) {
            continue;
        }
        let Some(first) = Case::at(graph, root, &uses) else {
            continue;
        };
        let inputs = graph.node(first.test).inputs.clone();
        let mut cases = vec![first];
        while cases.len() < 64 {
            let previous = cases.last().expect("first case");
            let next = graph.block(previous.next);
            if next.is_loop
                || next.predecessors.as_slice() != [previous.block]
                || !next.phis.is_empty()
                || next.body.len() != 1
            {
                break;
            }
            let Some(case) = Case::at(graph, previous.next, &uses) else {
                break;
            };
            if case.block == root || graph.node(case.test).inputs != inputs {
                break;
            }
            cases.push(case);
        }

        if cases.len() < 5 {
            continue;
        }
        if cases.iter().any(|case| case.matched == root) {
            continue;
        }
        let mut lengths: BTreeMap<i32, Vec<Case>> = BTreeMap::new();
        let last = cases.last().expect("nonempty chain");
        let (last_block, otherwise) = (last.block, last.next);
        if otherwise == root {
            continue;
        }
        for case in cases {
            let source = metadata::source_view(view, inline_views, graph, case.literal);
            let literal = string_values::short_literal(&graph.node(case.literal).kind, source)
                .expect("literal comparison source");
            lengths
                .entry(literal.as_bytes().len() as i32)
                .or_default()
                .push(case);
        }
        if lengths.len() < 2 {
            continue;
        }

        let saved = (graph.position, graph.origin);
        let first = lengths
            .values_mut()
            .flat_map(|group| group.iter_mut())
            .find(|case| case.block == root)
            .expect("retained first case");
        let src = graph.node(first.branch);
        (graph.position, graph.origin) = (src.pc, src.origin);
        let first_block = graph.new_block();
        graph.block_mut(root).body.pop();
        graph.block_mut(first_block).body.push(first.test);
        graph.block_mut(first_block).control = Some(first.branch);
        graph.node_mut(first.test).block = Some(first_block);
        graph.node_mut(first.branch).block = Some(first_block);
        replace_predecessor(graph, first.matched, root, first_block);
        first.block = first_block;

        let fallback = graph.new_block();
        set_control(graph, fallback, Kind::Jump(otherwise), &[]);
        replace_predecessor(graph, otherwise, last_block, fallback);

        let mut routing = Routing {
            fallback,
            branches: Vec::new(),
            misses: Vec::new(),
        };
        let mut tests = Vec::new();
        let mut targets = Vec::new();
        for (length, cases) in lengths {
            let miss = routing.miss(graph);
            targets.push((length, cases[0].block));
            for (index, case) in cases.iter().enumerate() {
                moved.insert(case.block);
                tests.push(case.block);
                let next = cases.get(index + 1).map_or(miss, |case| case.block);
                let test = graph.node_mut(case.test);
                if let Kind::StringEqualsLiteral { length_proved, .. } = &mut test.kind {
                    *length_proved = true;
                }
                test.inputs.truncate(1);
                graph.node_mut(case.branch).kind = Kind::Branch {
                    kind: BranchKind::Truthy,
                    if_true: case.matched,
                    if_false: next,
                };
                graph.block_mut(next).predecessors.clear();
                graph.block_mut(next).predecessors.push(case.block);
            }
        }
        dispatch(graph, root, inputs[1], &targets, &mut routing);
        (graph.position, graph.origin) = saved;
        routing.branches.extend(tests);
        routing.branches.extend(routing.misses);
        routing.branches.push(fallback);
        created_at.insert(root, routing.branches);
    }

    if !created_at.is_empty() {
        *layout = layout
            .iter()
            .filter(|&&block| !moved.contains(&block))
            .flat_map(|&block| {
                std::iter::once(block).chain(created_at.remove(&block).into_iter().flatten())
            })
            .collect();
    }
}

fn dispatch(
    graph: &mut Graph,
    block: BlockId,
    length: NodeId,
    targets: &[(i32, BlockId)],
    routing: &mut Routing,
) {
    let middle = targets.len() / 2;
    let (size, target) = targets[middle];
    let size = graph.constant(Kind::ConstInt32(size));
    if targets.len() == 1 {
        let miss = routing.miss(graph);
        branch(graph, block, length, size, Condition::Equal, target, miss);
        return;
    }
    let left = graph.new_block();
    let right = graph.new_block();
    branch(graph, block, length, size, Condition::Less, left, right);
    routing.branches.push(left);
    dispatch(graph, left, length, &targets[..middle], routing);
    routing.branches.push(right);
    dispatch(graph, right, length, &targets[middle..], routing);
}

struct Routing {
    fallback: BlockId,
    branches: Vec<BlockId>,
    misses: Vec<BlockId>,
}

impl Routing {
    fn miss(&mut self, graph: &mut Graph) -> BlockId {
        let edge = graph.new_block();
        self.misses.push(edge);
        set_control(graph, edge, Kind::Jump(self.fallback), &[]);
        graph.block_mut(self.fallback).predecessors.push(edge);
        edge
    }
}

fn branch(
    graph: &mut Graph,
    block: BlockId,
    length: NodeId,
    size: NodeId,
    condition: Condition,
    yes: BlockId,
    no: BlockId,
) {
    set_control(
        graph,
        block,
        Kind::Branch {
            kind: BranchKind::Int32(condition),
            if_true: yes,
            if_false: no,
        },
        &[length, size],
    );
    for target in [yes, no] {
        let predecessors = &mut graph.block_mut(target).predecessors;
        predecessors.clear();
        predecessors.push(block);
    }
}

fn set_control(graph: &mut Graph, block: BlockId, kind: Kind, inputs: &[NodeId]) {
    let node = graph.add_node(kind, inputs, Repr::None);
    graph.node_mut(node).block = Some(block);
    graph.block_mut(block).control = Some(node);
}

fn replace_predecessor(graph: &mut Graph, block: BlockId, old: BlockId, new: BlockId) {
    let predecessor = graph
        .block_mut(block)
        .predecessors
        .iter_mut()
        .find(|predecessor| **predecessor == old)
        .expect("comparison chain edge");
    *predecessor = new;
}
