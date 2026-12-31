//! Deliberate SSA corruption at a join reached from entry and OSR.
//!
//! # Contents
//! - Mutate one invariant at a time on a validated schedule.
//! - Require diagnostics to identify the pass and offending use.
//!
//! # Invariants
//! - Layout order alone never permits the OSR edge to read an entry value.

use super::*;
use otter_bytecode::Op;
use otter_vm::jit::JitTestInstruction;

pub(super) fn join() -> (JitCompileSnapshot, Built) {
    let view = JitCompileSnapshot::without_feedback(
        17,
        1,
        1,
        vec![JitTestInstruction::new(Op::ReturnUndefined, 0, 0, vec![])],
    );
    let mut graph = Graph::default();
    let [entry, osr, merge] = std::array::from_fn(|_| graph.new_block());
    let values = [entry, osr].map(|block| {
        let value = graph.add_node(Kind::InitialRegister(0), &[], Repr::Tagged);
        graph.node_mut(value).block = Some(block);
        graph.block_mut(block).body.push(value);
        let jump = graph.add_node(Kind::Jump(merge), &[], Repr::None);
        graph.node_mut(jump).block = Some(block);
        graph.block_mut(block).control = Some(jump);
        graph.block_mut(merge).predecessors.push(block);
        value
    });
    let phi = graph.add_node(Kind::Phi, &values, Repr::Tagged);
    graph.node_mut(phi).block = Some(merge);
    graph.block_mut(merge).phis.push(phi);
    let ret = graph.add_node(Kind::Return, &[phi], Repr::None);
    graph.node_mut(ret).block = Some(merge);
    graph.block_mut(merge).control = Some(ret);
    (
        view,
        Built {
            graph,
            layout: vec![entry, osr, merge],
            osr_entry: Some(osr),
            loop_headers: vec![],
            inline_views: vec![],
            arguments: None,
            inline_plan: Default::default(),
        },
    )
}

fn reject(reason: &str, corrupt: impl FnOnce(&mut Graph, [BlockId; 3], NodeId, NodeId)) {
    let (view, mut built) = join();
    let analysis = Analysis::build(&view.code_block).unwrap();
    let entries = Entries::capture(&built, Some(0), &analysis);
    entries.verify("original", &view, &built);
    let blocks: [BlockId; 3] = built.layout.as_slice().try_into().unwrap();
    let merge = built.graph.block(blocks[2]);
    let (phi, ret) = (merge.phis[0], merge.control.unwrap());
    corrupt(&mut built.graph, blocks, phi, ret);
    let error = entries.check("mutation", &view, &built).unwrap_err();
    assert_eq!(error.reason, reason);
    assert_eq!(error.pass, "mutation");
    let site = error.site.unwrap();
    assert!(blocks.contains(&site.block));
    assert!(site.node.is_some());
}

#[test]
fn availability_is_checked_at_each_edge_and_at_the_instruction() {
    reject("definition does not dominate use", |g, _, phi, _| {
        g.node_mut(phi).inputs.swap(0, 1);
    });
    reject("definition does not dominate use", |g, _, phi, ret| {
        g.node_mut(ret).inputs[0] = g.node(phi).inputs[0];
    });
    reject("phi predecessor count", |g, _, phi, _| {
        g.node_mut(phi).inputs.pop();
    });
    reject("use of removed definition", |g, [entry, ..], _, _| {
        g.block_mut(entry).body.clear();
    });
}

#[test]
fn machine_operands_and_source_must_belong_to_their_instruction() {
    reject("operand arity or representation", |g, _, _, ret| {
        let n = g.constant(Kind::ConstInt32(42));
        g.node_mut(ret).inputs[0] = n;
    });
    reject("unknown source origin", |g, _, _, ret| {
        g.node_mut(ret).origin = 1;
    });
    reject("PC outside source", |g, _, _, ret| {
        g.node_mut(ret).pc = u32::MAX;
    });
}

#[test]
fn control_and_osr_edges_are_checked_before_dominance() {
    reject("invalid terminator", |g, _, _, ret| {
        g.node_mut(ret).kind = Kind::LoadThis;
    });
    reject("edge to absent block", |g, [_, osr, _], _, _| {
        let jump = g.block(osr).control.unwrap();
        g.node_mut(jump).kind = Kind::Jump(BlockId(u32::MAX));
    });
    reject(
        "entry has predecessors or non-entry has none",
        |g, [entry, osr, _], _, _| {
            let jump = g.block(entry).control.unwrap();
            g.node_mut(jump).kind = Kind::Jump(osr);
            g.block_mut(osr).predecessors.push(entry);
        },
    );
}

/// The same register carries the input callable and the post-call result.
/// A caller state must resume at the return, with the result live.
fn call_site() -> (JitCompileSnapshot, Built, NodeId) {
    use crate::graph::ir::FrameState;
    use otter_bytecode::Operand::{ConstIndex, Register};

    let view = JitCompileSnapshot::without_feedback(
        17,
        1,
        1,
        vec![
            JitTestInstruction::new(
                Op::Call,
                0,
                0,
                vec![Register(0), Register(0), ConstIndex(0)],
            ),
            JitTestInstruction::new(Op::Return, 1, 4, vec![Register(0)]),
        ],
    );
    let (_, mut built) = join();
    let g = &mut built.graph;
    let merge = built.layout[2];
    let phi = g.block(merge).phis[0];
    let [eager, lazy] = [0, 1].map(|pc| {
        g.add_frame_state(FrameState {
            pc,
            byte_pc: view.instructions[pc as usize].byte_pc,
            function_id: 17,
            register_count: 1,
            registers: vec![(0, phi)],
            caller: None,
        })
    });
    let op = g.add_node(
        Kind::Generic {
            pc: 0,
            registers: Box::new([0]),
        },
        &[phi],
        Repr::None,
    );
    let node = g.node_mut(op);
    node.eager = Some(eager);
    node.lazy = Some(lazy);
    node.block = Some(merge);
    g.block_mut(merge).body.push(op);
    let ret = g.block(merge).control.unwrap();
    g.node_mut(ret).pc = 1;
    (view, built, op)
}

#[test]
fn post_effect_state_must_resume_after_the_call_with_its_live_result() {
    let (view, mut built, op) = call_site();
    let analysis = Analysis::build(&view.code_block).unwrap();
    let entries = Entries::capture(&built, Some(0), &analysis);
    entries.verify("valid", &view, &built);
    let lazy = built.graph.node(op).lazy.unwrap();
    built.graph.node_mut(op).lazy = built.graph.node(op).eager;
    let error = entries.check("replay", &view, &built).unwrap_err();
    assert_eq!(
        error.reason,
        "post-effect exit replays or skips an instruction"
    );
    built.graph.node_mut(op).lazy = Some(lazy);
    built.graph.frame_states[lazy.0 as usize].registers.clear();
    let error = entries
        .check("missing register", &view, &built)
        .unwrap_err();
    assert_eq!(error.reason, "incorrect live register set");
}

#[test]
fn virtual_fields_must_be_available_on_both_incoming_edges() {
    let (view, mut built, op) = call_site();
    let analysis = Analysis::build(&view.code_block).unwrap();
    let entries = Entries::capture(&built, Some(0), &analysis);
    let g = &mut built.graph;
    let phi = g.node(op).inputs[0];
    let leaf = g.add_node(
        Kind::Virtual(otter_vm::deopt::VirtualObjectKind::FixedArray),
        &[phi],
        Repr::Tagged,
    );
    let pair = g.add_node(
        Kind::Virtual(otter_vm::deopt::VirtualObjectKind::FixedArray),
        &[leaf, leaf],
        Repr::Tagged,
    );
    let eager = g.node(op).eager.unwrap();
    g.frame_states[eager.0 as usize].registers[0].1 = pair;
    entries.verify("shared recipe", &view, &built);
    built.graph.node_mut(leaf).inputs[0] = pair;
    let err = entries.check("cycle", &view, &built).unwrap_err();
    assert_eq!(err.reason, "cyclic virtual object");
    built.graph.node_mut(leaf).inputs[0] = phi;
    built.graph.node_mut(leaf).kind =
        Kind::Virtual(otter_vm::deopt::VirtualObjectKind::StrictArguments);
    let err = entries.check("illegal fields", &view, &built).unwrap_err();
    assert_eq!(err.reason, "invalid virtual field count");
    built.graph.node_mut(leaf).kind = Kind::Virtual(otter_vm::deopt::VirtualObjectKind::FixedArray);
    built.graph.node_mut(leaf).inputs[0] = built.graph.node(phi).inputs[0];
    let error = entries
        .check("unavailable field", &view, &built)
        .unwrap_err();
    assert_eq!(error.reason, "definition does not dominate use");
}

#[test]
fn inline_frames_require_the_actual_caller_and_its_destination() {
    use crate::graph::ir::{FrameState, InlineCaller, InlinedBody};
    use std::sync::Arc;

    let (view, mut built, op) = call_site();
    let analysis = Analysis::build(&view.code_block).unwrap();
    let child = JitCompileSnapshot::without_feedback(
        18,
        0,
        0,
        vec![JitTestInstruction::new(Op::ReturnUndefined, 0, 0, vec![])],
    );
    built.inline_views.push(Arc::new(child));
    let g = &mut built.graph;
    g.inlined.push(InlinedBody {
        function_id: 18,
        parent: 0,
        call_pc: 0,
        call_byte_pc: view.instructions[0].byte_pc,
    });
    let closure = g.node(op).inputs[0];
    let outer = g.node(op).lazy.unwrap();
    let inner = g.add_frame_state(FrameState {
        pc: 0,
        byte_pc: 0,
        function_id: 18,
        register_count: 0,
        registers: vec![],
        caller: Some(InlineCaller {
            state: outer,
            return_register: 0,
            this: closure,
            closure,
            new_target: closure,
            arguments: None,
        }),
    });
    let node = g.node_mut(op);
    node.kind = Kind::CheckDependencies;
    node.origin = 1;
    node.inputs.clear();
    node.eager = Some(inner);
    node.lazy = None;
    let entries = Entries::capture(&built, Some(0), &analysis);
    entries.verify("inline", &view, &built);
    let i = inner.0 as usize;
    built.graph.frame_states[i]
        .caller
        .as_mut()
        .unwrap()
        .return_register = 1;
    let error = entries
        .check("wrong destination", &view, &built)
        .unwrap_err();
    assert_eq!(error.reason, "wrong inline return site");
    built.graph.frame_states[i].caller = None;
    let error = entries.check("missing caller", &view, &built).unwrap_err();
    assert_eq!(error.reason, "incomplete inline chain");
    built.graph.node_mut(op).kind = Kind::Generic {
        pc: 0,
        registers: Box::new([]),
    };
    let error = entries.check("foreign window", &view, &built).unwrap_err();
    assert_eq!(error.reason, "invalid baseline window");
}
