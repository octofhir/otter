//! Final Graph machine-code output independent of its instruction encoder.
//!
//! # Contents
//! - [`ExitSite`] identifies a native exit and its exact source reconstruction.
//! - [`Emission`] owns executable bytes, relocations, roots and cold sidecars.
//! - Edge assignments and bounded forwarding share one target-neutral planner.
//! - [`fused_branches`] picks the boolean producers each encoder emits
//!   straight into their block's branch.
//! - [`Int32Projection`] records the cold Double lane of a tagged input.
//!
//! # Invariants
//! - One code object owns the mapping and every address-bearing retained cell.
//! - Machine offsets use the same finalized buffer across all sidecars.
//! - Safepoints describe the one initialized tagged region and inline position.
//!
//! # See also
//! - [`super::frame`] for shared frame and recovery geometry.
//! - [`super::compile`] for installation and opt-in artifact capture.

use dynasmrt::DynamicLabel;
use otter_vm::native_abi::{ExitAction, ExitReason, SafepointRecord};

use super::ir::NodeId;
use super::ir::{BlockId, BranchKind, Condition, Graph, Kind};
use super::regalloc::{Allocation, Move};
use crate::artifact::relocation::RelocationCapture;

/// Successors of a fused predicate and the block immediately after it.
#[derive(Clone, Copy)]
pub(crate) struct BooleanSink {
    pub(crate) if_true: DynamicLabel,
    pub(crate) if_false: DynamicLabel,
    pub(crate) next: Option<DynamicLabel>,
}

impl BooleanSink {
    /// Use the layout's next block as fallthrough whenever it is a successor.
    pub(crate) fn conditional(
        self,
        condition: Condition,
    ) -> (Condition, DynamicLabel, Option<DynamicLabel>) {
        if self.next == Some(self.if_true) {
            (condition.negate(), self.if_false, None)
        } else {
            let otherwise = (self.next != Some(self.if_false)).then_some(self.if_false);
            (condition, self.if_true, otherwise)
        }
    }
}

/// Eager reconstruction requested by a branch or by a continuation.
/// A continuation calls the materializer with an index directly. It needs
/// the descriptor and its roots, but no branch label or native exit stub.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ExitSite {
    pub(crate) label: Option<DynamicLabel>,
    pub(crate) node: NodeId,
    pub(crate) reason: ExitReason,
    pub(crate) action: ExitAction,
}

impl ExitSite {
    /// Guards of one operation are emitted together. Search only that
    /// operation's suffix so emitting many distinct nodes stays linear.
    /// Deferred emission can start a new group in a different branch island.
    pub(crate) fn branch(
        sites: &mut Vec<Self>,
        node: NodeId,
        reason: ExitReason,
        action: ExitAction,
        make_label: impl FnOnce() -> DynamicLabel,
    ) -> DynamicLabel {
        if let Some(label) = sites
            .iter()
            .rev()
            .take_while(|s| s.node == node)
            .find_map(|s| {
                (s.reason == reason && s.action == action)
                    .then_some(s.label)
                    .flatten()
            })
        {
            return label;
        }
        let label = make_label();
        sites.push(Self {
            label: Some(label),
            node,
            reason,
            action,
        });
        label
    }

    pub(crate) fn materialize(
        sites: &mut Vec<Self>,
        node: NodeId,
        reason: ExitReason,
        action: ExitAction,
    ) -> u32 {
        if let Some((index, _)) = sites
            .iter()
            .enumerate()
            .rev()
            .take_while(|(_, s)| s.node == node)
            .find(|(_, s)| s.reason == reason && s.action == action)
        {
            return index as u32;
        }
        let index = sites.len() as u32;
        sites.push(Self {
            label: None,
            node,
            reason,
            action,
        });
        index
    }
}

/// The exact Double conversion of a tagged input, emitted out of the
/// Int32 lane's fallthrough. It reads the input before committing its
/// result and rejoins at the same point as the native Int32 lane.
pub(crate) struct Int32Projection {
    pub(crate) slow: DynamicLabel,
    pub(crate) done: DynamicLabel,
    pub(crate) miss: DynamicLabel,
    pub(crate) source: u8,
    pub(crate) destination: u8,
    pub(crate) fp: u8,
    pub(crate) accepts_negative_zero: bool,
}

pub(crate) struct Emission {
    pub(crate) buffer: dynasmrt::ExecutableBuffer,
    pub(crate) tier_entry: usize,
    pub(crate) call_entry: usize,
    /// The receiver-ready call entry, when it differs from `call_entry`.
    pub(crate) receiver_entry: Option<usize>,
    pub(crate) exits: Vec<ExitSite>,
    pub(crate) relocations: RelocationCapture,
    pub(crate) node_offsets: Vec<(usize, NodeId)>,
    pub(crate) body_end: usize,
    pub(crate) osr_dispatch_end: Option<usize>,
    pub(crate) site_records: Vec<SafepointRecord>,
    pub(crate) return_sites: Vec<otter_vm::native_abi::SafepointEntry>,
    pub(crate) spliced_functions: std::collections::BTreeSet<u32>,
}

/// Complete edge assignment, including final phi output locations.
pub(crate) fn edge_moves(allocation: &Allocation, from: BlockId, to: BlockId) -> Vec<Move> {
    let Some(edge) = allocation.edges.get(&(from, to)) else {
        return Vec::new();
    };
    let mut moves = edge.moves.clone();
    for &(phi, source) in &edge.phi_inputs {
        let node = allocation.node(phi);
        if !node.skipped
            && let Some(target) = node.result
        {
            moves.push(Move {
                from: source,
                to: target,
            });
        }
    }
    moves
}

/// Return a terminal block, or keep the starting label on cycles and long
/// chains. A partial answer could refer to another label omitted by layout.
pub(crate) fn forwarded(graph: &Graph, allocation: &Allocation, start: BlockId) -> BlockId {
    let mut block = start;
    for _ in 0..8 {
        let data = graph.block(block);
        let Some(Kind::Jump(target)) = data.control.map(|id| &graph.node(id).kind) else {
            return block;
        };
        if !data.phis.is_empty()
            || !data.body.is_empty()
            || !edge_moves(allocation, block, *target).is_empty()
        {
            return block;
        }
        block = *target;
    }
    start
}

/// Boolean producers that answer straight into their block's truthiness
/// or truth-bit branch (a fused compare-and-branch), mapped to that branch: the
/// last emitted node of the block, read by that branch alone — no other
/// node, phi or frame state — with no moves at the branch and no definition
/// spill, of a kind both encoders emit jumping to successors.
pub(crate) fn fused_branches(
    graph: &Graph,
    allocation: &Allocation,
) -> rustc_hash::FxHashMap<NodeId, NodeId> {
    let reads = super::dead_values::use_counts_for(graph, |node| !allocation.node(node).skipped);
    let mut fused = rustc_hash::FxHashMap::default();
    for block in &graph.blocks {
        let Some(control) = block.control else {
            continue;
        };
        let branch = graph.node(control);
        if !matches!(
            branch.kind,
            Kind::Branch {
                kind: BranchKind::Truthy | BranchKind::BitSet(0),
                ..
            }
        ) {
            continue;
        }
        let producer = branch.inputs[0];
        let last = block
            .body
            .iter()
            .rev()
            .copied()
            .find(|&node| !allocation.node(node).skipped);
        if last == Some(producer)
            && reads[producer.0 as usize] == 1
            && allocation.node(control).moves.is_empty()
            && !allocation.definition_spills.contains(&producer)
            && matches!(
                graph.node(producer).kind,
                Kind::Instanceof
                    | Kind::StrictEqual { .. }
                    | Kind::StringEqualsLiteral { .. }
                    | Kind::LooseEqual { .. }
                    | Kind::NullishEqual { .. }
            )
        {
            fused.insert(producer, control);
        }
    }
    fused
}
