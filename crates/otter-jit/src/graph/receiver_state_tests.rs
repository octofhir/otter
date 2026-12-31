//! Receiver graph snapshots and conservative escape boundaries.
//!
//! # Contents
//! - Exercises shared inline aliases, nested arrays, forwarded loads and cycles.
//!
//! # Invariants
//! - No placed consumer or recovery operand can read a value-less receiver check.
//! - Recovery preserves identity even when a child has no live register.
//!
//! # See also
//! - [super::escape] and [super::receiver_state].

use super::ir::{BlockId, FrameState, Graph, InlineCaller, Kind, NodeId, Repr};
use super::receiver_admission::Cause;
use otter_vm::jit::{JitCompileSnapshot, JitReceiverAllocationPlan};
use otter_vm::object::FieldLocation;

#[derive(Default)]
struct Case {
    graph: Graph,
}

impl Case {
    fn emit(&mut self, kind: Kind, inputs: &[NodeId], repr: Repr) -> NodeId {
        if self.graph.blocks.is_empty() {
            self.graph.new_block();
        }
        let id = self.graph.add_node(kind, inputs, repr);
        self.graph.node_mut(id).block = Some(BlockId(0));
        self.graph.block_mut(BlockId(0)).body.push(id);
        id
    }

    fn object(&mut self) -> NodeId {
        let constructor = self
            .graph
            .constant(Kind::ConstTagged(crate::entry::VALUE_UNDEFINED));
        self.emit(
            Kind::NewReceiver(JitReceiverAllocationPlan {
                new_target_function_id: 1,
                new_target_is_class: false,
                family_id: 1,
                family_cell: 8,
                receiver_shape: 128,
                initial_field_count: 1,
                inline_capacity: 1,
                prototype_validity: None,
                prototype_root: 16,
            }),
            &[constructor],
            Repr::Tagged,
        )
    }

    fn store(&mut self, base: NodeId, value: NodeId) {
        self.emit(
            Kind::StoreOwnField {
                field: FieldLocation::inline(0),
                atom: 1,
                owners: Box::default(),
            },
            &[base, value],
            Repr::None,
        );
    }

    fn load(&mut self, base: NodeId) -> NodeId {
        self.emit(
            Kind::LoadOwnField {
                field: FieldLocation::inline(0),
                atom: 1,
            },
            &[base],
            Repr::Tagged,
        )
    }

    fn check(&mut self, values: &[NodeId]) -> NodeId {
        let state = self.graph.add_frame_state(FrameState {
            pc: 3,
            byte_pc: 12,
            function_id: 1,
            register_count: values.len() as u16,
            registers: values
                .iter()
                .enumerate()
                .map(|(i, &value)| (i as u16, value))
                .collect(),
            caller: None,
        });
        let node = self.emit(Kind::CheckDependencies, &[], Repr::None);
        self.graph.node_mut(node).eager = Some(state);
        node
    }

    fn conditional_return(
        &mut self,
        receiver: NodeId,
        direct: bool,
        allowed: bool,
    ) -> (BlockId, NodeId, JitCompileSnapshot) {
        use super::ir::BranchKind;
        use otter_bytecode::{Op, Operand};
        use otter_vm::jit::JitTestInstruction;
        let condition = self.emit(Kind::InitialRegister(0), &[], Repr::Tagged);
        let graph = &mut self.graph;
        let entry = BlockId(0);
        let yes = graph.new_block();
        let no = graph.new_block();
        let branch = graph.add_node(
            Kind::Branch {
                kind: BranchKind::Truthy,
                if_true: yes,
                if_false: no,
            },
            &[condition],
            Repr::None,
        );
        graph.node_mut(branch).block = Some(entry);
        graph.block_mut(entry).control = Some(branch);
        for (block, value) in [(yes, receiver), (no, condition)] {
            graph.block_mut(block).predecessors.push(entry);
            let ret = graph.add_node(Kind::Return, &[value], Repr::None);
            graph.node_mut(ret).block = Some(block);
            graph.node_mut(ret).pc = 1;
            graph.block_mut(block).control = Some(ret);
        }
        let ret = graph.block(yes).control.unwrap();
        let mut view = JitCompileSnapshot::without_feedback(
            1,
            1,
            2,
            vec![
                JitTestInstruction::new(
                    Op::LoadInt32,
                    0,
                    0,
                    vec![Operand::Register(1), Operand::Imm32(0)],
                ),
                if direct {
                    JitTestInstruction::new(Op::Return, 1, 10, vec![Operand::Register(1)])
                } else {
                    JitTestInstruction::new(Op::ReturnUndefined, 1, 10, vec![])
                },
            ],
        );
        view.literal_allocations.group_allowed = allowed;
        super::escape::eliminate_allocations(graph, &[entry, yes, no], &[], &view, &[], true);
        assert!(graph.block(no).body.is_empty());
        (yes, ret, view)
    }

    fn finish(mut self) -> Graph {
        let view = JitCompileSnapshot::without_feedback(1, 0, 0, vec![]);
        super::escape::eliminate_allocations(&mut self.graph, &[BlockId(0)], &[], &view, &[], true);
        self.graph
    }
}

#[test]
fn shared_and_distinct_children_are_closed_over_before_the_parent() {
    let mut case = Case::default();
    let a = case.object();
    let b = case.object();
    let outer = case.object();
    case.store(outer, a);
    let array = case.graph.add_node(
        Kind::Virtual(otter_vm::deopt::VirtualObjectKind::FixedArray),
        &[outer, outer, b],
        Repr::Tagged,
    );
    let first = case.check(&[array]);
    let alias = case.load(outer);
    let field = case.load(alias);
    let second = case.check(&[outer, field]);
    let parent = case.graph.node(second).eager.unwrap();
    let child = case.graph.add_frame_state(FrameState {
        pc: 0,
        byte_pc: 0,
        function_id: 2,
        register_count: 1,
        registers: vec![(0, b)],
        caller: Some(InlineCaller {
            state: parent,
            return_register: 0,
            this: alias,
            closure: field,
            new_target: field,
            arguments: Some(smallvec::smallvec![alias, b]),
        }),
    });
    case.graph.node_mut(second).eager = Some(child);
    let graph = case.finish();
    assert!(
        graph
            .receiver_decisions
            .iter()
            .all(|d| d.cause == Cause::Virtualized)
    );
    let first = graph.node(first).eager.unwrap();
    let recovered = graph.frame_state(first).registers[0].1;
    let array = graph.node(recovered);
    assert_eq!(
        array.kind,
        Kind::Virtual(otter_vm::deopt::VirtualObjectKind::FixedArray)
    );
    assert_eq!(array.inputs[0], array.inputs[1]);
    let nested = graph.node(array.inputs[0]).inputs[0];
    assert_ne!(nested, array.inputs[2]);
    assert_eq!(
        graph.node(nested).kind,
        Kind::Virtual(otter_vm::deopt::VirtualObjectKind::Shaped { shape: 128 })
    );
    assert_eq!(
        graph.node(nested).inputs,
        graph.node(array.inputs[2]).inputs
    );
    let inner = graph.frame_state(graph.node(second).eager.unwrap());
    let caller = inner.caller.as_ref().unwrap();
    let parent = graph.frame_state(caller.state);
    let shape = graph.node(parent.registers[0].1);
    assert_eq!(caller.this, shape.inputs[0]);
    assert_eq!(caller.arguments.as_ref().unwrap()[0], caller.this);
    assert_eq!(caller.arguments.as_ref().unwrap()[1], inner.registers[0].1);
    assert!(!graph.block(BlockId(0)).body.contains(&field));
    let values = graph.all_state_values();
    assert!(values.materializes(first));
    assert_eq!(values.of(first).len(), 2);
    assert!(
        values
            .of(first)
            .iter()
            .all(|&id| graph.node(id).repr == Repr::Tagged)
    );
}

#[test]
fn a_forwarded_identity_return_keeps_only_the_child_physical() {
    let mut case = Case::default();
    let child = case.object();
    let outer = case.object();
    case.store(outer, child);
    let read = case.load(outer);
    let ret = case.graph.add_node(Kind::Return, &[read], Repr::None);
    case.graph.node_mut(ret).block = Some(BlockId(0));
    case.graph.block_mut(BlockId(0)).control = Some(ret);
    let graph = case.finish();
    assert!(matches!(graph.node(outer).kind, Kind::CheckReceiverPlan(_)));
    assert!(matches!(graph.node(child).kind, Kind::NewReceiver(_)));
    assert_eq!(graph.node(ret).inputs.as_slice(), [child]);
    assert_eq!(graph.receiver_decisions[0].cause, Cause::IdentityUse(ret));
}

#[test]
fn cycles_remain_physical_without_blocking_independent_objects() {
    let mut case = Case::default();
    let a = case.object();
    let b = case.object();
    let free = case.object();
    case.store(a, b);
    case.store(b, a);
    let at = case.check(&[a, free]);
    let graph = case.finish();
    assert!(matches!(graph.node(a).kind, Kind::NewReceiver(_)));
    assert!(matches!(graph.node(b).kind, Kind::NewReceiver(_)));
    assert!(matches!(graph.node(free).kind, Kind::CheckReceiverPlan(_)));
    let recovered = graph.frame_state(graph.node(at).eager.unwrap());
    assert_eq!(recovered.registers[0].1, a);
    assert_ne!(recovered.registers[1].1, free);
}

#[test]
fn depth_budget_leaves_the_original_graph_and_state_intact() {
    let mut case = Case::default();
    let mut chain = case.object();
    for _ in 0..70 {
        let outer = case.object();
        case.store(outer, chain);
        chain = outer;
    }
    let at = case.check(&[chain]);
    let state = case.graph.node(at).eager;
    let count = case.graph.nodes.len();
    let graph = case.finish();
    assert_eq!(graph.node(at).eager, state);
    assert_eq!(graph.nodes.len(), count);
    assert!(
        graph
            .receiver_decisions
            .iter()
            .all(|d| d.cause == Cause::SnapshotBudget(at))
    );
}

/// The child identities vary while the parent's shape stays fixed. Only
/// physical child references can become machine phi inputs.
#[test]
fn a_field_phi_does_not_merge_distinct_virtual_identities() {
    let mut case = Case::default();
    let left = case.object();
    let right = case.object();
    let parent = case.object();
    let entry = BlockId(0);
    let yes = case.graph.new_block();
    let no = case.graph.new_block();
    let join = case.graph.new_block();
    case.graph.block_mut(join).predecessors = vec![yes, no];
    for (block, child) in [(yes, left), (no, right)] {
        case.graph.block_mut(block).predecessors = vec![entry];
        case.store(parent, child);
        let store = case.graph.block_mut(entry).body.pop().unwrap();
        case.graph.node_mut(store).block = Some(block);
        case.graph.block_mut(block).body.push(store);
    }
    let check = case.check(&[parent]);
    case.graph.block_mut(entry).body.pop();
    case.graph.node_mut(check).block = Some(join);
    case.graph.block_mut(join).body.push(check);
    let graph = &mut case.graph;
    let view = JitCompileSnapshot::without_feedback(1, 0, 0, vec![]);
    super::escape::eliminate_allocations(graph, &[entry, yes, no, join], &[], &view, &[], true);
    let &[phi] = graph.block(join).phis.as_slice() else {
        panic!("expected one field phi")
    };
    assert_eq!(graph.node(phi).inputs.as_slice(), [left, right]);
    for child in [left, right] {
        assert!(matches!(graph.node(child).kind, Kind::NewReceiver(_)));
    }
    let state = graph.frame_state(graph.node(check).eager.unwrap());
    let recipe = graph.node(state.registers[0].1);
    assert_eq!(
        recipe.kind,
        Kind::Virtual(otter_vm::deopt::VirtualObjectKind::Shaped { shape: 128 })
    );
    assert_eq!(recipe.inputs.as_slice(), [phi]);
}

#[test]
fn a_typed_reload_of_a_reboxed_forwarded_value_is_canonical() {
    let mut case = Case::default();
    let receiver = case.object();
    let value = case.graph.constant(Kind::ConstInt32(7));
    let tagged = case.emit(Kind::Int32ToTagged, &[value], Repr::Tagged);
    case.store(receiver, tagged);
    let typed_read = |case: &mut Case| {
        case.emit(
            Kind::LoadOwnField {
                field: FieldLocation::inline(0),
                atom: 1,
            },
            &[receiver],
            Repr::Int32,
        )
    };
    let read = typed_read(&mut case);
    let boxed = case.emit(Kind::Int32ToTagged, &[read], Repr::Tagged);
    case.store(receiver, boxed);
    let read_again = typed_read(&mut case);
    let at = case.check(&[read_again]);
    let graph = case.finish();
    let state = graph.frame_state(graph.node(at).eager.unwrap());
    assert_eq!(state.registers[0].1, value);
}

#[test]
fn deep_shared_recovery_uses_the_same_operand_order_across_inline_frames() {
    use super::frame::{SlotLayout, deopt_frames};
    use super::regalloc::Location;
    use otter_vm::deopt::{
        DeoptLocation, DeoptRepr, DeoptSlot, VirtualObjectId, VirtualObjectKind,
    };

    let mut graph = Graph::default();
    let left = graph.constant(Kind::ConstInt32(11));
    let right = graph.constant(Kind::ConstInt32(22));
    let mut root = left;
    const DEPTH: u32 = 4096;
    for _ in 0..DEPTH {
        root = graph.add_node(
            Kind::Virtual(VirtualObjectKind::FixedArray),
            &[root, root],
            Repr::Tagged,
        );
    }
    let outer = graph.add_frame_state(FrameState {
        pc: 0,
        byte_pc: 0,
        function_id: 1,
        register_count: 2,
        registers: vec![(0, root)],
        caller: None,
    });
    let inner = graph.add_frame_state(FrameState {
        pc: 0,
        byte_pc: 0,
        function_id: 2,
        register_count: 1,
        registers: vec![(0, root)],
        caller: Some(InlineCaller {
            state: outer,
            return_register: 1,
            this: root,
            closure: right,
            new_target: left,
            arguments: Some(smallvec::smallvec![right, root]),
        }),
    });
    // Both leaf occurrences of the first array are physical. Repeated
    // array references consume no further locations, including in callers.
    let values = graph.all_state_values();
    assert_eq!(values.of(inner), [left, left, right, left, right]);
    let locations = values
        .of(inner)
        .iter()
        .copied()
        .map(Location::Constant)
        .collect::<Vec<_>>();
    let layout = SlotLayout {
        spill_tagged: 0,
        tagged: 1,
        untagged: 0,
    };
    let (frames, recipes) = deopt_frames(&graph, layout, inner, &locations);
    assert_eq!(recipes.len(), DEPTH as usize);
    let literal = |bits| DeoptSlot::physical(DeoptLocation::Literal(bits), DeoptRepr::Int32);
    let mut expected = literal(11);
    for (index, object) in recipes.iter().enumerate() {
        assert_eq!(object.id, VirtualObjectId(index as u32));
        assert_eq!(object.fields.as_ref(), [expected; 2]);
        expected = DeoptSlot::virtual_object(object.id);
    }
    for frame in &frames {
        assert_eq!(frame.slots.as_ref(), [(0, expected)]);
    }
    let entry = frames[1].entry.as_ref().unwrap();
    assert_eq!(entry.this, expected);
    assert_eq!(entry.closure, literal(22));
    assert_eq!(entry.new_target, literal(11));
    assert_eq!(
        frames[1].arguments.as_deref().unwrap(),
        [literal(22), expected]
    );
}

#[test]
fn return_materialization_uses_the_exit_fields_and_never_resumes_a_synthetic_return() {
    use otter_vm::deopt::VirtualObjectKind;
    for direct in [false, true] {
        let mut case = Case::default();
        let receiver = case.object();
        let x = case.graph.constant(Kind::ConstFloat64((-0.0f64).to_bits()));
        case.emit(
            Kind::StoreDoubleOwnField {
                field: FieldLocation::inline(0),
                atom: 1,
                owners: Box::default(),
            },
            &[receiver, x],
            Repr::None,
        );
        let (yes, ret, view) = case.conditional_return(receiver, direct, false);
        let graph = &case.graph;
        if !direct {
            assert!(matches!(graph.node(receiver).kind, Kind::NewReceiver(_)));
            assert_eq!(graph.receiver_decisions[0].cause, Cause::ReturnUse(ret));
            assert!(graph.block(yes).body.is_empty());
            continue;
        }
        assert!(matches!(
            graph.node(receiver).kind,
            Kind::CheckReceiverPlan(_)
        ));
        assert_eq!(
            graph.receiver_decisions[0].cause,
            Cause::MaterializedAtReturn(ret)
        );
        let &[boxed, materialized] = graph.block(yes).body.as_slice() else {
            panic!("expected boxing followed by one allocation");
        };
        assert_eq!(graph.node(boxed).kind, Kind::Float64ToTagged);
        assert_eq!(graph.node(boxed).inputs.as_slice(), [x]);
        let allocation = graph.node(materialized);
        assert!(matches!(allocation.kind, Kind::MaterializeReceiver(_)));
        assert_eq!(graph.node(ret).inputs.as_slice(), [materialized]);
        let state = graph.frame_state(allocation.eager.unwrap());
        assert_eq!((state.pc, state.byte_pc), (1, view.instructions[1].byte_pc));
        let &[(1, recipe)] = state.registers.as_slice() else {
            panic!("exact return register")
        };
        assert_eq!(
            graph.node(recipe).kind,
            Kind::Virtual(VirtualObjectKind::Shaped { shape: 128 })
        );
        assert_eq!(graph.node(recipe).inputs, allocation.inputs);
    }
}

#[test]
fn return_groups_commit_all_members_or_keep_every_original_allocation() {
    use super::receiver_group::MAX_MEMBERS;
    for (count, allowed, admitted) in [
        (1, false, true),
        (2, false, false),
        (2, true, true),
        (MAX_MEMBERS, true, true),
        (MAX_MEMBERS + 1, true, false),
    ] {
        let mut case = Case::default();
        let mut chain = vec![case.object()];
        while chain.len() < count {
            let parent = case.object();
            case.store(parent, *chain.last().unwrap());
            chain.push(parent);
        }
        let root = *chain.last().unwrap();
        let (yes, ret, view) = case.conditional_return(root, true, allowed);
        let graph = &case.graph;
        if !admitted {
            assert!(graph.receiver_groups.is_empty());
            assert!(graph.block(yes).body.is_empty());
            assert_eq!(graph.node(ret).inputs.as_slice(), [root]);
            assert!(
                graph
                    .receiver_decisions
                    .iter()
                    .any(|d| d.cause == Cause::ReturnGroupLimit(ret))
            );
            for id in chain {
                assert!(matches!(graph.node(id).kind, Kind::NewReceiver(_)));
            }
            continue;
        }
        for id in chain {
            assert!(matches!(graph.node(id).kind, Kind::CheckReceiverPlan(_)));
        }
        let &[allocation] = graph.block(yes).body.as_slice() else {
            panic!("expected one reservation for {count} identities");
        };
        let node = graph.node(allocation);
        assert_eq!(node.kind, Kind::MaterializeReceiver(0));
        assert_eq!(graph.receiver_groups.len(), 1);
        let group = &graph.receiver_groups[0];
        let stride = view.field_layout.cell_bytes(1) as u32;
        assert_eq!(group.bytes, count as u32 * stride);
        assert_eq!(group.members.len(), count);
        for (i, member) in group.members.iter().enumerate() {
            assert_eq!(member.byte, i as u32 * stride);
        }
        let state = graph.frame_state(node.eager.unwrap());
        let recipe = state.registers[0].1;
        assert!(group.matches_recipe(graph, recipe, &node.inputs));
        assert!(!group.matches_recipe(graph, root, &node.inputs));
    }
}
