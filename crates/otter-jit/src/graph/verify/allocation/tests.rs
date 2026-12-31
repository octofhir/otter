//! Deliberate physical assignment faults under both machine contracts.
//!
//! # Contents
//! - Missing relocation of recovery-only and string inputs, stale raw bases.
//! - Loop-carried parallel assignments, spill substitutions and dead slots.
//! - Temporary conflicts and rematerialized constants across a full call.
//!
//! # Invariants
//! - Every mutation starts from a verified allocation of the same graph.

use super::*;
use crate::graph::ir::{BranchKind, FrameState};
use crate::graph::{regalloc, registers};

#[test]
fn an_uninitialized_typed_slot_cannot_supply_a_return_on_either_target() {
    for contract in [registers::AARCH64, registers::X86_64] {
        let (_, built) = super::super::tests::join();
        let graph = &built.graph;
        let mut allocation = regalloc::allocate(graph, &built.layout, contract);
        check(graph, &built.layout, &allocation, contract).unwrap();
        let id = graph.block(built.layout[2]).control.unwrap();
        let spare = Location::TaggedSlot(allocation.tagged_slots);
        allocation.tagged_slots += 1;
        allocation.nodes[id.0 as usize].inputs[0] = spare;
        let fault = check(graph, &built.layout, &allocation, contract).unwrap_err();
        assert_eq!(fault.node, id);
        assert_eq!(fault.location, Some(spare));
        assert_eq!(fault.found, None);
    }
}

fn place(g: &mut Graph, block: BlockId, kind: Kind, inputs: &[NodeId], repr: Repr) -> NodeId {
    let id = g.add_node(kind, inputs, repr);
    g.node_mut(id).block = Some(block);
    g.block_mut(block).body.push(id);
    id
}

fn terminate(g: &mut Graph, block: BlockId, kind: Kind, inputs: &[NodeId]) -> NodeId {
    let id = g.add_node(kind, inputs, Repr::None);
    g.node_mut(id).block = Some(block);
    g.block_mut(block).control = Some(id);
    id
}

#[test]
fn a_backedge_must_exchange_both_phi_locations_in_parallel() {
    let mut g = Graph::default();
    let layout = std::array::from_fn(|_| g.new_block());
    let [entry, header, latch, done] = layout;
    let left = place(&mut g, entry, Kind::InitialRegister(0), &[], Repr::Tagged);
    let right = place(&mut g, entry, Kind::InitialRegister(1), &[], Repr::Tagged);
    terminate(&mut g, entry, Kind::Jump(header), &[]);
    g.block_mut(header).is_loop = true;
    g.block_mut(header).predecessors = vec![entry, latch];
    let x = g.add_node(Kind::Phi, &[left], Repr::Tagged);
    let y = g.add_node(Kind::Phi, &[right, x], Repr::Tagged);
    g.node_mut(x).inputs.push(y);
    for id in [x, y] {
        g.node_mut(id).block = Some(header);
        g.block_mut(header).phis.push(id);
    }
    terminate(
        &mut g,
        header,
        Kind::Branch {
            kind: BranchKind::Truthy,
            if_true: latch,
            if_false: done,
        },
        &[x],
    );
    g.block_mut(latch).predecessors.push(header);
    terminate(&mut g, latch, Kind::JumpLoop(header), &[]);
    g.block_mut(done).predecessors.push(header);
    terminate(&mut g, done, Kind::Return, &[y]);
    for contract in [registers::AARCH64, registers::X86_64] {
        let mut a = regalloc::allocate(&g, &layout, contract);
        check(&g, &layout, &a, contract).unwrap();
        let edge = a.edges.get_mut(&(latch, header)).unwrap();
        assert_eq!(edge.phi_inputs.len(), 2);
        edge.phi_inputs.pop();
        let fault = check(&g, &layout, &a, contract).unwrap_err();
        assert_eq!(fault.block, latch);
        assert_eq!(fault.reason, "wrong operand");
    }
}

#[test]
fn a_call_cannot_substitute_one_live_spill_for_another() {
    let mut g = Graph::default();
    let block = g.new_block();
    let [x, y] = [0, 1].map(|r| place(&mut g, block, Kind::InitialRegister(r), &[], Repr::Tagged));
    let literal = g.constant(Kind::ConstTagged(0));
    let call = place(
        &mut g,
        block,
        Kind::Generic {
            pc: 0,
            registers: Box::new([]),
        },
        &[],
        Repr::None,
    );
    let [early, late] = [0, 1].map(|pc| {
        g.add_frame_state(FrameState {
            pc,
            byte_pc: pc,
            function_id: 10,
            register_count: 3,
            registers: vec![(0, x), (1, y), (2, literal)],
            caller: None,
        })
    });
    g.node_mut(call).eager = Some(early);
    g.node_mut(call).lazy = Some(late);
    terminate(&mut g, block, Kind::Return, &[x]);
    for contract in [registers::AARCH64, registers::X86_64] {
        let mut a = regalloc::allocate(&g, &[block], contract);
        check(&g, &[block], &a, contract).unwrap();
        assert_eq!(a.lazy_locations(call)[2], Location::Constant(literal));
        let (from, to) = (a.spill[&y], a.spill[&x]);
        assert_ne!(from, to);
        // y is read only by the caller's recovery metadata. Simulate a
        // suspension that publishes x alone and then requests the exit.
        let states = g.all_state_values();
        let machine = Machine {
            graph: &g,
            states: &states,
            allocation: &a,
            contract,
            block,
            node: call,
        };
        let Location::TaggedSlot(slot) = to else {
            panic!("tagged home")
        };
        let mut facts = Facts::from_iter([(from, y), (to, x)]);
        machine.relocate(&mut facts, &[slot]).unwrap();
        for (state, locations) in [
            (early, a.eager_locations(call)),
            (late, a.lazy_locations(call)),
        ] {
            let fault = machine.exit(&facts, state, &[], locations).unwrap_err();
            assert_eq!(
                (fault.location, fault.wanted, fault.found),
                (Some(from), Some(y), None)
            );
        }

        a.nodes[call.0 as usize].moves.push(Move { from, to });
        let fault = check(&g, &[block], &a, contract).unwrap_err();
        assert_eq!(
            (fault.node, fault.location, fault.reason),
            (call, Some(to), "noncanonical root")
        );
    }
}

#[test]
fn an_input_may_not_double_as_scratch() {
    for contract in [registers::AARCH64, registers::X86_64] {
        let (_, built) = super::super::tests::join();
        let g = &built.graph;
        let mut a = regalloc::allocate(g, &built.layout, contract);
        check(g, &built.layout, &a, contract).unwrap();
        let ret = g.block(built.layout[2]).control.unwrap();
        let Location::Gp(input) = a.node(ret).inputs[0] else {
            panic!("register return")
        };
        a.nodes[ret.0 as usize].gp_temps.push(input);
        let fault = check(g, &built.layout, &a, contract).unwrap_err();
        assert_eq!(fault.reason, "conflicting temporary");
        assert_eq!(fault.location, Some(Location::Gp(input)));
    }
}

#[test]
fn string_slow_input_needs_a_rewritten_root_even_when_dead_on_return() {
    use crate::graph::ir::StringIndexGuard;
    let mut g = Graph::default();
    let block = g.new_block();
    let string = place(&mut g, block, Kind::InitialRegister(0), &[], Repr::Tagged);
    let index = place(&mut g, block, Kind::InitialRegister(1), &[], Repr::Int32);
    let read = place(
        &mut g,
        block,
        Kind::StringCharCodeAt {
            code_point: false,
            guard: StringIndexGuard::TypeAndBounds,
        },
        &[string, index],
        Repr::Int32,
    );
    let boxed = place(&mut g, block, Kind::Int32ToTagged, &[read], Repr::Tagged);
    terminate(&mut g, block, Kind::Return, &[boxed]);
    let states = g.all_state_values();
    for contract in [registers::AARCH64, registers::X86_64] {
        let a = regalloc::allocate(&g, &[block], contract);
        check(&g, &[block], &a, contract).unwrap();
        let machine = Machine {
            graph: &g,
            states: &states,
            allocation: &a,
            contract,
            block,
            node: read,
        };
        let mut before = Facts::default();
        let operands = &a.node(read).inputs;
        for (&value, &reg) in [string, index].iter().zip(operands) {
            machine.write(&mut before, reg, value).unwrap();
        }
        let bad = machine
            .relocate(&mut before.clone(), &[a.tagged_slots])
            .unwrap_err();
        assert_eq!(bad.reason, "invalid tagged root");
        let missing = machine.relocate(&mut before.clone(), &[]).unwrap_err();
        assert_eq!(missing.wanted, Some(string));
        let mut restored = before.clone();
        machine.collect(&mut restored).unwrap();
        assert_eq!(restored, before);
    }
}

#[test]
fn raw_bases_and_unknown_interior_pointers_expire_even_through_cyclic_phis() {
    let mut g = Graph::default();
    let block = g.new_block();
    let address = place(
        &mut g,
        block,
        Kind::LoadElementsBase { byte: 0 },
        &[],
        Repr::Word,
    );
    let unknown = place(&mut g, block, Kind::InitialRegister(0), &[], Repr::Word);
    let scalar = place(&mut g, block, Kind::LoadBackedgeFuel, &[], Repr::Word);
    let typed = place(
        &mut g,
        block,
        Kind::LoadTypedElementsBase {
            byte: 8,
            view_length: true,
        },
        &[],
        Repr::Word,
    );
    let count = place(
        &mut g,
        block,
        Kind::ProbeTypedView(crate::graph::ir::TypedViewLayout {
            map: 1,
            cached_base: 8,
            length: 16,
        }),
        &[],
        Repr::Word,
    );
    let phi = g.add_node(Kind::Phi, &[address], Repr::Word);
    g.node_mut(phi).inputs.push(phi);
    let call = place(
        &mut g,
        block,
        Kind::Generic {
            pc: 0,
            registers: Box::new([]),
        },
        &[],
        Repr::None,
    );
    let mut a = Allocation::default();
    a.nodes.resize_with(g.nodes.len(), Default::default);
    let states = g.all_state_values();
    let machine = Machine {
        graph: &g,
        states: &states,
        allocation: &a,
        contract: registers::AARCH64,
        block,
        node: call,
    };
    let mut facts = Facts::from_iter(
        [address, unknown, phi, scalar, typed, count]
            .into_iter()
            .enumerate()
            .map(|(slot, id)| (Location::UntaggedSlot(slot as u32), id)),
    );
    machine.relocate(&mut facts, &[]).unwrap();
    assert_eq!(
        facts,
        Facts::from_iter([
            (Location::UntaggedSlot(3), scalar),
            (Location::UntaggedSlot(5), count)
        ])
    );
}
