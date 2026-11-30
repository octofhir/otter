//! Prove loop-carried tagged types at the bytecode OSR entry.
//!
//! # Contents
//! - Move String checks and Boolean branch proofs to the interpreter edge.
//!
//! # Invariants
//! The normal entry and every computed backedge value already have the
//! required type. Only an interpreter-supplied value may need a check.
//! A refusal reconstructs the actual OSR header, before any loop effect.
//!
//! # See also
//! - `super::string_values` and `super::branch_fold` handle static proofs.

use rustc_hash::{FxHashMap, FxHashSet};

use super::builder::LoopHeader;
use super::dominators::Dominators;
use super::ir::{BlockId, BranchKind, Graph, Kind, NodeId, Repr};
use otter_vm::value::tag::{VALUE_FALSE, VALUE_TRUE};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Type {
    String,
    Boolean,
}

impl Type {
    fn proves(self, kind: &Kind) -> bool {
        match self {
            Self::String => super::string_values::produces_string(kind),
            Self::Boolean => {
                kind.produces_boolean()
                    || matches!(kind, Kind::ConstTagged(VALUE_FALSE | VALUE_TRUE))
            }
        }
    }

    fn check(self) -> Kind {
        match self {
            Self::String => Kind::CheckString,
            Self::Boolean => Kind::CheckBoolean,
        }
    }
}

pub(super) fn narrow(
    graph: &mut Graph,
    layout: &[BlockId],
    headers: &[LoopHeader],
    osr: Option<BlockId>,
) {
    let Some(osr) = osr else { return };
    let Some(control) = graph.block(osr).control else {
        return;
    };
    let Kind::Jump(target) = graph.node(control).kind else {
        return;
    };
    let Some(header) = headers
        .iter()
        .find(|header| header.block == target && header.speculate)
    else {
        return;
    };
    let Some(edge) = graph
        .block(target)
        .predecessors
        .iter()
        .position(|&pred| pred == osr)
    else {
        return;
    };
    let mut frame = graph.frame_state(header.state).clone();
    if frame.caller.is_some() {
        return;
    }
    let dominators = Dominators::compute(graph, layout);
    for (register, value) in &mut frame.registers {
        if let Some(&(_, phi)) = header.phis.iter().find(|&&(reg, _)| reg == *register) {
            let Some(&incoming) = graph.node(phi).inputs.get(edge) else {
                return;
            };
            *value = incoming;
        }
        let data = graph.node(*value);
        if data.kind.is_virtual_recipe()
            || data
                .block
                .is_some_and(|block| !dominators.dominates(block, osr))
        {
            return;
        }
    }

    let mut checked = FxHashMap::default();
    let mut selected = Vec::new();
    for &block in layout {
        let data = graph.block(block);
        for &node in data.body.iter().chain(&data.control) {
            let instr = graph.node(node);
            let ty = match instr.kind {
                Kind::CheckString => Type::String,
                Kind::Branch {
                    kind: BranchKind::Truthy,
                    ..
                } => Type::Boolean,
                _ => continue,
            };
            let value = instr.inputs[0];
            let input = graph.node(value);
            if input.kind != Kind::Phi || input.block != Some(target) {
                continue;
            }
            let Some(incoming) = osr_inputs(graph, value, osr, ty) else {
                continue;
            };
            if incoming
                .iter()
                .any(|value| checked.get(value).is_some_and(|kind| *kind != ty))
            {
                continue;
            }
            checked.extend(incoming.into_iter().map(|value| (value, ty)));
            selected.push((block, node, ty));
        }
    }
    if checked.is_empty() {
        return;
    }

    let saved = (graph.position, graph.origin);
    (graph.position, graph.origin) = (frame.pc, 0);
    let state = graph.add_frame_state(frame);
    let mut checked: Vec<_> = checked.into_iter().collect();
    checked.sort_unstable_by_key(|&(value, _)| value);
    for (value, ty) in checked {
        let check = graph.add_node(ty.check(), &[value], Repr::None);
        graph.node_mut(check).block = Some(osr);
        graph.node_mut(check).eager = Some(state);
        graph.block_mut(osr).body.push(check);
    }
    (graph.position, graph.origin) = saved;
    let true_value = graph.constant(Kind::ConstTagged(VALUE_TRUE));
    for (block, node, ty) in selected {
        match ty {
            Type::String => {
                graph.block_mut(block).body.retain(|&value| value != node);
                graph.node_mut(node).block = None;
                graph.node_mut(node).eager = None;
            }
            Type::Boolean => {
                let data = graph.node_mut(node);
                let Kind::Branch { kind, .. } = &mut data.kind else {
                    unreachable!()
                };
                *kind = BranchKind::TaggedEqual;
                data.inputs.push(true_value);
            }
        }
    }
}

fn osr_inputs(graph: &Graph, root: NodeId, osr: BlockId, ty: Type) -> Option<Vec<NodeId>> {
    let mut open = vec![root];
    let mut seen = FxHashSet::default();
    let mut incoming = Vec::new();
    while let Some(value) = open.pop() {
        if !seen.insert(value) {
            continue;
        }
        let data = graph.node(value);
        if data.repr != Repr::Tagged {
            return None;
        }
        match data.kind {
            Kind::Phi if !data.inputs.is_empty() => open.extend(data.inputs.iter().copied()),
            Kind::InitialRegister(_) if data.block == Some(osr) => incoming.push(value),
            _ if ty.proves(&data.kind) => {}
            _ => return None,
        }
    }
    (!incoming.is_empty()).then_some(incoming)
}
