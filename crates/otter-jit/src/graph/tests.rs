//! Execution tests of the graph tier on hand-built bytecode.
//!
//! # Contents
//! - A harness that compiles a test snapshot and runs its tier entry over a
//!   fake published interpreter frame.
//! - Straight-line, branch and loop programs over int32 and float64
//!   feedback, and exact deopt exits.
//! - Every node kind's declared slow-path stubs agree with what its
//!   properties and alias analysis allow it to observe and invalidate.
//! - A cancelled request stops before bytecode analysis can reject its body.
//! - Batched induction updates preserve the exact poll charge and the
//!   original scalar frame when a later addition overflows.
//!
//! # Invariants
//! Test registers and the published native frame outlive each tier entry.
//! Both ordinary and OSR calls use the same scoped machine entry.
//!
//! # See also
//! [super::emission] owns the finalized code and entry offset.

use otter_bytecode::{Op, Operand};
use otter_vm::{
    JitCompileSnapshot, Value,
    jit::JitTestInstruction,
    jit_feedback::{ARITH_FLOAT64, ARITH_INT32, ArithFeedback},
    native_abi::{
        Frame, JitCtx, JitEntry, NativeFrameFlags, NativeFrameKind, NativeResultDomain,
        NativeResultPair, NativeResultStatus, VmFrameHeader, VmThread,
    },
    value::tag,
};

use crate::entry::TransitionTable;

fn snapshot(params: u16, registers: u16, code: Vec<(Op, Vec<Operand>)>) -> JitCompileSnapshot {
    let instructions = code
        .into_iter()
        .enumerate()
        .map(|(pc, (op, operands))| JitTestInstruction::new(op, pc as u32, pc as u32 * 4, operands))
        .collect();
    let mut view = JitCompileSnapshot::without_feedback(90, params, registers, instructions);
    view.object_shape_byte = 8;
    view
}

fn seed(view: &mut JitCompileSnapshot, pcs: &[u32], bits: u8) {
    for &pc in pcs {
        view.seed_arith_feedback_for_test(pc, ArithFeedback::from_bits(bits));
    }
}

#[test]
fn cancellation_precedes_bytecode_analysis() {
    // An empty body fails analysis unless cancellation stops the request first.
    let view = JitCompileSnapshot::without_feedback(90, 0, 0, Vec::new());
    let cancellation = otter_vm::JitCompileCancellation::default();
    cancellation.cancel();
    let result = super::compile_optimized(
        &view,
        7000,
        &TransitionTable::resolve(),
        &crate::NativeCodeSpace::new(),
        None,
        None,
        false,
        &cancellation,
    );
    assert!(matches!(result, Err(crate::CompileFailure::Cancelled)));
}

/// Run the tier entry over a frame holding `args`; returns the result pair
/// and the frame window afterwards.
fn run(view: &JitCompileSnapshot, args: &[u64]) -> (NativeResultPair, Vec<u64>) {
    let (result, window, _) = run_counted(view, args);
    (result, window)
}

fn run_counted(view: &JitCompileSnapshot, args: &[u64]) -> (NativeResultPair, Vec<u64>, u64) {
    let transitions = TransitionTable::resolve();
    let compiled = super::compile(
        view,
        7001,
        &transitions,
        &crate::routines::fixture_routines(view, &transitions),
        None,
        false,
        &Default::default(),
    )
    .expect("graph compile");
    let register_count = view.code_block.register_count;
    let mut window = vec![Value::undefined().to_bits(); usize::from(register_count)];
    window[..args.len()].copy_from_slice(args);
    let mut frame = Frame::new(
        VmFrameHeader {
            function_id: view.code_block.id,
            pc: 0,
            register_count,
            kind: NativeFrameKind::Optimizing,
            flags: NativeFrameFlags::empty(),
        },
        window.as_mut_ptr() as u64,
        Value::undefined(),
        Value::undefined(),
    );
    let (result, work) = enter(&compiled.emission, &mut frame);
    (result, window, work)
}

/// Invoke the generated entry before any borrowed frame or mapping expires.
#[expect(unsafe_code, reason = "call the finalized Graph tier entry")]
fn enter(emission: &super::emission::Emission, frame: &mut Frame) -> (NativeResultPair, u64) {
    let heap = otter_gc::GcHeap::new().expect("test heap");
    let interrupt = 0_u8;
    let mut fuel = i64::MAX as u64;
    let mut thread = VmThread::empty();
    thread.interrupt_cell = std::ptr::addr_of!(interrupt) as u64;
    thread.gc_heap = std::ptr::from_ref(&heap) as u64;
    thread.backedge_fuel_cell = std::ptr::addr_of_mut!(fuel) as u64;
    let mut error = None;
    let mut ctx = JitCtx {
        thread: std::ptr::addr_of_mut!(thread),
        native_frame: std::ptr::from_mut(frame),
        error: &mut error,
        generated_depth_limit: u64::MAX,
        alloc_window: otter_vm::jit::JitMachineAllocationWindow::disabled(),
        runtime_stats: std::ptr::null_mut(),
        global_this_offset: std::ptr::null(),
        native_stack_limit: 0,
        generated_feedback_clean: 1,
        completion_destination: u32::MAX,
        completion_generation: 0,
        pending_call: otter_vm::native_abi::CallRequest::EMPTY,
        completion: NativeResultPair::success(Value::UNDEFINED),
    };
    thread.frame_cell = std::ptr::addr_of_mut!(ctx.native_frame) as u64;
    // SAFETY: the offset is the public tier entry of this exact finalized
    // emission. Its mapping, frame, thread and all backing cells stay live
    // across this synchronous call, including for the OSR dispatch.
    let entry: JitEntry = unsafe {
        std::mem::transmute(
            emission
                .buffer
                .ptr(dynasmrt::AssemblyOffset(emission.tier_entry)),
        )
    };
    let result = entry(&mut ctx);
    assert_eq!(ctx.native_frame, std::ptr::from_mut(frame));
    assert_eq!(
        thread.frame_cell,
        std::ptr::addr_of_mut!(ctx.native_frame) as u64
    );
    (result, i64::MAX as u64 - fuel)
}

fn int(value: i32) -> u64 {
    tag::box_int32(value)
}

fn returned(result: NativeResultPair) -> u64 {
    assert_eq!(
        result.validate(NativeResultDomain::Compiled),
        Some(NativeResultStatus::Success),
        "expected a normal return, got {result:?}"
    );
    result.payload_bits()
}

#[test]
fn branch_proofs_apply_only_to_the_compared_value_on_the_proved_edge() {
    use super::ir::{BranchKind, Condition, Graph, Kind, Repr};
    for (cmp, on_true, limit, step, join, proven) in [
        (Condition::Less, true, None, 1, false, true),
        (Condition::Less, false, None, 1, false, false),
        (Condition::Less, true, None, 2, false, false),
        (Condition::Less, true, None, 1, true, false),
        (Condition::LessEqual, true, Some(i32::MAX), 1, false, false),
        (Condition::LessEqual, false, None, -1, false, true),
        (
            Condition::GreaterEqual,
            true,
            Some(i32::MIN),
            -1,
            false,
            false,
        ),
        (
            Condition::Greater,
            true,
            Some(i32::MIN + 7),
            -8,
            false,
            true,
        ),
        (
            Condition::Greater,
            true,
            Some(i32::MIN + 7),
            -9,
            false,
            false,
        ),
        (
            Condition::GreaterEqual,
            false,
            Some(i32::MAX - 7),
            8,
            false,
            true,
        ),
        (Condition::NotEqual, true, Some(100), 1, false, false),
    ] {
        let mut g = Graph::default();
        let [entry, yes, no] = std::array::from_fn(|_| g.new_block());
        let compared = g.add_node(Kind::InitialRegister(0), &[], Repr::Int32);
        let other = g.add_node(Kind::InitialRegister(1), &[], Repr::Int32);
        let end = match limit {
            Some(n) => g.constant(Kind::ConstInt32(n)),
            None => g.add_node(Kind::InitialRegister(2), &[], Repr::Int32),
        };
        let branch = g.add_node(
            Kind::Branch {
                kind: BranchKind::Int32(cmp),
                if_true: yes,
                if_false: no,
            },
            &[compared, end],
            Repr::None,
        );
        g.block_mut(entry).control = Some(branch);
        let body = if on_true { yes } else { no };
        g.block_mut(body).predecessors.push(entry);
        if join {
            g.block_mut(body)
                .predecessors
                .push(if on_true { no } else { yes });
        }
        let amount = g.constant(Kind::ConstInt32(step));
        for value in [compared, other] {
            let update = g.add_node(Kind::Int32Add, &[value, amount], Repr::Int32);
            g.block_mut(body).body.push(update);
        }
        super::loop_element_ranges::prove_branch_offsets(&mut g, &[entry, yes, no]);
        let updates = &g.block(body).body;
        assert_eq!(g.node(updates[0]).kind == Kind::Int32AddWrapping, proven);
        assert_eq!(g.node(updates[1]).kind, Kind::Int32Add);
    }
}

#[test]
fn string_length_edge_only_covers_the_exact_receiver_and_signed_index() {
    use super::ir::{BranchKind, Condition, Graph, Kind, Repr, StringIndexGuard as Guard};
    for (condition, expected) in [
        (Condition::Less, Guard::NonNegative),
        (Condition::LessEqual, Guard::Bounds),
    ] {
        let mut graph = Graph::default();
        let [entry, yes, no] = std::array::from_fn(|_| graph.new_block());
        let receiver = graph.add_node(Kind::InitialRegister(0), &[], Repr::Tagged);
        let other = graph.add_node(Kind::InitialRegister(1), &[], Repr::Tagged);
        let index = graph.add_node(Kind::InitialRegister(2), &[], Repr::Int32);
        let length = graph.add_node(Kind::LoadStringLength, &[receiver], Repr::Int32);
        let branch = graph.add_node(
            Kind::Branch {
                kind: BranchKind::Int32(condition),
                if_true: yes,
                if_false: no,
            },
            &[index, length],
            Repr::None,
        );
        graph.block_mut(entry).control = Some(branch);
        graph.block_mut(yes).predecessors.push(entry);
        for inputs in [[receiver, index], [other, index], [receiver, length]] {
            let read = graph.add_node(
                Kind::StringCharCodeAt {
                    code_point: true,
                    guard: Guard::Bounds,
                },
                &inputs,
                Repr::Int32,
            );
            graph.block_mut(yes).body.push(read);
        }
        super::loop_element_ranges::prove_branch_offsets(&mut graph, &[entry, yes, no]);
        for (&read, wanted) in
            graph
                .block(yes)
                .body
                .iter()
                .zip([expected, Guard::Bounds, Guard::Bounds])
        {
            assert!(
                matches!(graph.node(read).kind, Kind::StringCharCodeAt { guard, .. } if guard == wanted)
            );
        }
    }
}

#[test]
fn load_hole_keeps_the_internal_sentinel_without_a_generic_operation() {
    let view = snapshot(
        0,
        1,
        vec![
            (Op::LoadHole, vec![Operand::Register(0)]),
            (Op::Return, vec![Operand::Register(0)]),
        ],
    );
    assert_eq!(returned(run(&view, &[]).0), tag::VALUE_HOLE);
}

#[test]
fn captured_splices_report_exact_nested_source_owners_and_instruction_costs() {
    use otter_vm::jit::{JitDirectCallPlan, JitDirectCallThisMode, JitDirectCallee};
    use otter_vm::{
        JitCompilerDiagnostic, JitFunctionCode, JitInlineCallee, JitInlineLoweringOutcome,
    };
    use std::sync::Arc;

    fn give_id(view: &mut JitCompileSnapshot, fid: u32) {
        Arc::get_mut(&mut view.code_block).unwrap().id = fid;
    }

    fn offer(caller: &mut JitCompileSnapshot, body: Arc<JitCompileSnapshot>) {
        caller.instructions[0].call_attempted = true;
        caller.direct_callees.insert(
            0,
            vec![JitDirectCallee {
                plan: JitDirectCallPlan {
                    function_id: body.code_block.id,
                    code_object_id: 1,
                    entry_cell: 0,
                    tier: NativeFrameKind::Baseline,
                    this_mode: JitDirectCallThisMode::StrictOrLexical,
                    is_derived_constructor: false,
                    call_flags: 0,
                    callee_cell: 0,
                },
                receiver_allocation: None,
            }],
        );
        caller.inline_callees.insert(0, JitInlineCallee { body });
    }

    // The innermost body has no exits of its own: source attribution must
    // come from accepted graph origins rather than deopt frame recipes.
    let mut leaf = snapshot(0, 1, vec![(Op::ReturnUndefined, vec![])]);
    give_id(&mut leaf, 91);
    let leaf = Arc::new(leaf);
    let mut middle = snapshot(
        1,
        2,
        vec![
            (
                Op::Call,
                vec![
                    Operand::Register(1),
                    Operand::Register(0),
                    Operand::ConstIndex(0),
                ],
            ),
            (Op::Return, vec![Operand::Register(1)]),
        ],
    );
    give_id(&mut middle, 92);
    offer(&mut middle, leaf.clone());
    let middle = Arc::new(middle);
    let mut root = snapshot(
        2,
        3,
        vec![
            (
                Op::Call,
                vec![
                    Operand::Register(2),
                    Operand::Register(0),
                    Operand::ConstIndex(1),
                    Operand::Register(1),
                ],
            ),
            (Op::Return, vec![Operand::Register(2)]),
        ],
    );
    offer(&mut root, middle.clone());
    let transitions = TransitionTable::resolve();
    let disabled = super::compile_optimized(
        &root,
        7002,
        &transitions,
        &crate::NativeCodeSpace::new(),
        None,
        None,
        false,
        &Default::default(),
    )
    .expect("nested graph without events");
    assert!(disabled.diagnostics.is_empty());
    assert_eq!(disabled.code.spliced_functions(), &[91, 92]);

    let captured = super::compile_optimized(
        &root,
        7003,
        &transitions,
        &crate::NativeCodeSpace::new(),
        None,
        None,
        true,
        &Default::default(),
    )
    .expect("nested graph with events");
    assert_eq!(captured.code.spliced_functions(), &[91, 92]);
    assert_eq!(
        captured.diagnostics.as_ref(),
        &[
            JitCompilerDiagnostic::InlinePlan(otter_vm::jit_debug::JitInlinePlanDecision {
                parent_function_id: 90,
                instruction_pc: 0,
                callee_function_id: 92,
                target_index: None,
                instructions: 2,
                admission: otter_vm::jit_inline_plan::InlineAdmission::Small,
                retained_splices: 1
            }),
            JitCompilerDiagnostic::InlinePlan(otter_vm::jit_debug::JitInlinePlanDecision {
                parent_function_id: 92,
                instruction_pc: 0,
                callee_function_id: 91,
                target_index: None,
                instructions: 1,
                admission: otter_vm::jit_inline_plan::InlineAdmission::Small,
                retained_splices: 1
            }),
            JitCompilerDiagnostic::InlineLowered {
                parent_function_id: 90,
                instruction_pc: 0,
                byte_pc: 0,
                callee_function_id: 92,
                depth: 1,
                cost: middle.code_block.instruction_count(),
                outcome: JitInlineLoweringOutcome::Inlined,
            },
            JitCompilerDiagnostic::InlineLowered {
                parent_function_id: 92,
                instruction_pc: 0,
                byte_pc: 0,
                callee_function_id: 91,
                depth: 2,
                cost: leaf.code_block.instruction_count(),
                outcome: JitInlineLoweringOutcome::Inlined,
            },
        ]
    );

    // A large, cold prepared target never enters the optimizing plan.
    let mut cold = snapshot(0, 1, vec![(Op::ReturnUndefined, vec![]); 32]);
    give_id(&mut cold, 93);
    cold.inline_frequency = Some(0.0);
    offer(&mut root, Arc::new(cold));
    let declined = super::compile_optimized(
        &root,
        7004,
        &transitions,
        &crate::NativeCodeSpace::new(),
        None,
        None,
        true,
        &Default::default(),
    )
    .expect("cold target keeps the call");
    assert!(
        matches!(declined.diagnostics.as_ref(),[JitCompilerDiagnostic::InlinePlan(decision)] if matches!(decision.admission, otter_vm::jit_inline_plan::InlineAdmission::Rejected {
            reason: otter_vm::jit_inline_plan::InlineLimit::LowFrequency
        }) && decision.retained_splices==0 && decision.callee_function_id==93)
    );
}

#[test]
fn int32_add_returns_boxed_sum() {
    let mut view = snapshot(
        2,
        3,
        vec![
            (
                Op::Add,
                vec![
                    Operand::Register(2),
                    Operand::Register(0),
                    Operand::Register(1),
                ],
            ),
            (Op::Return, vec![Operand::Register(2)]),
        ],
    );
    seed(&mut view, &[0], ARITH_INT32);
    let (result, _) = run(&view, &[int(40), int(2)]);
    assert_eq!(returned(result), int(42));
    let (result, _) = run(
        &view,
        &[Value::double(40.0).to_bits(), Value::double(2.0).to_bits()],
    );
    assert_eq!(returned(result), int(42));
    let original = [Value::double(-0.0).to_bits(), int(0)];
    let (result, window) = run(&view, &original);
    assert_eq!(
        result.validate(NativeResultDomain::Compiled),
        Some(NativeResultStatus::SideExit)
    );
    assert_eq!(&window[..2], &original);
}

#[test]
fn float64_mul_boxes_canonically() {
    let mut view = snapshot(
        2,
        3,
        vec![
            (
                Op::Mul,
                vec![
                    Operand::Register(2),
                    Operand::Register(0),
                    Operand::Register(1),
                ],
            ),
            (Op::Return, vec![Operand::Register(2)]),
        ],
    );
    seed(&mut view, &[0], ARITH_INT32 | ARITH_FLOAT64);
    let (result, _) = run(
        &view,
        &[
            Value::number_f64(1.5).to_bits(),
            Value::number_f64(3.0).to_bits(),
        ],
    );
    assert_eq!(returned(result), Value::number_f64(4.5).to_bits());
    let (result, _) = run(
        &view,
        &[
            Value::number_f64(2.0).to_bits(),
            Value::number_f64(3.0).to_bits(),
        ],
    );
    assert_eq!(
        returned(result),
        Value::double(6.0).to_bits(),
        "an integral float64 result stays a Double"
    );
}

/// `s = 0; i = 0; while (i < n) { s = s + i; i = i + 1 } return s`.
fn sum_loop() -> JitCompileSnapshot {
    let mut view = snapshot(
        1,
        4,
        vec![
            (Op::LoadInt32, vec![Operand::Register(1), Operand::Imm32(0)]),
            (Op::LoadInt32, vec![Operand::Register(2), Operand::Imm32(0)]),
            (
                Op::LessThan,
                vec![
                    Operand::Register(3),
                    Operand::Register(2),
                    Operand::Register(0),
                ],
            ),
            (
                Op::JumpIfFalse,
                vec![Operand::Imm32(3), Operand::Register(3)],
            ),
            (
                Op::Add,
                vec![
                    Operand::Register(1),
                    Operand::Register(1),
                    Operand::Register(2),
                ],
            ),
            (
                Op::AddImm,
                vec![
                    Operand::Register(2),
                    Operand::Register(2),
                    Operand::Imm32(1),
                ],
            ),
            (Op::Jump, vec![Operand::Imm32(-5)]),
            (Op::Return, vec![Operand::Register(1)]),
        ],
    );
    seed(&mut view, &[2, 4, 5], ARITH_INT32);
    view
}

#[test]
fn affine_loops_charge_every_iteration_and_exit_at_scalar_overflow() {
    use Operand::{Imm32, Register};
    for descending in [true, false] {
        let (test, step) = if descending {
            (Op::GreaterThan, -1)
        } else {
            (Op::LessThan, 1)
        };
        let mut view = snapshot(
            4,
            5,
            vec![
                (test, vec![Register(4), Register(0), Register(1)]),
                (Op::JumpIfFalse, vec![Imm32(3), Register(4)]),
                (
                    if descending { Op::Sub } else { Op::Add },
                    vec![Register(2), Register(2), Register(3)],
                ),
                (Op::AddImm, vec![Register(0), Register(0), Imm32(step)]),
                (Op::Jump, vec![Imm32(-5)]),
                (Op::Return, vec![Register(2)]),
            ],
        );
        seed(&mut view, &[0, 2, 3], ARITH_INT32);
        let transitions = TransitionTable::resolve();
        let compiled = super::compile(
            &view,
            7001,
            &transitions,
            &crate::routines::fixture_routines(&view, &transitions),
            None,
            false,
            &Default::default(),
        )
        .unwrap();
        let graph = &compiled.built.graph;
        assert!(
            graph
                .nodes
                .iter()
                .any(|n| matches!(n.kind, super::ir::Kind::Int32LoopStep { .. })),
            "{}",
            graph.dump(&compiled.built.layout)
        );
        let start = if descending { 127 } else { -127 };
        let (result, _, fuel) = run_counted(&view, &[int(start), int(0), int(11), int(7)]);
        assert_eq!(returned(result), int(11 + step * 127 * 7));
        assert_eq!(fuel, 127);
        let edge = if descending { i32::MIN } else { i32::MAX };
        let (result, window) = run(&view, &[int(start), int(0), int(edge - step * 2), int(1)]);
        assert_eq!(
            result.validate(NativeResultDomain::Compiled),
            Some(NativeResultStatus::SideExit)
        );
        assert_eq!(
            &window[..4],
            &[int(start + step * 2), int(0), int(edge), int(1)]
        );
    }
}

#[test]
fn int32_loop_sums() {
    let view = sum_loop();
    let (result, _) = run(&view, &[int(10)]);
    assert_eq!(returned(result), int(45));
    let (result, _) = run(&view, &[int(0)]);
    assert_eq!(returned(result), int(0));
}

#[test]
fn a_sign_bit_branch_preserves_the_masked_value_on_its_taken_edge() {
    use Operand::{Imm32, Register};
    let mut view = snapshot(
        1,
        4,
        vec![
            (
                Op::BitwiseAndImm,
                vec![Register(1), Register(0), Imm32(i32::MIN)],
            ),
            (Op::LoadInt32, vec![Register(2), Imm32(0)]),
            (Op::Equal, vec![Register(3), Register(1), Register(2)]),
            (Op::JumpIfTrue, vec![Imm32(1), Register(3)]),
            (Op::Return, vec![Register(1)]),
            (Op::Return, vec![Register(0)]),
        ],
    );
    seed(&mut view, &[0, 2], ARITH_INT32);
    for (input, expected) in [(-1, i32::MIN), (7, 7), (0, 0)] {
        assert_eq!(returned(run(&view, &[int(input)]).0), int(expected));
    }
}

#[test]
fn branches_merge_through_phis() {
    // r1 = a < b ? a : b ; return r1 + 1
    let mut view = snapshot(
        2,
        4,
        vec![
            (
                Op::LessThan,
                vec![
                    Operand::Register(3),
                    Operand::Register(0),
                    Operand::Register(1),
                ],
            ),
            (
                Op::JumpIfFalse,
                vec![Operand::Imm32(2), Operand::Register(3)],
            ),
            (Op::Move, vec![Operand::Register(2), Operand::Register(0)]),
            (Op::Jump, vec![Operand::Imm32(1)]),
            (Op::Move, vec![Operand::Register(2), Operand::Register(1)]),
            (
                Op::AddImm,
                vec![
                    Operand::Register(2),
                    Operand::Register(2),
                    Operand::Imm32(1),
                ],
            ),
            (Op::Return, vec![Operand::Register(2)]),
        ],
    );
    seed(&mut view, &[0, 5], ARITH_INT32);
    // The builder's diamond, edge blocks and all, picks with one select.
    let transitions = TransitionTable::resolve();
    let compiled = super::compile(
        &view,
        7002,
        &transitions,
        &crate::routines::fixture_routines(&view, &transitions),
        None,
        false,
        &Default::default(),
    )
    .expect("graph compile");
    let graph = &compiled.built.graph;
    let selects = compiled
        .built
        .layout
        .iter()
        .flat_map(|&block| graph.block(block).body.iter())
        .filter(|&&node| matches!(graph.node(node).kind, super::ir::Kind::Select(_)))
        .count();
    assert_eq!(selects, 1, "{}", graph.dump(&compiled.built.layout));
    let (result, _) = run(&view, &[int(3), int(7)]);
    assert_eq!(returned(result), int(4));
    let (result, _) = run(&view, &[int(9), int(7)]);
    assert_eq!(returned(result), int(8));
}

#[test]
fn int32_overflow_deopts_before_the_add() {
    let mut view = snapshot(
        2,
        3,
        vec![
            (
                Op::Add,
                vec![
                    Operand::Register(2),
                    Operand::Register(0),
                    Operand::Register(1),
                ],
            ),
            (Op::Return, vec![Operand::Register(2)]),
        ],
    );
    seed(&mut view, &[0], ARITH_INT32);
    let args = [int(i32::MAX), int(1)];
    let (result, window) = run(&view, &args);
    assert_eq!(
        result.validate(NativeResultDomain::Compiled),
        Some(NativeResultStatus::SideExit),
        "overflow leaves through the eager deopt, got {result:?}"
    );
    assert_eq!(
        &window[..2],
        &args,
        "the operands are rebuilt in the window"
    );
}

#[test]
fn wrong_type_deopts_with_loop_state() {
    // The loop bound turns out not to be an int32: the check exits before
    // the comparison with the loop's registers rebuilt.
    let view = sum_loop();
    let bound = Value::undefined().to_bits();
    let (result, window) = run(&view, &[bound]);
    assert_eq!(
        result.validate(NativeResultDomain::Compiled),
        Some(NativeResultStatus::SideExit)
    );
    assert_eq!(window[0], bound);
    assert_eq!(window[1], int(0));
    assert_eq!(window[2], int(0));
}

/// `count = 0; for (round < n) for (i < 4) count = count + v; return count`.
fn nested_loops() -> JitCompileSnapshot {
    let mut view = snapshot(
        2,
        6,
        vec![
            (Op::LoadInt32, vec![Operand::Register(2), Operand::Imm32(0)]),
            (Op::LoadInt32, vec![Operand::Register(3), Operand::Imm32(0)]),
            (
                Op::LessThan,
                vec![
                    Operand::Register(4),
                    Operand::Register(3),
                    Operand::Register(0),
                ],
            ),
            (
                Op::JumpIfFalse,
                vec![Operand::Imm32(8), Operand::Register(4)],
            ),
            (Op::LoadInt32, vec![Operand::Register(5), Operand::Imm32(0)]),
            (
                Op::LessThanImm,
                vec![
                    Operand::Register(4),
                    Operand::Register(5),
                    Operand::Imm32(4),
                ],
            ),
            (
                Op::JumpIfFalse,
                vec![Operand::Imm32(3), Operand::Register(4)],
            ),
            (
                Op::Add,
                vec![
                    Operand::Register(2),
                    Operand::Register(2),
                    Operand::Register(1),
                ],
            ),
            (
                Op::AddImm,
                vec![
                    Operand::Register(5),
                    Operand::Register(5),
                    Operand::Imm32(1),
                ],
            ),
            (Op::Jump, vec![Operand::Imm32(-5)]),
            (
                Op::AddImm,
                vec![
                    Operand::Register(3),
                    Operand::Register(3),
                    Operand::Imm32(1),
                ],
            ),
            (Op::Jump, vec![Operand::Imm32(-10)]),
            (Op::Return, vec![Operand::Register(2)]),
        ],
    );
    seed(&mut view, &[2, 5, 7, 8, 10], ARITH_INT32);
    view
}

#[test]
fn nested_loops_carry_values_through_both_headers() {
    let view = nested_loops();
    let transitions = TransitionTable::resolve();
    let compiled = super::compile(
        &view,
        7001,
        &transitions,
        &crate::routines::fixture_routines(&view, &transitions),
        None,
        false,
        &Default::default(),
    )
    .expect("graph compile");
    let dump = compiled.built.graph.dump(&compiled.built.layout);
    let (result, _) = run(&view, &[int(10), int(1)]);
    assert_eq!(
        returned(result),
        int(40),
        "{dump}\n{:#?}",
        compiled.allocation.edges
    );
}

#[path = "osr_tests.rs"]
mod osr_tests;

/// One node of every kind, with each payload that selects other slow paths.
fn every_kind() -> Vec<super::ir::Kind> {
    use super::ir::{BlockId, BranchKind, Condition, DeoptReason, Kind};
    use otter_vm::jit::{
        JitArrayLayout, JitBodySlot, JitElementRepr, JitHoleBitmap, JitReceiverAllocationPlan,
    };
    use otter_vm::object::FieldLocation;
    let plan = JitReceiverAllocationPlan {
        new_target_function_id: 1,
        new_target_is_class: false,
        family_id: 1,
        family_cell: 8,
        receiver_shape: 0,
        initial_field_count: 0,
        inline_capacity: 4,
        prototype_validity: None,
        prototype_root: 16,
    };
    let holes = JitHoleBitmap {
        capacity_byte: 0,
        hole_count_byte: 4,
        storage_kind_byte: 8,
        kind_byte: 12,
        packed_kind: 1,
        holey_kind: 2,
    };
    let field = FieldLocation::inline(0);
    let condition = Condition::Less;
    let mut kinds = vec![
        Kind::ConstTagged(0),
        Kind::ConstInt32(0),
        Kind::ConstFloat64(0),
        Kind::InitialRegister(0),
        Kind::LoadThis,
        Kind::LoadNewTarget,
        Kind::LoadClosure,
        Kind::LoadLiteral {
            byte_pc: 0,
            is_string: true,
        },
        Kind::LoadGlobalBinding(0),
        Kind::LoadGlobalThis,
        Kind::LoadWindow(0),
        Kind::Phi,
        Kind::Select(BranchKind::Truthy),
        Kind::AllocationGroup(0),
        Kind::AllocationProjection(0),
        Kind::NewObject,
        Kind::NewNullPrototypeObject,
        Kind::NewArrayEmpty,
        Kind::NewRegExp(0),
        Kind::NewObjectLiteral { fields: None },
        Kind::NewArrayLiteral,
        Kind::NativeNewContext(0),
        Kind::CopyContext,
        Kind::NewClosure,
        Kind::NewReceiver(plan),
        Kind::MaterializeReceiver(0),
        Kind::CheckReceiverPlan(plan),
        Kind::Virtual(otter_vm::deopt::VirtualObjectKind::FixedArray),
        Kind::NewArrayWithLength,
        Kind::NewRestArray(0),
        Kind::PrimitiveAdd {
            input_strings: [false; 2],
        },
        Kind::ArrayCharCodeSpan,
        Kind::AppendArrayCharCodes,
        Kind::NumberToString,
        Kind::BigIntBinary(otter_vm::bigint::ops::Operator::Add),
        Kind::PrimitiveCompare(condition),
        Kind::Int32Add,
        Kind::Int32Sub,
        Kind::Int32AddWrapping,
        Kind::Int32SubWrapping,
        Kind::Int32WithShift {
            op: super::ir::ShiftedIntOp::Add,
            shift: super::ir::ShiftedIntValue::Left,
            amount: 2,
        },
        Kind::Int32Mul,
        Kind::Int32MulWrapping,
        Kind::Int32LoopStep {
            descending: true,
            subtract: false,
        },
        Kind::Int32MultiplyAccumulate { subtract: false },
        Kind::Int32MultiplyAccumulate { subtract: true },
        Kind::Int32MulIdentifyZeros,
        Kind::Int32Div,
        Kind::Int32Mod,
        Kind::Int32Negate,
        Kind::Int32BitAnd,
        Kind::Int32BitOr,
        Kind::Int32BitXor,
        Kind::Int32BitNot,
        Kind::TaggedInt32Bit { bit: 2, set: true },
        Kind::Int32ShiftLeft,
        Kind::Int32ShiftRight,
        Kind::Int32ShiftRightLogical,
        Kind::Int32ShiftRightLogicalWrapping,
        Kind::Uint32ShiftRightToFloat64,
        Kind::Int32Compare(condition),
        Kind::Float64Add,
        Kind::Float64Sub,
        Kind::Float64Mul,
        Kind::Float64Div,
        Kind::Float64Negate,
        Kind::Float64Mod,
        Kind::Float64Math(otter_bytecode::method_id::MathMethod::Sqrt),
        Kind::Float64Math(otter_bytecode::method_id::MathMethod::Pow),
        Kind::Float64Compare(condition),
        Kind::CheckedNumberToInt32,
        Kind::CheckedTaggedToFloat64,
        Kind::Int32ToTagged,
        Kind::Float64ToTagged,
        Kind::Int32ToFloat64,
        Kind::TruncateFloat64ToInt32,
        Kind::CheckedFloat64ToInt32,
        Kind::CheckedTaggedToIndex,
        Kind::CheckedFloat64ToIndex,
        Kind::StrictEqual {
            negate: false,
            same_value: false,
        },
        Kind::StringLengthOrSentinel,
        Kind::StringEqualsLiteral {
            literal: super::ir::NodeId(0),
            negate: false,
            value_is_string: true,
            length_proved: true,
        },
        Kind::NumberTest(otter_vm::jit_static_native::JitNumberTest::Integer),
        Kind::IsArray,
        Kind::LooseEqual { negate: false },
        Kind::NullishEqual {
            negate: false,
            object_or_nullish: false,
        },
        Kind::ToBoolean,
        Kind::LogicalNot,
        Kind::TypeOfCode,
        Kind::TypeOfName,
        Kind::TestTypeOf { test: 0 },
        Kind::CheckNumber,
        Kind::CheckString,
        Kind::CheckNotNullish { mask: 1 },
        Kind::CheckFieldTypes(Default::default()),
        Kind::CheckShapes {
            shapes: Default::default(),
            writable: true,
            cell_proved: false,
        },
        Kind::CheckBounds,
        Kind::CheckLoopTripCount { inclusive: true },
        Kind::CheckLoopIndexRange {
            min_offset: 0,
            max_offset: 1,
        },
        Kind::CheckArrayBufferProtector,
        Kind::CheckArrayIndexProtector,
        Kind::CheckArrayIteration(0),
        Kind::CheckElements {
            receiver: otter_vm::jit::JitElementReceiver::Unsupported,
            guards: [None, None],
            holes: Some(holes),
            cached_base: None,
        },
        Kind::ProbeTypedView(super::ir::TypedViewLayout {
            map: 0,
            cached_base: 72,
            length: 32,
        }),
        Kind::LoadTypedElementsBase {
            byte: 8,
            view_length: true,
        },
        Kind::CheckElementPresent,
        Kind::LoadPresentElement { exact_int32: false },
        Kind::LoadPresentElement { exact_int32: true },
        Kind::LoadElementOrUndefined,
        Kind::CheckHoleyElementPresent(holes),
        Kind::LoadOwnField { field, atom: 0 },
        Kind::LoadNumberOwnField {
            double_only: false,
            field,
            atom: 0,
        },
        Kind::LoadArrayExpando(JitArrayLayout::default()),
        Kind::StringFromCharCode,
        Kind::StringFromLatin1Packet(3),
        Kind::StringUnitOrSentinel,
        Kind::StringCharCodeAt {
            code_point: false,
            guard: super::ir::StringIndexGuard::TypeAndBounds,
        },
        Kind::LoadStringLength,
        Kind::LoadFunctionBag,
        Kind::LoadFunctionBagCell(0),
        Kind::StoreOwnField {
            field,
            atom: 0,
            owners: Default::default(),
        },
        Kind::StoreDoubleOwnField {
            field,
            atom: 0,
            owners: Default::default(),
        },
        Kind::LoadShapedProperty { atom: 0 },
        Kind::LoadNamedProperty {
            byte_pc: 0,
            programs: Default::default(),
            receiver: super::ir::NamedPropertyReceiver::Unknown,
            dictionary: false,
            memory: crate::graph::ir::NamedLoadMemory::General,
        },
        Kind::StoreNamedProperty {
            plan: super::ir::NamedStorePlan::GrowingPrograms,
            byte_pc: 0,
            owners: Default::default(),
            receiver: super::ir::NamedPropertyReceiver::Unknown,
            fresh: false,
            proved: false,
        },
        Kind::StoreNamedProperty {
            plan: super::ir::NamedStorePlan::Programs,
            byte_pc: 0,
            owners: Default::default(),
            receiver: crate::graph::ir::NamedPropertyReceiver::Unknown,
            fresh: false,
            proved: false,
        },
        Kind::StoreNamedProperty {
            plan: super::ir::NamedStorePlan::TransitionTagged(0),
            byte_pc: 0,
            owners: Default::default(),
            receiver: crate::graph::ir::NamedPropertyReceiver::Unknown,
            fresh: false,
            proved: false,
        },
        Kind::StoreNamedProperty {
            plan: super::ir::NamedStorePlan::TransitionDouble(0),
            byte_pc: 0,
            owners: Default::default(),
            receiver: crate::graph::ir::NamedPropertyReceiver::Unknown,
            fresh: false,
            proved: false,
        },
        Kind::StoreBodySlot(JitBodySlot {
            type_tag: 0,
            guard: None,
            byte: 8,
        }),
        Kind::LoadPropertyCached {
            pc: 0,
            length: true,
        },
        Kind::StorePropertyCached { pc: 0 },
        Kind::StoreKeyedCached { pc: 0 },
        Kind::LoadKeyedCached { pc: 0 },
        Kind::LoadOwnInt32Element,
        Kind::DenseInt32ReadMode,
        Kind::PrivateArraySlice,
        Kind::CanReuseArraySlice(8),
        Kind::BuiltinMethod(crate::intrinsic_calls::IntrinsicMethodForm::RegExpTest),
        Kind::BuiltinMethod(crate::intrinsic_calls::IntrinsicMethodForm::StringReplace),
        Kind::LoadContextSlot(8),
        Kind::StoreContextSlot(8),
        Kind::LoadTaggedField(8),
        Kind::WriteBarrier,
        Kind::ElementWriteBarrier,
        Kind::LoadContextParent,
        Kind::LoadClosureContext,
        Kind::LoadArrayLength {
            array_proved: false,
        },
        Kind::LoadTypedArrayLength,
        Kind::LoadElementsLength {
            byte: 8,
            width: Default::default(),
        },
        Kind::LoadElementsBase { byte: 8 },
        Kind::LoadElement(JitElementRepr::default()),
        Kind::LoadElementUint32ToFloat64,
        Kind::LoadHoleyNumericElement {
            element: JitElementRepr::Float64,
            holes,
        },
        Kind::StoreElement(JitElementRepr::default()),
        Kind::CopyUint8Step { within: true },
        Kind::ClearTypedStep {
            shift: 1,
            descending: true,
        },
        Kind::ClearTypedStep {
            shift: 2,
            descending: false,
        },
        Kind::Uint8EqualSumStep,
        Kind::CheckPackedAppendEntry,
        Kind::StorePackedAppend,
        Kind::ArrayAppendCodeUnits { indexed: true },
        Kind::CallJs {
            pc: 0,
            plan: crate::call_linkage::CallPlan::Generic,
            construct: true,
            tail: false,
            receiver: false,
            receiver_object: false,
            allocation: Some(plan),
        },
        Kind::CallForward {
            pc: 0,
            plan: crate::call_linkage::CallPlan::Generic,
            bindings: Box::new([]),
            skip: 0,
        },
        Kind::CallApplyArray { pc: 0 },
        Kind::CheckFunctionPrototypeCall(0),
        Kind::CheckGuardedMethod(0),
        Kind::CheckNative(0, DeoptReason::WrongValue),
        Kind::CountInlineCall,
        Kind::CheckArgumentsElided,
        Kind::CheckKeyAtom(otter_vm::jit::JitKeyAtom::Symbol(0)),
        Kind::CheckKeyAtom(otter_vm::jit::JitKeyAtom::String(0)),
        Kind::CheckTaggedBits(0),
        Kind::CheckBoolean,
        Kind::ParseDecimalInt,
        Kind::CheckFloat64Bits(0),
        Kind::CheckStackHeadroom,
        Kind::LoadArgumentCount,
        Kind::LoadActualArgument,
        Kind::SelectArgument { count: 1 },
        Kind::CheckFunction {
            function_id: 1,
            cell: 0,
        },
        Kind::LoadClassConstructor,
        Kind::CheckCellValue(0),
        Kind::LoadCellValue(0),
        Kind::CheckClosureContext(0),
        Kind::CheckContextSlot { watch: 0, slot: 0 },
        Kind::NoteContextWrite(0),
        Kind::CheckNotHole,
        Kind::Instanceof,
        Kind::RegExpCaptureLengthSum,
        Kind::RegExpDeleteLength,
        Kind::ArrayPush(Some(0)),
        Kind::ArrayAppendCodeUnits { indexed: false },
        Kind::ArrayPushMany(0),
        Kind::ArrayPop(0),
        Kind::LoadGuardedMethod {
            byte_pc: 0,
            target: 0,
            receiver_proved: false,
            cell_read: false,
        },
        Kind::LoadReceiverShape,
        Kind::BooleanToInt32,
        Kind::Generic {
            pc: 0,
            registers: Box::new([]),
        },
        Kind::LoadBackedgeFuel,
        Kind::DecrementBackedgeFuel,
        Kind::StoreBackedgeFuel,
        Kind::Jump(BlockId(0)),
        Kind::JumpLoop(BlockId(0)),
        Kind::Branch {
            kind: BranchKind::Int32(condition),
            if_true: BlockId(0),
            if_false: BlockId(1),
        },
        Kind::Return,
        Kind::Deopt(DeoptReason::WrongType),
        Kind::CheckStableShapes(Default::default()),
        Kind::CheckDependencies,
    ];
    for kind in [
        BranchKind::Truthy,
        BranchKind::Float64(condition),
        BranchKind::Float64Truthy,
        BranchKind::BitSet(31),
        BranchKind::TaggedEqual,
        BranchKind::Nullish,
        BranchKind::WordEqual(0),
    ] {
        kinds.push(Kind::Branch {
            kind,
            if_true: BlockId(0),
            if_false: BlockId(1),
        });
    }
    for stub in [
        otter_vm::native_abi::STUB_MATH_ABS_LEAF,
        otter_vm::native_abi::STUB_STRING_CHAR_CODE_AT_LEAF,
        otter_vm::native_abi::STUB_COLLECTION_MAP_SET_MUTATING,
    ] {
        kinds.push(Kind::NativeLeaf(stub.id));
    }
    kinds.push(Kind::NativeAllocLeaf(
        otter_vm::native_abi::STUB_STRING_SLICE_ALLOC.id,
    ));
    for kind in &kinds {
        listed(kind);
    }
    kinds
}

/// Fails to compile once a kind exists that [`every_kind`] does not list.
fn listed(kind: &super::ir::Kind) {
    use super::ir::Kind as K;
    match kind {
        K::ConstTagged(_)
        | K::ConstInt32(_)
        | K::ConstFloat64(_)
        | K::InitialRegister(_)
        | K::LoadThis
        | K::LoadNewTarget
        | K::LoadClosure
        | K::LoadLiteral { .. }
        | K::LoadGlobalBinding(_)
        | K::LoadGlobalThis
        | K::LoadWindow(_)
        | K::Phi
        | K::Select(_)
        | K::AllocationGroup(_)
        | K::AllocationProjection(_)
        | K::NewObject
        | K::NewNullPrototypeObject
        | K::NewArrayEmpty
        | K::NewRegExp(_)
        | K::NewObjectLiteral { .. }
        | K::NewArrayLiteral
        | K::NativeNewContext(_)
        | K::CopyContext
        | K::NewClosure
        | K::NewReceiver(_)
        | K::MaterializeReceiver(_)
        | K::CheckReceiverPlan(_)
        | K::Virtual(_)
        | K::NewArrayWithLength
        | K::NewRestArray(_)
        | K::PrimitiveAdd { .. }
        | K::ArrayCharCodeSpan
        | K::AppendArrayCharCodes
        | K::NumberToString
        | K::NativeAllocLeaf(_)
        | K::BigIntBinary(_)
        | K::PrimitiveCompare(_)
        | K::Int32Add
        | K::Int32Sub
        | K::Int32AddWrapping
        | K::Int32SubWrapping
        | K::Int32WithShift { .. }
        | K::Int32Mul
        | K::Int32MulWrapping
        | K::Int32LoopStep { .. }
        | K::Int32MultiplyAccumulate { .. }
        | K::Int32MulIdentifyZeros
        | K::Int32Div
        | K::Int32Mod
        | K::Int32Negate
        | K::Int32BitAnd
        | K::Int32BitOr
        | K::Int32BitXor
        | K::TaggedInt32Bit { .. }
        | K::Int32BitNot
        | K::Int32ShiftLeft
        | K::Int32ShiftRight
        | K::Int32ShiftRightLogical
        | K::Int32ShiftRightLogicalWrapping
        | K::Uint32ShiftRightToFloat64
        | K::Int32Compare(_)
        | K::Float64Add
        | K::Float64Sub
        | K::Float64Mul
        | K::Float64Div
        | K::Float64Negate
        | K::Float64Mod
        | K::Float64Math(_)
        | K::Float64Compare(_)
        | K::CheckedNumberToInt32
        | K::CheckedTaggedToFloat64
        | K::Int32ToTagged
        | K::Float64ToTagged
        | K::Int32ToFloat64
        | K::TruncateFloat64ToInt32
        | K::CheckedFloat64ToInt32
        | K::CheckedTaggedToIndex
        | K::CheckedFloat64ToIndex
        | K::StrictEqual { .. }
        | K::StringLengthOrSentinel
        | K::StringEqualsLiteral { .. }
        | K::NumberTest(_)
        | K::IsArray
        | K::LooseEqual { .. }
        | K::NullishEqual { .. }
        | K::ToBoolean
        | K::LogicalNot
        | K::TestTypeOf { .. }
        | K::CheckNumber
        | K::CheckString
        | K::CheckNotNullish { .. }
        | K::CheckFieldTypes(_)
        | K::CheckShapes { .. }
        | K::CheckBounds
        | K::CheckLoopTripCount { .. }
        | K::CheckLoopIndexRange { .. }
        | K::LoadOwnInt32Element
        | K::DenseInt32ReadMode
        | K::PrivateArraySlice
        | K::CanReuseArraySlice(_)
        | K::CheckArrayBufferProtector
        | K::CheckArrayIndexProtector
        | K::CheckElements { .. }
        | K::ProbeTypedView(_)
        | K::LoadTypedElementsBase { .. }
        | K::CheckElementPresent
        | K::LoadPresentElement { .. }
        | K::LoadElementOrUndefined
        | K::CheckHoleyElementPresent(_)
        | K::LoadOwnField { .. }
        | K::LoadNumberOwnField { .. }
        | K::LoadArrayExpando(_)
        | K::StringFromCharCode
        | K::StringFromLatin1Packet(_)
        | K::StringUnitOrSentinel
        | K::StringCharCodeAt { .. }
        | K::LoadStringLength
        | K::LoadFunctionBag
        | K::LoadFunctionBagCell(_)
        | K::StoreOwnField { .. }
        | K::StoreDoubleOwnField { .. }
        | K::LoadShapedProperty { .. }
        | K::RegExpCaptureLengthSum
        | K::RegExpDeleteLength
        | K::LoadNamedProperty { .. }
        | K::StoreNamedProperty { .. }
        | K::StoreBodySlot(_)
        | K::LoadPropertyCached { .. }
        | K::StorePropertyCached { .. }
        | K::StoreKeyedCached { .. }
        | K::LoadKeyedCached { .. }
        | K::BuiltinMethod(_)
        | K::LoadTaggedField(_)
        | K::LoadContextSlot(_)
        | K::StoreContextSlot(_)
        | K::WriteBarrier
        | K::ElementWriteBarrier
        | K::LoadContextParent
        | K::LoadClosureContext
        | K::LoadArrayLength { .. }
        | K::LoadTypedArrayLength
        | K::LoadElementsLength { .. }
        | K::LoadElementsBase { .. }
        | K::LoadElement(_)
        | K::LoadElementUint32ToFloat64
        | K::LoadHoleyNumericElement { .. }
        | K::StoreElement(_)
        | K::CopyUint8Step { .. }
        | K::ClearTypedStep { .. }
        | K::Uint8EqualSumStep
        | K::CheckPackedAppendEntry
        | K::StorePackedAppend
        | K::NativeLeaf(_)
        | K::ParseDecimalInt
        | K::CallJs { .. }
        | K::CallForward { .. }
        | K::CallApplyArray { .. }
        | K::CheckFunctionPrototypeCall(_)
        | K::CheckGuardedMethod(_)
        | K::CheckNative(..)
        | K::CountInlineCall
        | K::CheckArgumentsElided
        | K::CheckKeyAtom(_)
        | K::CheckTaggedBits(_)
        | K::CheckBoolean
        | K::CheckFloat64Bits(_)
        | K::CheckStackHeadroom
        | K::LoadArgumentCount
        | K::LoadActualArgument
        | K::SelectArgument { .. }
        | K::CheckFunction { .. }
        | K::LoadClassConstructor
        | K::CheckCellValue(_)
        | K::LoadCellValue(_)
        | K::CheckClosureContext(_)
        | K::CheckContextSlot { .. }
        | K::NoteContextWrite(_)
        | K::CheckNotHole
        | K::Instanceof
        | K::ArrayPush(_)
        | K::ArrayAppendCodeUnits { .. }
        | K::ArrayPushMany(_)
        | K::ArrayPop(_)
        | K::LoadGuardedMethod { .. }
        | K::LoadReceiverShape
        | K::BooleanToInt32
        | K::Generic { .. }
        | K::LoadBackedgeFuel
        | K::DecrementBackedgeFuel
        | K::StoreBackedgeFuel
        | K::Jump(_)
        | K::JumpLoop(_)
        | K::Branch { .. }
        | K::Return
        | K::Deopt(_)
        | K::CheckStableShapes(_)
        | K::TypeOfCode
        | K::TypeOfName
        | K::CheckArrayIteration(_)
        | K::CheckDependencies => {}
    }
}

#[test]
fn slow_path_stubs_bound_what_a_node_may_do() {
    use otter_vm::native_abi::{RUNTIME_STUB_DESCRIPTORS, RuntimeStubEffects as E};
    for kind in every_kind() {
        let properties = kind.properties();
        let stubs = kind.slow_path_stubs();
        for stub in stubs {
            assert_eq!(
                RUNTIME_STUB_DESCRIPTORS.get(stub.id as usize - 1),
                Some(stub),
                "{kind:?} names a declared stub"
            );
        }
        let any = |mask: u16| stubs.iter().any(|stub| stub.effects.bits() & mask != 0);
        let reenters = any(E::MAY_REENTER_JS);
        use super::effects::{AbstractHeap as H, clobberize};
        let memory = clobberize(&kind);
        if properties.runs_js || reenters {
            assert!(
                memory.reads.contains(&H::World) && memory.writes.contains(&H::World),
                "{kind:?} can reenter JS with incomplete memory effects"
            );
        }
        if properties.may_collect || any(E::MAY_ALLOCATE | E::MAY_TRIGGER_GC) {
            assert!(
                memory.writes.iter().any(|heap| heap.contains(H::Movement)),
                "{kind:?} may leave a stale address live across a collection"
            );
        }
        if !properties.call {
            // Only a call or a JavaScript-running node reenters, and only a
            // call or a collecting node allocates.
            assert!(!reenters || properties.runs_js, "{kind:?} reenters JS");
            assert!(
                !any(E::MAY_ALLOCATE | E::MAY_TRIGGER_GC) || properties.may_collect,
                "{kind:?} allocates"
            );
            assert!(
                !properties.runs_js || properties.may_collect,
                "{kind:?} runs JS without collecting"
            );
        }
        assert!(
            !properties.runs_js || properties.call || reenters,
            "{kind:?} runs JS through no reentrant stub"
        );
    }
}
