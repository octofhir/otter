//! Graph allocation identities and ordered traversal of recovery fields.
//!
//! # Contents
//! - [Graph::defer_in_block] removes executable allocations in one block pass.
//! - [Graph::walk_recipe] visits nested fields and completes children first.
//!
//! # Invariants
//! - A recipe retains its SSA identity, has no placement or effects, and
//!   carries the exact kind the VM will materialize.
//! - Consumers decide which identities were already expanded across the
//!   entire inline chain. Each physical occurrence consumes one location.
//! - The traversal stack grows with depth, independently of object width.
//!
//! # See also
//! - [super::receiver_state] snapshots mutable receiver fields at each exit.
//! - [super::frame] assigns dense recovery ids in completion order.

#![forbid(unsafe_code)]

use otter_vm::deopt::VirtualObjectKind;
use smallvec::SmallVec;

use super::ir::{BlockId, Graph, Kind, NodeId, Repr};

pub(super) enum Event {
    Enter(NodeId),
    Operand(NodeId),
    Finish(NodeId, VirtualObjectKind, usize),
}

impl Graph {
    pub(super) fn defer_allocation(&mut self, value: NodeId, recipe: VirtualObjectKind) {
        let block = self.node(value).block.expect("placed allocation");
        self.defer_in_block(block, |id| (id == value).then_some(recipe));
        debug_assert_eq!(self.node(value).kind, Kind::Virtual(recipe));
    }

    pub(super) fn defer_in_block(
        &mut self,
        block: BlockId,
        mut select: impl FnMut(NodeId) -> Option<VirtualObjectKind>,
    ) {
        let nodes = &mut self.nodes;
        self.blocks[block.0 as usize].body.retain(|&id| {
            let Some(recipe) = select(id) else {
                return true;
            };
            let node = &mut nodes[id.0 as usize];
            debug_assert_eq!(node.block, Some(block));
            debug_assert_eq!(node.repr, Repr::Tagged);
            debug_assert!(recipe.accepts_field_count(node.inputs.len()));
            node.kind = Kind::Virtual(recipe);
            node.eager = None;
            node.lazy = None;
            node.block = None;
            false
        });
    }

    /// Return false at Enter to reuse an identity without visiting its fields
    /// or issuing Finish. An error at any step terminates the entire walk.
    /// An unknown id reaches Operand so the verifier can diagnose it safely.
    pub(super) fn walk_recipe<E>(
        &self,
        mut value: NodeId,
        mut visit: impl FnMut(Event) -> Result<bool, E>,
    ) -> Result<(), E> {
        let mut parents = SmallVec::<[(NodeId, usize); 4]>::new();
        loop {
            if self
                .nodes
                .get(value.0 as usize)
                .is_some_and(|node| node.kind.is_virtual_recipe())
            {
                if visit(Event::Enter(value))? {
                    parents.push((value, 0));
                }
            } else {
                visit(Event::Operand(value))?;
            }
            loop {
                let Some((parent, next)) = parents.last_mut() else {
                    return Ok(());
                };
                let node = self.node(*parent);
                if let Some(&child) = node.inputs.get(*next) {
                    *next += 1;
                    value = child;
                    break;
                }
                let Kind::Virtual(kind) = node.kind else {
                    unreachable!()
                };
                visit(Event::Finish(*parent, kind, node.inputs.len()))?;
                parents.pop();
            }
        }
    }

    /// Reachability and register allocation only need physical operands.
    pub(super) fn visit_value_recipe(
        &self,
        value: NodeId,
        first_recipe: &mut impl FnMut(NodeId) -> bool,
        visit: &mut impl FnMut(NodeId) -> bool,
    ) -> bool {
        self.walk_recipe(value, |event| match event {
            Event::Enter(id) => Ok(first_recipe(id)),
            Event::Operand(id) if !visit(id) => Err(()),
            _ => Ok(true),
        })
        .is_ok()
    }
}
