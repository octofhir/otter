//! Immediate dominators of the blocks of a graph.
//!
//! A block dominates another when every path from an entry to the second
//! passes through the first. The graph may have several entries (the
//! function entry and OSR entries, every block without predecessors); they
//! hang off one virtual root, so two blocks reached from different entries
//! only share that root.
//!
//! # Contents
//! - [`Dominators`] — immediate dominators over reverse postorder, computed
//!   by iterating the intersect-of-predecessors equation to a fixed point,
//!   with dense BlockId lookup and constant-time subtree membership.
//! - [`successors`] — a block's control successors.
//!
//! # Invariants
//! - Unreachable blocks have no dominator and dominate nothing.
//! - A reachable block dominates exactly the blocks in its half-open tree interval.
//!
//! # See also
//! - [`super::licm`] — reads which loop blocks run every iteration.

use smallvec::SmallVec;

use super::ir::{BlockId, Graph, Kind};

/// The control successors of `block`.
#[must_use]
pub(crate) fn successors(graph: &Graph, block: BlockId) -> SmallVec<[BlockId; 2]> {
    let Some(control) = graph.block(block).control else {
        return SmallVec::new();
    };
    match graph.node(control).kind {
        Kind::Jump(target) | Kind::JumpLoop(target) => smallvec::smallvec![target],
        Kind::Branch {
            if_true, if_false, ..
        } => smallvec::smallvec![if_true, if_false],
        _ => SmallVec::new(),
    }
}

/// All dominance facts for one block. An empty interval is unreachable.
#[derive(Clone, Copy, Default)]
struct BlockDominance {
    immediate: Option<BlockId>,
    start: u32,
    end: u32,
}

/// Dominator tree indexed by the graph's original block ids.
pub(crate) struct Dominators {
    blocks: Vec<BlockDominance>,
}

impl Dominators {
    /// Compute the dominators of every block reachable from an entry.
    #[must_use]
    pub(crate) fn compute(graph: &Graph, blocks: &[BlockId]) -> Self {
        let mut order = vec![0u32; graph.blocks.len()];
        let mut reverse_postorder = Vec::with_capacity(blocks.len());
        let mut stack = Vec::new();
        // During the traversal, nonzero marks a visited block. Each visited
        // block gets its actual reverse-postorder number afterwards.
        for &entry in blocks {
            if !graph.block(entry).predecessors.is_empty() || order[entry.0 as usize] != 0 {
                continue;
            }
            order[entry.0 as usize] = 1;
            stack.push((entry, successors(graph, entry)));
            while let Some((block, pending)) = stack.last_mut() {
                if let Some(next) = pending.pop() {
                    if order[next.0 as usize] == 0 {
                        order[next.0 as usize] = 1;
                        stack.push((next, successors(graph, next)));
                    }
                } else {
                    reverse_postorder.push(*block);
                    stack.pop();
                }
            }
        }
        drop(stack);
        reverse_postorder.reverse();
        let count = reverse_postorder.len() + 1;
        let mut idom = vec![u32::MAX; count];
        idom[0] = 0; // virtual root
        for (index, &block) in reverse_postorder.iter().enumerate() {
            let number = index + 1;
            order[block.0 as usize] = number as u32;
            if graph.block(block).predecessors.is_empty() {
                idom[number] = 0;
            }
        }

        let intersect = |idom: &[u32], mut a: u32, mut b: u32| -> u32 {
            while a != b {
                while a > b {
                    a = idom[a as usize];
                }
                while b > a {
                    b = idom[b as usize];
                }
            }
            a
        };
        let mut changed = true;
        while changed {
            changed = false;
            for (index, &block) in reverse_postorder.iter().enumerate() {
                let predecessors = &graph.block(block).predecessors;
                if predecessors.is_empty() {
                    continue;
                }
                let number = index + 1;
                let mut common = u32::MAX;
                for predecessor in predecessors {
                    let parent = order[predecessor.0 as usize];
                    if parent == 0 || idom[parent as usize] == u32::MAX {
                        continue;
                    }
                    common = if common == u32::MAX {
                        parent
                    } else {
                        intersect(&idom, parent, common)
                    };
                }
                if common != u32::MAX && idom[number] != common {
                    idom[number] = common;
                    changed = true;
                }
            }
        }

        // Each immediate dominator precedes its descendants in RPO. First
        // accumulate each subtree size, then reserve disjoint child ranges
        // within its parent's interval. Queries need only two bounds checks.
        let mut size = vec![1u32; count];
        for number in (1..count).rev() {
            let parent = idom[number];
            if parent != 0 && parent != u32::MAX {
                debug_assert!((parent as usize) < number);
                size[parent as usize] += size[number];
            }
        }
        order.resize(count, 0);
        order.fill(0);
        let mut cursor = order;
        let mut facts = vec![BlockDominance::default(); graph.blocks.len()];
        for (index, &block) in reverse_postorder.iter().enumerate() {
            let number = index + 1;
            let parent = idom[number];
            if parent == u32::MAX {
                continue;
            }
            let parent = parent as usize;
            let start = cursor[parent];
            let end = start + size[number];
            cursor[parent] = end;
            cursor[number] = start + 1;
            facts[block.0 as usize] = BlockDominance {
                immediate: parent
                    .checked_sub(1)
                    .map(|parent| reverse_postorder[parent]),
                start,
                end,
            };
        }

        Self { blocks: facts }
    }

    /// Whether an entry reaches `block`.
    #[must_use]
    pub(crate) fn reachable(&self, block: BlockId) -> bool {
        self.blocks
            .get(block.0 as usize)
            .is_some_and(|facts| facts.end != 0)
    }

    /// The immediate dominator of `block`, if it has a real parent.
    #[must_use]
    pub(crate) fn immediate(&self, block: BlockId) -> Option<BlockId> {
        self.blocks.get(block.0 as usize)?.immediate
    }

    /// Whether `a` dominates `b`; false when either is unreachable.
    #[must_use]
    pub(crate) fn dominates(&self, a: BlockId, b: BlockId) -> bool {
        let (Some(a), Some(b)) = (self.blocks.get(a.0 as usize), self.blocks.get(b.0 as usize))
        else {
            return false;
        };
        b.end != 0 && a.start <= b.start && b.start < a.end
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::ir::{BranchKind, Repr};

    fn jump(graph: &mut Graph, from: BlockId, kind: Kind) {
        let node = graph.add_node(kind, &[], Repr::None);
        graph.node_mut(node).block = Some(from);
        graph.block_mut(from).control = Some(node);
    }

    #[test]
    fn diamond_and_loop_dominance() {
        // b0 -> b1; b1 -> b2 | b3; b2 -> b4; b3 -> b4; b4 -> b1 (loop) ; b5 OSR -> b4
        let mut graph = Graph::default();
        let b: Vec<BlockId> = (0..6).map(|_| graph.new_block()).collect();
        let cond = graph.add_node(Kind::ConstInt32(0), &[], Repr::Int32);
        jump(&mut graph, b[0], Kind::Jump(b[1]));
        let branch = graph.add_node(
            Kind::Branch {
                kind: BranchKind::WordEqual(0),
                if_true: b[2],
                if_false: b[3],
            },
            &[cond],
            Repr::None,
        );
        graph.node_mut(branch).block = Some(b[1]);
        graph.block_mut(b[1]).control = Some(branch);
        jump(&mut graph, b[2], Kind::Jump(b[4]));
        jump(&mut graph, b[3], Kind::Jump(b[4]));
        jump(&mut graph, b[4], Kind::JumpLoop(b[1]));
        jump(&mut graph, b[5], Kind::Jump(b[4]));
        graph.block_mut(b[1]).predecessors = vec![b[0], b[4]];
        graph.block_mut(b[2]).predecessors = vec![b[1]];
        graph.block_mut(b[3]).predecessors = vec![b[1]];
        graph.block_mut(b[4]).predecessors = vec![b[2], b[3], b[5]];
        let dominators = Dominators::compute(&graph, &b);
        // b1 is also reached from the second entry through b4.
        assert!(!dominators.dominates(b[0], b[1]));
        assert!(dominators.dominates(b[0], b[0]));
        assert!(dominators.dominates(b[1], b[2]));
        assert!(dominators.dominates(b[1], b[3]));
        assert!(dominators.dominates(b[1], b[1]));
        assert!(!dominators.dominates(b[2], b[4]));
        // The OSR entry reaches b4 without b1.
        assert!(!dominators.dominates(b[1], b[4]));
        assert!(!dominators.dominates(b[5], b[1]));
    }

    #[test]
    fn sibling_intervals_stay_disjoint_in_interleaved_layout() {
        let mut graph = Graph::default();
        let b: Vec<_> = (0..13).map(|_| graph.new_block()).collect();
        let condition = graph.constant(Kind::ConstInt32(0));
        for (from, left, right) in [(0, 1, 2), (3, 5, 7)] {
            let node = graph.add_node(
                Kind::Branch {
                    kind: BranchKind::WordEqual(0),
                    if_true: b[left],
                    if_false: b[right],
                },
                &[condition],
                Repr::None,
            );
            graph.node_mut(node).block = Some(b[from]);
            graph.block_mut(b[from]).control = Some(node);
            for next in [left, right] {
                graph.block_mut(b[next]).predecessors.push(b[from]);
            }
        }
        for (from, to) in [
            (1, 4),
            (2, 3),
            (4, 6),
            (6, 8),
            (5, 9),
            (7, 9),
            (11, 12),
            (12, 11),
        ] {
            jump(&mut graph, b[from], Kind::Jump(b[to]));
            graph.block_mut(b[to]).predecessors.push(b[from]);
        }
        let layout: Vec<_> = b.iter().rev().copied().collect();
        let dom = Dominators::compute(&graph, &layout);
        assert!(dom.dominates(b[1], b[8]));
        assert!(dom.dominates(b[2], b[9]));
        assert!(!dom.dominates(b[1], b[9]));
        assert!(!dom.dominates(b[2], b[8]));
        assert_eq!(dom.immediate(b[9]), Some(b[3]));
        assert!(dom.reachable(b[10]));
        assert!(!dom.dominates(b[0], b[10]));
        assert!(!dom.reachable(b[11]));
        assert!(!dom.dominates(b[11], b[11]));
    }
}
