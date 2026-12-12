//! Disambiguate fixed slots of one element store.
//!
//! # Contents
//! - A constant-space summary of writes through one SSA storage base.
//!
//! # Invariants
//! - Different bases may be overlapping views. Only equal bases and
//!   identical storage representations permit comparing element indices.
//! - Index collisions conservatively block motion. Every unknown,
//!   indirect or variable-index write invalidates the whole summary.
//!
//! # See also
//! - [`super::licm`] and [`super::redundancy`] retain their usual guard,
//!   dominance, movement and heap-effect requirements.

use super::ir::{Graph, Kind, NodeId};
use otter_vm::jit::JitElementRepr;

#[derive(Default, Clone, Copy)]
pub(super) enum SlotWrites {
    #[default]
    Empty,
    Fixed {
        base: NodeId,
        element: JitElementRepr,
        slots: u64,
    },
    Unknown,
}

fn slot(graph: &Graph, index: NodeId) -> Option<u64> {
    match graph.node(index).kind {
        Kind::ConstInt32(n @ 0..) => Some(1u64 << (n & 63)),
        _ => None,
    }
}

impl SlotWrites {
    pub(super) fn record(&mut self, graph: &Graph, node: NodeId) {
        let store = graph.node(node);
        if let Kind::StoreElement(element) = store.kind
            && let [base, index, _] = store.inputs[..]
            && let Some(bit) = slot(graph, index)
        {
            match self {
                Self::Empty => {
                    *self = Self::Fixed {
                        base,
                        element,
                        slots: bit,
                    };
                    return;
                }
                Self::Fixed {
                    base: b,
                    element: e,
                    slots,
                } if *b == base && *e == element => {
                    *slots |= bit;
                    return;
                }
                _ => {}
            }
        }
        *self = Self::Unknown;
    }

    pub(super) fn disjoint(self, graph: &Graph, kind: &Kind, inputs: &[NodeId]) -> bool {
        let Self::Fixed {
            base,
            element,
            slots,
        } = self
        else {
            return false;
        };
        let [storage, index] = inputs else {
            return false;
        };
        let read = match kind {
            Kind::LoadElement(repr) => *repr,
            Kind::LoadElementUint32ToFloat64 => JitElementRepr::Uint32,
            Kind::LoadPresentElement { .. } | Kind::CheckElementPresent => JitElementRepr::Boxed,
            _ => return false,
        };
        *storage == base
            && read == element
            && slot(graph, *index).is_some_and(|bit| slots & bit == 0)
    }
}
