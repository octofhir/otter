//! Constant folding over hand-built graphs.
//!
//! # Contents
//! - A compare of constants is its boolean, and the branch on it a jump that
//!   drops the dead arm and the merge phi input it brought.
//! - A loop whose only back edge sits in a dead arm stops being a loop.
//! - A branch below one edge of a dominating branch on the same condition
//!   takes that edge; one below a merge of both edges stays.
//! - Float constant folding preserves signed zero. Unit multiplication
//!   elides arithmetic only when its input has already been rounded.
//!
//! # Invariants
//! The graphs are built in the pass's input form: placed blocks, explicit
//! predecessors and controls, values defined before use.

use super::*;
use crate::graph::ir::Repr;

fn place(graph: &mut Graph, block: BlockId, kind: Kind, inputs: &[NodeId], repr: Repr) -> NodeId {
    let node = graph.add_node(kind, inputs, repr);
    graph.node_mut(node).block = Some(block);
    graph.block_mut(block).body.push(node);
    node
}

fn control(graph: &mut Graph, block: BlockId, kind: Kind, inputs: &[NodeId]) {
    let node = graph.add_node(kind, inputs, Repr::None);
    graph.node_mut(node).block = Some(block);
    graph.block_mut(block).control = Some(node);
}

#[test]
fn narrowing_after_exact_widening_keeps_the_int32_input() {
    for kind in [Kind::CheckedFloat64ToInt32, Kind::TruncateFloat64ToInt32] {
        let mut graph = Graph::default();
        let block = graph.new_block();
        let word = place(
            &mut graph,
            block,
            Kind::InitialRegister(0),
            &[],
            Repr::Int32,
        );
        let wide = place(
            &mut graph,
            block,
            Kind::Int32ToFloat64,
            &[word],
            Repr::Float64,
        );
        let narrow = place(&mut graph, block, kind, &[wide], Repr::Int32);
        control(&mut graph, block, Kind::Return, &[narrow]);
        assert_eq!(
            fold(&mut graph, &mut vec![block], &mut vec![], |_, _| false),
            1
        );
        let ret = graph.block(block).control.unwrap();
        assert_eq!(graph.node(ret).inputs.as_slice(), [word]);
    }
}

#[test]
fn fold_float64_units_preserves_signed_zero_and_raw_inputs() {
    let mut graph = Graph::default();
    let block = graph.new_block();
    let one = graph.constant(Kind::ConstFloat64(1.0f64.to_bits()));
    let minus_zero = graph.constant(Kind::ConstFloat64((-0.0f64).to_bits()));
    let four = graph.constant(Kind::ConstFloat64(4.0f64.to_bits()));
    let raw = place(
        &mut graph,
        block,
        Kind::InitialRegister(0),
        &[],
        Repr::Float64,
    );
    let rounded = place(
        &mut graph,
        block,
        Kind::Float64Mul,
        &[raw, one],
        Repr::Float64,
    );
    let scaled = place(
        &mut graph,
        block,
        Kind::Float64Mul,
        &[one, rounded],
        Repr::Float64,
    );
    let zero = place(
        &mut graph,
        block,
        Kind::Float64Div,
        &[minus_zero, four],
        Repr::Float64,
    );
    let result = place(
        &mut graph,
        block,
        Kind::Float64Add,
        &[scaled, zero],
        Repr::Float64,
    );
    control(&mut graph, block, Kind::Return, &[result]);

    assert_eq!(
        fold(&mut graph, &mut vec![block], &mut vec![], |_, _| false),
        2
    );
    assert_eq!(graph.block(block).body, [raw, rounded, result]);
    assert_eq!(graph.node(result).inputs.as_slice(), [rounded, minus_zero]);
}

#[test]
fn a_constant_compare_branch_jumps_and_drops_its_dead_arm() {
    let mut graph = Graph::default();
    let b: Vec<BlockId> = (0..4).map(|_| graph.new_block()).collect();
    let zero = graph.constant(Kind::ConstInt32(0));
    let compare = place(
        &mut graph,
        b[0],
        Kind::Int32Compare(Condition::NotEqual),
        &[zero, zero],
        Repr::Tagged,
    );
    control(
        &mut graph,
        b[0],
        Kind::Branch {
            kind: BranchKind::Truthy,
            if_true: b[1],
            if_false: b[2],
        },
        &[compare],
    );
    let one = graph.constant(Kind::ConstInt32(1));
    let two = graph.constant(Kind::ConstInt32(2));
    control(&mut graph, b[1], Kind::Jump(b[3]), &[]);
    control(&mut graph, b[2], Kind::Jump(b[3]), &[]);
    let phi = graph.add_node(Kind::Phi, &[one, two], Repr::Int32);
    graph.node_mut(phi).block = Some(b[3]);
    graph.block_mut(b[3]).phis.push(phi);
    control(&mut graph, b[3], Kind::Return, &[phi]);
    graph.block_mut(b[1]).predecessors = vec![b[0]];
    graph.block_mut(b[2]).predecessors = vec![b[0]];
    graph.block_mut(b[3]).predecessors = vec![b[1], b[2]];
    let mut layout = b.clone();
    let mut headers = Vec::new();
    assert_eq!(fold(&mut graph, &mut layout, &mut headers, |_, _| false), 2);
    assert_eq!(layout, [b[0], b[2], b[3]], "the true arm is dead");
    let jump = graph.block(b[0]).control.unwrap();
    assert_eq!(graph.node(jump).kind, Kind::Jump(b[2]));
    assert_eq!(graph.block(b[3]).predecessors, [b[2]]);
    // The merge's phi had one input left and went; its user reads it.
    assert!(graph.block(b[3]).phis.is_empty());
    let ret = graph.block(b[3]).control.unwrap();
    assert_eq!(graph.node(ret).inputs.as_slice(), [two]);
}

#[test]
fn a_loop_whose_back_edge_is_dead_is_no_loop() {
    // b0 -> b1 (header) -> b2 (latch: JumpLoop b1) | b3 (exit) on `1 == 2`.
    let mut graph = Graph::default();
    let b: Vec<BlockId> = (0..4).map(|_| graph.new_block()).collect();
    let one = graph.constant(Kind::ConstInt32(1));
    let two = graph.constant(Kind::ConstInt32(2));
    control(&mut graph, b[0], Kind::Jump(b[1]), &[]);
    control(
        &mut graph,
        b[1],
        Kind::Branch {
            kind: BranchKind::Int32(Condition::Equal),
            if_true: b[2],
            if_false: b[3],
        },
        &[one, two],
    );
    control(&mut graph, b[2], Kind::JumpLoop(b[1]), &[]);
    control(&mut graph, b[3], Kind::Return, &[one]);
    graph.block_mut(b[1]).predecessors = vec![b[0], b[2]];
    graph.block_mut(b[1]).is_loop = true;
    graph.block_mut(b[2]).predecessors = vec![b[1]];
    graph.block_mut(b[3]).predecessors = vec![b[1]];
    let state = graph.add_frame_state(crate::graph::ir::FrameState {
        pc: 0,
        byte_pc: 0,
        function_id: 0,
        register_count: 0,
        registers: Vec::new(),
        caller: None,
    });
    let mut headers = vec![LoopHeader {
        block: b[1],
        state,
        phis: Vec::new(),
        speculate: true,
        hoist: true,
        exit_reasons: Default::default(),
    }];
    let mut layout = b.clone();
    assert_eq!(fold(&mut graph, &mut layout, &mut headers, |_, _| false), 1);
    assert_eq!(layout, [b[0], b[1], b[3]]);
    assert!(headers.is_empty());
    assert!(!graph.block(b[1]).is_loop);
    assert_eq!(graph.block(b[1]).predecessors, [b[0]]);
}

#[test]
fn a_branch_below_one_edge_of_the_same_test_takes_that_edge() {
    // b0 tests `x == 1`; b1 (its true edge) and b2 (its false edge) test it
    // again into b3 / b4, which merge in b5, which tests it once more.
    let mut graph = Graph::default();
    let b: Vec<BlockId> = (0..8).map(|_| graph.new_block()).collect();
    let x = place(&mut graph, b[0], Kind::InitialRegister(1), &[], Repr::Int32);
    let one = graph.constant(Kind::ConstInt32(1));
    let test = |if_true, if_false| Kind::Branch {
        kind: BranchKind::Int32(Condition::Equal),
        if_true,
        if_false,
    };
    control(&mut graph, b[0], test(b[1], b[2]), &[x, one]);
    control(&mut graph, b[1], test(b[3], b[4]), &[x, one]);
    control(&mut graph, b[2], test(b[3], b[4]), &[x, one]);
    control(&mut graph, b[3], Kind::Jump(b[5]), &[]);
    control(&mut graph, b[4], Kind::Jump(b[5]), &[]);
    control(&mut graph, b[5], test(b[6], b[7]), &[x, one]);
    control(&mut graph, b[6], Kind::Return, &[x]);
    control(&mut graph, b[7], Kind::Return, &[one]);
    graph.block_mut(b[1]).predecessors = vec![b[0]];
    graph.block_mut(b[2]).predecessors = vec![b[0]];
    graph.block_mut(b[3]).predecessors = vec![b[1], b[2]];
    graph.block_mut(b[4]).predecessors = vec![b[1], b[2]];
    graph.block_mut(b[5]).predecessors = vec![b[3], b[4]];
    graph.block_mut(b[6]).predecessors = vec![b[5]];
    graph.block_mut(b[7]).predecessors = vec![b[5]];
    let mut layout = b.clone();
    let mut headers = Vec::new();
    assert_eq!(fold(&mut graph, &mut layout, &mut headers, |_, _| false), 2);
    let jump = |graph: &Graph, block: BlockId| {
        graph.node(graph.block(block).control.unwrap()).kind.clone()
    };
    assert_eq!(jump(&graph, b[1]), Kind::Jump(b[3]));
    assert_eq!(jump(&graph, b[2]), Kind::Jump(b[4]));
    assert_eq!(graph.block(b[3]).predecessors, [b[1]]);
    assert_eq!(graph.block(b[4]).predecessors, [b[2]]);
    // Both edges of the first test reach the merge: its test stays.
    assert!(matches!(jump(&graph, b[5]), Kind::Branch { .. }));
    assert_eq!(layout, b);
}

#[test]
fn number_box_cannot_select_an_undefined_default() {
    let mut graph = Graph::default();
    let block = graph.new_block();
    let number = place(
        &mut graph,
        block,
        Kind::InitialRegister(0),
        &[],
        Repr::Float64,
    );
    let boxed = place(
        &mut graph,
        block,
        Kind::Float64ToTagged,
        &[number],
        Repr::Tagged,
    );
    let undefined = graph.constant(Kind::ConstTagged(tag::VALUE_UNDEFINED));
    let alternate = graph.constant(Kind::ConstFloat64(17.0f64.to_bits()));
    let result = place(
        &mut graph,
        block,
        Kind::Select(BranchKind::TaggedEqual),
        &[boxed, undefined, alternate, number],
        Repr::Float64,
    );
    control(&mut graph, block, Kind::Return, &[result]);

    assert_eq!(
        fold(&mut graph, &mut vec![block], &mut vec![], |_, _| false),
        1
    );
    assert_eq!(
        graph
            .node(graph.block(block).control.unwrap())
            .inputs
            .as_slice(),
        [number]
    );
    assert!(!graph.block(block).body.contains(&result));
}

#[test]
fn integer_identities_keep_unsigned_exits_and_checked_products() {
    let mut graph = Graph::default();
    let block = graph.new_block();
    let word = place(
        &mut graph,
        block,
        Kind::InitialRegister(0),
        &[],
        Repr::Int32,
    );
    let zero = graph.constant(Kind::ConstInt32(0));
    let one = graph.constant(Kind::ConstInt32(1));
    let full = graph.constant(Kind::ConstInt32(-1));
    let shift = graph.constant(Kind::ConstInt32(-32));
    let mut v = word;
    for (op, c) in [
        (Kind::Int32BitAnd, full),
        (Kind::Int32AddWrapping, zero),
        (Kind::Int32MulWrapping, one),
        (Kind::Int32BitXor, zero),
        (Kind::Int32BitOr, zero),
    ] {
        v = place(&mut graph, block, op, &[c, v], Repr::Int32);
    }
    let signed = place(
        &mut graph,
        block,
        Kind::Int32ShiftRight,
        &[v, shift],
        Repr::Int32,
    );
    let unsigned = place(
        &mut graph,
        block,
        Kind::Int32ShiftRightLogical,
        &[signed, shift],
        Repr::Int32,
    );
    let checked = place(
        &mut graph,
        block,
        Kind::Int32Mul,
        &[unsigned, zero],
        Repr::Int32,
    );
    control(&mut graph, block, Kind::Return, &[checked]);
    fold(&mut graph, &mut vec![block], &mut vec![], |_, _| false);
    assert_eq!(graph.block(block).body, [word, unsigned, checked]);
    assert_eq!(graph.node(unsigned).inputs[..], [word, shift]);
}

#[test]
fn constant_products_wrap_before_unsigned_widening() {
    let mut graph = Graph::default();
    let block = graph.new_block();
    let max = graph.constant(Kind::ConstInt32(i32::MAX));
    let two = graph.constant(Kind::ConstInt32(2));
    let product = place(
        &mut graph,
        block,
        Kind::Int32MulWrapping,
        &[max, two],
        Repr::Int32,
    );
    let count = graph.constant(Kind::ConstInt32(32));
    let wide = place(
        &mut graph,
        block,
        Kind::Uint32ShiftRightToFloat64,
        &[product, count],
        Repr::Float64,
    );
    control(&mut graph, block, Kind::Return, &[wide]);
    fold(&mut graph, &mut vec![block], &mut vec![], |_, _| false);
    let result = graph.node(graph.block(block).control.unwrap()).inputs[0];
    assert_eq!(
        graph.node(result).kind,
        Kind::ConstFloat64(4294967294f64.to_bits())
    );
}
