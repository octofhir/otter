//! One fixed nursery reservation for a graph of escaping constructor receivers.
//!
//! # Contents
//! - [Group] orders children before the objects that reference them.
//! - [Member] owns the exact proved layout and the ordered contents of its slots.
//! - [Field] distinguishes a tagged operand from a reference within the group.
//! - [Reservation] computes native field sources and backward distances once.
//!
//! # Invariants
//! - One source identity contributes one member, regardless of field equality.
//! - Every member starts at an aligned byte offset within a single LAB fit.
//! - Values are read from canonical homes after a possible refill. No call,
//!   poll or branch to a miss can interrupt initialization after the fit.
//!
//! # See also
//! - [super::receiver_exit] freezes the source fields at a terminal use.
//! - [super::frame] lowers the same identities to deoptimization slots.

#![forbid(unsafe_code)]

use super::frame::{SlotLayout, allocation_fields};
use super::ir::{Graph, Kind, NodeId, Repr};
use super::regalloc::Location;
use crate::{Unsupported, allocation::AllocationValue};
use otter_vm::JitCompileSnapshot;
use otter_vm::{deopt::VirtualObjectKind, jit::JitReceiverAllocationPlan};

/// Bound both the proof walk and the code emitted before publication.
/// The group also fits an unsigned 12-bit immediate on every target.
pub(super) const MAX_MEMBERS: usize = 8;
pub(super) const MAX_FIELDS: usize = 64;
pub(super) const MAX_BYTES: u32 = 4095;

#[derive(Debug, Clone, Copy)]
pub(super) enum Field {
    Input(usize),
    Child(usize),
}

#[derive(Debug)]
pub(super) struct Member {
    pub(super) byte: u32,
    pub(super) layout: JitReceiverAllocationPlan,
    pub(super) fields: Box<[Field]>,
}

#[derive(Default, Debug)]
pub(super) struct Group {
    pub(super) members: Vec<Member>,
    pub(super) bytes: u32,
    pub(super) inputs: usize,
}

impl Group {
    /// Build one unplaced recipe per member. Shared children keep one id.
    pub(super) fn recipe(&self, graph: &mut Graph, pc: u32, inputs: &[NodeId]) -> NodeId {
        let mut children = smallvec::SmallVec::<[NodeId; MAX_MEMBERS]>::new();
        for member in &self.members {
            let fields: smallvec::SmallVec<[NodeId; 8]> = member
                .fields
                .iter()
                .map(|field| match *field {
                    Field::Input(i) => inputs[i],
                    Field::Child(i) => children[i],
                })
                .collect();
            let shape = member.layout.receiver_shape;
            let id = graph.add_node(
                Kind::Virtual(VirtualObjectKind::Shaped { shape }),
                &fields,
                Repr::Tagged,
            );
            graph.node_mut(id).pc = pc;
            graph.node_mut(id).origin = 0;
            children.push(id);
        }
        *children.last().expect("a receiver group has a result")
    }

    /// Reconstruct the mapping in reverse, starting at the return register.
    /// Verify both sharing and distinctness independently of field contents.
    #[cfg(any(debug_assertions, test))]
    pub(super) fn matches_recipe(&self, graph: &Graph, root: NodeId, inputs: &[NodeId]) -> bool {
        let n = self.members.len();
        if !(1..=MAX_MEMBERS).contains(&n) || self.inputs != inputs.len() {
            return false;
        }
        let mut ids = [None; MAX_MEMBERS];
        ids[n - 1] = Some(root);
        for (index, member) in self.members.iter().enumerate().rev() {
            let Some(id) = ids[index] else { return false };
            let Some(node) = graph.nodes.get(id.0 as usize) else {
                return false;
            };
            let shape = member.layout.receiver_shape;
            if ids[index + 1..n].contains(&Some(id))
                || node.kind != Kind::Virtual(VirtualObjectKind::Shaped { shape })
                || node.inputs.len() != member.fields.len()
                || member.fields.len() != usize::from(member.layout.initial_field_count)
                || member.layout.initial_field_count > member.layout.inline_capacity
            {
                return false;
            }
            for (&field, &operand) in member.fields.iter().zip(&node.inputs) {
                match field {
                    Field::Input(i) if inputs.get(i) == Some(&operand) => {}
                    Field::Child(i) if i < index && ids[i].is_none_or(|old| old == operand) => {
                        ids[i] = Some(operand);
                    }
                    _ => return false,
                }
            }
        }
        true
    }
}

/// A pre-effect reservation, including the ordinary constructor that has
/// only one cell with undefined slots and still needs its family guard.
pub(super) enum Reservation<'a> {
    New {
        layout: JitReceiverAllocationPlan,
        bytes: u32,
    },
    Deferred {
        group: &'a Group,
        inputs: smallvec::SmallVec<[AllocationValue; 4]>,
    },
}

/// The target emits these in order between a successful fit and a single
/// publication. Only Begin advances the candidate. It ends at the result.
pub(super) enum Write {
    Begin {
        delta: u32,
        layout: JitReceiverAllocationPlan,
        supplied: usize,
    },
    Input {
        byte: u32,
        value: AllocationValue,
    },
    Child {
        byte: u32,
        distance: u32,
    },
}

impl<'a> Reservation<'a> {
    pub(super) fn prepare(
        graph: &'a Graph,
        view: &JitCompileSnapshot,
        node: NodeId,
        slots: SlotLayout,
        locations: &[Location],
        sp_delta: u32,
    ) -> Result<Self, Unsupported> {
        match graph.node(node).kind {
            Kind::NewReceiver(layout) => Ok(Self::New {
                layout,
                bytes: view
                    .field_layout
                    .cell_bytes(usize::from(layout.inline_capacity)) as u32,
            }),
            Kind::MaterializeReceiver(index) => {
                let group = &graph.receiver_groups[index as usize];
                let inputs = allocation_fields(graph, slots, locations, sp_delta)?;
                if inputs.len() != group.inputs {
                    return Err(Unsupported::OperandShape("receiver group field count"));
                }
                Ok(Self::Deferred { group, inputs })
            }
            _ => unreachable!("receiver allocation"),
        }
    }

    pub(super) fn bytes(&self) -> u32 {
        match self {
            Self::New { bytes, .. } => *bytes,
            Self::Deferred { group, .. } => group.bytes,
        }
    }

    pub(super) fn initialize(&self, view: &JitCompileSnapshot, mut emit: impl FnMut(Write)) {
        let (group, inputs) = match self {
            Self::New { layout, .. } => {
                emit(Write::Begin {
                    delta: 0,
                    layout: *layout,
                    supplied: 0,
                });
                return;
            }
            Self::Deferred { group, inputs } => (group, inputs),
        };
        let mut cursor = 0;
        for member in &group.members {
            emit(Write::Begin {
                delta: member.byte - cursor,
                layout: member.layout,
                supplied: member.fields.len(),
            });
            cursor = member.byte;
            for (slot, field) in member.fields.iter().enumerate() {
                let byte = view
                    .field_layout
                    .inline_byte(otter_vm::object::FieldLocation::inline(slot as u32));
                emit(match *field {
                    Field::Input(index) => Write::Input {
                        byte,
                        value: inputs[index],
                    },
                    Field::Child(index) => Write::Child {
                        byte,
                        distance: cursor - group.members[index].byte,
                    },
                });
            }
        }
    }
}
