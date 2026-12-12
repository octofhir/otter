//! Fixed-view clearing, loop-carried state and rejection tests.
//!
//! # Contents
//! - Scalar entry proofs and post-store poll snapshots in either direction.
//!
//! # Invariants
//! - Only the completed iteration count may change after a wide store.
//!
//! # See also
//! - [`super::specialize`] for the matching criteria.

use super::*;
use crate::graph::ir::{FrameState, NodeId};
use otter_vm::jit::{JitElementReceiver, JitGuardWidth};

fn place(g: &mut Graph, block: BlockId, kind: Kind, inputs: &[NodeId], repr: Repr) -> NodeId {
    let id = g.add_node(kind, inputs, repr);
    g.node_mut(id).block = Some(block);
    match g.node(id).kind {
        Kind::Phi => g.block_mut(block).phis.push(id),
        Kind::Branch { .. } | Kind::JumpLoop(_) => g.block_mut(block).control = Some(id),
        _ => g.block_mut(block).body.push(id),
    }
    id
}

#[test]
fn only_a_proved_view_with_a_single_zero_store_advances_the_poll() {
    for descending in [true, false] {
        let mut g = Graph::default();
        let [entry, header, body, exit] = std::array::from_fn(|_| g.new_block());
        g.block_mut(header).is_loop = true;
        g.block_mut(header).predecessors = vec![entry, body];
        g.block_mut(body).predecessors = vec![header];
        let view = place(&mut g, entry, Kind::InitialRegister(0), &[], Repr::Tagged);
        let base = place(
            &mut g,
            entry,
            Kind::CheckElements {
                receiver: JitElementReceiver::Map(1),
                guards: [None; 2],
                holes: None,
                cached_base: Some(72),
            },
            &[view],
            Repr::Word,
        );
        let length = place(
            &mut g,
            entry,
            Kind::LoadElementsLength {
                byte: 32,
                width: JitGuardWidth::Word64,
            },
            &[view],
            Repr::Word,
        );
        let initial = place(&mut g, entry, Kind::LoadBackedgeFuel, &[], Repr::Word);
        let zero = g.constant(Kind::ConstInt32(0));
        let one = g.constant(Kind::ConstInt32(1));
        let end = g.constant(Kind::ConstInt32(1051));
        let phi = place(
            &mut g,
            header,
            Kind::Phi,
            &[if descending { end } else { zero }, zero],
            Repr::Int32,
        );
        let fuel = place(&mut g, header, Kind::Phi, &[initial, initial], Repr::Word);
        let (index, limit, condition) = if descending {
            (
                place(&mut g, header, Kind::Int32Sub, &[phi, one], Repr::Int32),
                zero,
                Condition::GreaterEqual,
            )
        } else {
            (phi, end, Condition::Less)
        };
        place(
            &mut g,
            header,
            Kind::Branch {
                kind: BranchKind::Int32(condition),
                if_true: body,
                if_false: exit,
            },
            &[index, limit],
            Repr::None,
        );
        let check = place(
            &mut g,
            body,
            Kind::CheckBounds,
            &[index, length],
            Repr::None,
        );
        let write = place(
            &mut g,
            body,
            Kind::StoreElement(E::Uint16),
            &[base, index, zero],
            Repr::None,
        );
        let update = if descending {
            index
        } else {
            place(
                &mut g,
                body,
                Kind::Int32AddWrapping,
                &[index, one],
                Repr::Int32,
            )
        };
        g.node_mut(phi).inputs[1] = update;
        let poll = place(
            &mut g,
            body,
            Kind::DecrementBackedgeFuel,
            &[fuel],
            Repr::Word,
        );
        g.node_mut(fuel).inputs[1] = poll;
        let edge = place(&mut g, body, Kind::JumpLoop(header), &[poll], Repr::None);
        let state = g.add_frame_state(FrameState {
            function_id: 1,
            pc: 1,
            byte_pc: 1,
            register_count: 2,
            registers: vec![(0, view), (1, update)],
            caller: None,
        });
        g.node_mut(edge).eager = Some(state);
        let pre = g.add_frame_state(FrameState {
            registers: vec![(0, view), (1, index)],
            ..g.frame_state(state).clone()
        });
        g.node_mut(check).eager = Some(pre);
        g.node_mut(write).inputs[2] = one;
        assert!(specialize(&mut g, header).is_none());
        g.node_mut(write).inputs[2] = zero;
        g.node_mut(write).kind = Kind::StoreElement(E::PackedInt32);
        assert!(specialize(&mut g, header).is_none());
        g.node_mut(write).kind = Kind::StoreElement(E::Uint16);
        g.node_mut(edge).eager = Some(g.add_frame_state(FrameState {
            registers: vec![(0, view), (1, phi)],
            ..g.frame_state(state).clone()
        }));
        assert!(specialize(&mut g, header).is_none());
        g.node_mut(edge).eager = Some(state);
        specialize(&mut g, header).expect("counted clear");
        assert_eq!(
            g.node(write).kind,
            Kind::ClearTypedStep {
                shift: 1,
                descending
            }
        );
        assert_eq!(g.node(poll).inputs[..], [fuel, write]);
        let next = g.node(phi).inputs[1];
        assert_eq!(g.node(next).inputs[..], [phi, write]);
        assert!(g.state_reads(g.node(edge).eager.unwrap(), next));
        assert!(g.state_reads(g.node(check).eager.unwrap(), index));
        assert!(g.state_reads(state, update));
    }
}
