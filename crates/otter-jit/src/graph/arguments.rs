//! Elide physical argument lists after inlining.
//!
//! # Contents
//! - [Allocation] pairs the entry operation and its strict arguments identity.
//! - [Uses] admits only reads of the initial length and guarded apply calls.
//! - [forward] preserves the call position and replaces its list with actuals.
//!
//! # Invariants
//! - Entry admission excludes mapped formals, repeated collection, OSR,
//!   implicit argument reads, direct eval and protected activations.
//! - An identity may never be the target or receiver of its own apply.
//!   Writes, phi edges, observable aliases and unsupported exits keep the
//!   full allocation and original property and call operations.
//! - The intrinsic identity guard already dominates each list call. A
//!   second guard proves the frame still owns its original actuals.
//! - A strict object and a rest array require different recovery recipes.
//!   Each keeps its original SSA id, shared by all aliases on an exit.
//!
//! # See also
//! - [super::builder] records the allocation and exact literal reads.
//! - [super::frame] serializes each virtual identity for deoptimization.

#![forbid(unsafe_code)]

use super::builder::Built;
use super::ir::{BlockId, Graph, Kind, NodeId, Repr};
use otter_vm::deopt::VirtualObjectKind;
use smallvec::SmallVec;

#[derive(Debug, Clone, Copy)]
pub(super) struct Allocation {
    pub(super) create: NodeId,
    pub(super) object: NodeId,
}

#[derive(Default)]
struct Uses {
    lengths: SmallVec<[NodeId; 2]>,
    calls: SmallVec<[NodeId; 2]>,
}

impl Uses {
    /// Inspect all uses before changing any node. A rest list currently
    /// supports only physical-frame recovery. Strict arguments can also
    /// appear in eager exits of inlined length consumers.
    fn prove(graph: &Graph, layout: &[BlockId], list: NodeId, strict: bool) -> Option<Self> {
        let mut uses = Self::default();
        for &block in layout {
            let data = graph.block(block);
            for &id in data.phis.iter().chain(&data.body).chain(&data.control) {
                let node = graph.node(id);
                if node.inputs.contains(&list) {
                    match (&node.kind, node.inputs.as_slice()) {
                        (Kind::LoadPropertyCached { length: true, .. }, [_]) if strict => {
                            uses.lengths.push(id);
                            continue;
                        }
                        (Kind::CallApplyArray { .. }, &[target, receiver, input])
                            if input == list
                                && target != list
                                && receiver != list
                                && node.origin == 0 =>
                        {
                            uses.calls.push(id)
                        }
                        _ => return None,
                    }
                }
                for state in [node.eager, node.lazy].into_iter().flatten() {
                    let unsupported = if strict {
                        node.lazy == Some(state)
                            || (node.origin != 0 && node.kind.properties().runs_js)
                    } else {
                        graph.frame_state(state).caller.is_some()
                    };
                    if unsupported && graph.state_reads(state, list) {
                        return None;
                    }
                }
            }
        }
        (!uses.lengths.is_empty() || !uses.calls.is_empty()).then_some(uses)
    }
}

pub(super) fn elide(built: &mut Built) {
    let graph = &mut built.graph;
    let layout = &built.layout;
    if let Some(Allocation { create, object }) = built.arguments.take()
        && let Some(uses) = Uses::prove(graph, layout, object, true)
    {
        // The root count dominates every read even when its consumer has
        // a different arity. It becomes dead for a forwarding-only object.
        let creation = graph.node_mut(create);
        debug_assert!(matches!(creation.kind, Kind::Generic { pc: 0, .. }));
        creation.kind = Kind::LoadArgumentCount;
        creation.repr = Repr::Int32;
        creation.inputs.clear();
        creation.eager = None;
        creation.lazy = None;
        for id in uses.lengths {
            let node = graph.node_mut(id);
            node.kind = Kind::Int32ToTagged;
            node.inputs[0] = create;
            node.eager = None;
            node.lazy = None;
        }
        virtualize(
            graph,
            object,
            VirtualObjectKind::StrictArguments,
            &uses.calls,
        );
    }
    let mut rest = SmallVec::<[(NodeId, u16); 2]>::new();
    for &block in layout {
        for &id in &graph.block(block).body {
            if let Kind::NewRestArray(skip) = graph.node(id).kind {
                rest.push((id, skip));
            }
        }
    }
    for (id, skip) in rest {
        if let Some(uses) = Uses::prove(graph, layout, id, false) {
            virtualize(
                graph,
                id,
                VirtualObjectKind::RestArray { skip },
                &uses.calls,
            );
        }
    }
}

fn virtualize(graph: &mut Graph, list: NodeId, kind: VirtualObjectKind, calls: &[NodeId]) {
    let skip = match kind {
        VirtualObjectKind::StrictArguments => 0,
        VirtualObjectKind::RestArray { skip } => skip,
        _ => unreachable!("argument list recipe"),
    };
    for &call in calls {
        forward(graph, call, skip);
    }
    graph.defer_allocation(list, kind);
}

fn forward(graph: &mut Graph, call: NodeId, skip: u16) {
    let data = graph.node(call);
    let Kind::CallApplyArray { pc } = data.kind else {
        unreachable!("proven apply call");
    };
    let block = data.block.expect("placed apply");
    let (source_pc, origin, eager) = (data.pc, data.origin, data.eager);
    let check = graph.add_node(Kind::CheckArgumentsElided, &[], Repr::None);
    let guard = graph.node_mut(check);
    guard.eager = eager;
    guard.block = Some(block);
    guard.pc = source_pc;
    guard.origin = origin;
    let node = graph.node_mut(call);
    node.kind = Kind::CallForward {
        pc,
        plan: crate::call_linkage::CallPlan::Generic,
        bindings: Box::default(),
        skip,
    };
    node.inputs.truncate(2);
    let body = &mut graph.block_mut(block).body;
    let index = body
        .iter()
        .position(|&id| id == call)
        .expect("placed apply");
    body.insert(index, check);
}
