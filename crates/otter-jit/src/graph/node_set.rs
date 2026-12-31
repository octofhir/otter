//! A bit set indexed by the Graph's dense node identifiers.
//!
//! # Contents
//! - Allocation uses it for locations with definition spills.
//! - Data-flow passes use it for insertion, removal and ordered iteration.
//!
//! # Invariants
//! - A node beyond the allocated words is absent.
//! - Iteration visits each present node once in ascending id order.

use super::ir::NodeId;

#[derive(Debug, Clone, Default)]
pub(crate) struct NodeSet {
    words: Vec<u64>,
}

impl NodeSet {
    pub(super) fn for_nodes(count: usize) -> Self {
        Self {
            words: vec![0; count.div_ceil(64)],
        }
    }

    pub(crate) fn contains(&self, value: &NodeId) -> bool {
        self.words
            .get(value.0 as usize / 64)
            .is_some_and(|word| word & (1 << (value.0 % 64)) != 0)
    }

    pub(crate) fn insert(&mut self, value: NodeId) {
        let word = value.0 as usize / 64;
        if word >= self.words.len() {
            self.words.resize(word + 1, 0);
        }
        self.words[word] |= 1 << (value.0 % 64);
    }

    pub(super) fn remove(&mut self, value: NodeId) {
        if let Some(word) = self.words.get_mut(value.0 as usize / 64) {
            *word &= !(1 << (value.0 % 64));
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.words.iter().all(|&word| word == 0)
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = NodeId> + '_ {
        self.words.iter().enumerate().flat_map(|(index, &bits)| {
            let mut bits = bits;
            std::iter::from_fn(move || {
                if bits == 0 {
                    return None;
                }
                let bit = bits.trailing_zeros();
                bits &= bits - 1;
                Some(NodeId(index as u32 * 64 + bit))
            })
        })
    }
}
