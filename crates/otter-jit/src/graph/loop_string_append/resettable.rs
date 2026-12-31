//! Preserve an accumulator's ownership on the individual arms of a reset.
//!
//! # Contents
//! - Select one fixed-width append followed by a value phi.
//! - Keep the ownership bit only on arms where nobody retained that value.
//!
//! # Invariants
//! The append's pre-effect state still owns its older value until the write.
//! No earlier observation follows that write, and any next-iteration path
//! with a retained result carries a false bit. External entries always miss
//! the in-place write.
//!
//! # See also
//! - The parent pass supplies the source loop and consumes the proof.

use super::{BlockId, Dominators, FxHashSet, Graph, Kind, NodeId, Repr, SmallVec};
use super::{fixed_latin1_width, natural_loop, observes_after, successors};

pub(super) struct ResettableAppend {
    pub(super) append: NodeId,
    handoff: NodeId,
    owned_arms: SmallVec<[bool; 4]>,
}

impl ResettableAppend {
    pub(super) fn place(self, graph: &mut Graph, borrowed: NodeId, owned: NodeId) -> NodeId {
        let handoff = graph.node(self.handoff);
        let block = handoff.block.expect("value handoff block");
        (graph.position, graph.origin) = (handoff.pc, handoff.origin);
        let incoming: SmallVec<[NodeId; 4]> = self
            .owned_arms
            .into_iter()
            .map(|local| if local { owned } else { borrowed })
            .collect();
        let bit = graph.add_node(Kind::Phi, &incoming, Repr::Int32);
        graph.node_mut(bit).block = Some(block);
        graph.block_mut(block).phis.push(bit);
        bit
    }
}

/// An accumulator can reset or leave through a branch that publishes the
/// last value. Keep an ownership bit on each incoming arm of its value phi.
/// The other arms start the next in-place append with no ownership.
pub(super) fn select(
    graph: &Graph,
    dominators: &Dominators,
    header: BlockId,
    latch: BlockId,
    back: usize,
) -> Option<ResettableAppend> {
    let cycle = natural_loop(graph, dominators, header, latch)?;
    graph.block(header).phis.iter().find_map(|&accumulator| {
        let handoff = graph.node(accumulator).inputs[back];
        let phi = graph.node(handoff);
        let join = phi.block?;
        if phi.kind != Kind::Phi || join == header || !cycle.contains(&join) {
            return None;
        }
        let mut writes = phi.inputs.iter().copied().filter(|&input| {
            let data = graph.node(input);
            matches!(
                data.kind,
                Kind::PrimitiveAdd {
                    input_strings: [true, true]
                }
            ) && data.inputs.first() == Some(&accumulator)
                && data.inputs.len() == 2
                && fixed_latin1_width(graph, data.inputs[1]) != 0
        });
        let append = writes.next()?;
        if writes.any(|other| other != append) {
            return None;
        }
        let site = graph.node(append).block?;
        if !cycle.contains(&site)
            || observes_after(graph, header, append, accumulator)
            || escaping_arms(graph, &cycle, header, accumulator, accumulator, append)
                .contains(&site)
        {
            return None;
        }
        if escaping_arms(graph, &cycle, header, handoff, accumulator, append).contains(&latch) {
            return None;
        }
        let escapes = escaping_arms(graph, &cycle, header, append, handoff, append);
        let owned_arms: SmallVec<_> = graph
            .block(join)
            .predecessors
            .iter()
            .zip(&phi.inputs)
            .map(|(&predecessor, &input)| input == append && !escapes.contains(&predecessor))
            .collect();
        owned_arms.contains(&true).then_some(ResettableAppend {
            append,
            handoff,
            owned_arms,
        })
    })
}

/// Find retaining uses by their actual incoming edge and follow all later
/// paths, stopping at the next iteration. A content read leaves ownership
/// intact. Calls, key interning, other phis and stores may retain the cell.
fn escaping_arms(
    graph: &Graph,
    cycle: &FxHashSet<BlockId>,
    header: BlockId,
    version: NodeId,
    version_phi: NodeId,
    append: NodeId,
) -> FxHashSet<BlockId> {
    let mut pending = Vec::new();
    for &block in cycle {
        let data = graph.block(block);
        for &user in &data.phis {
            if user != version_phi {
                pending.extend(
                    data.predecessors
                        .iter()
                        .zip(&graph.node(user).inputs)
                        .filter_map(|(&pred, &input)| (input == version).then_some(pred)),
                );
            }
        }
        for &user in data.body.iter().chain(&data.control) {
            let read = graph.node(user);
            if user != append
                && read.inputs.contains(&version)
                && !matches!(
                    read.kind,
                    Kind::CheckString
                        | Kind::LoadStringLength
                        | Kind::StringLengthOrSentinel
                        | Kind::StringUnitOrSentinel
                        | Kind::StringEqualsLiteral { .. }
                        | Kind::StrictEqual { .. }
                        | Kind::ParseDecimalInt
                )
            {
                pending.push(block);
                break;
            }
        }
    }
    let mut escaped = FxHashSet::default();
    while let Some(block) = pending.pop() {
        if cycle.contains(&block) && escaped.insert(block) {
            pending.extend(
                successors(graph, block)
                    .into_iter()
                    .filter(|&next| next != header),
            );
        }
    }
    escaped
}
