//! Stable literal cells and their remaining young-generation roots.
//!
//! # Contents
//! - [`LiteralCells`] owns the cells shared by bytecode and native literal loads.
//! - One key per block with a young slot keeps minor walks sparse. The mask
//!   shares space with the occupancy word before the aligned cell array.
//! - Source eviction removes frontier keys before freeing their stable cells.
//!
//! # Invariants
//! - Production cells contain immutable String or BigInt values and are inserted
//!   once. Only moving GC rewrites a published value; its block address never moves.
//! - Each source owns sparse blocks of 16 adjacent constant indices. Only
//!   occupied slots are traced. Eviction releases whole blocks for that source.
//! - Compiler threads read only the map under `MutatorOwned` and the heap-read
//!   right. Every frontier access requires the isolate's `MutatorToken` or an
//!   exclusive owner borrow. Compiler threads never read the frontier or masks.
//! - Preparation examines current rooted handles before forwarding begins. A
//!   removed old value cannot become young again; All walks retain every cell.
//!
//! # See also
//! - `crate::compile_shared` owns the compiler/mutator sharing boundary.
//! - `crate::interp::jit_bake` embeds cell addresses into native relocations.

use crate::Value;
use crate::gc_trace::RootCell;
use crate::mutator_owned::MutatorToken;
use otter_gc::RootSet;
use rustc_hash::{FxHashMap, FxHashSet};
use std::cell::{Cell, RefCell};

type LiteralKey = (usize, u32);

const WIDTH: u32 = u16::BITS;

struct Block {
    occupied: u16,
    young: Cell<u16>,
    values: [RootCell<Value>; WIDTH as usize],
}

impl Default for Block {
    fn default() -> Self {
        Self {
            occupied: 0,
            young: Cell::new(0),
            values: std::array::from_fn(|_| RootCell::new(Value::hole())),
        }
    }
}

impl Block {
    fn slots(&self, mut bits: u16) -> impl Iterator<Item = (u32, &RootCell<Value>)> {
        debug_assert_eq!(bits & !self.occupied, 0);
        std::iter::from_fn(move || {
            if bits == 0 {
                return None;
            }
            let slot = bits.trailing_zeros();
            bits &= bits - 1;
            Some((slot, &self.values[slot as usize]))
        })
    }
}

#[derive(Default)]
pub(crate) struct LiteralCells {
    blocks: FxHashMap<LiteralKey, Box<Block>>,
    young: RefCell<Vec<LiteralKey>>,
}

impl LiteralCells {
    #[inline]
    fn cell(&self, &(source, index): &LiteralKey) -> Option<&RootCell<Value>> {
        let block = self.blocks.get(&(source, index / WIDTH))?;
        let slot = index % WIDTH;
        (block.occupied & (1 << slot) != 0).then(|| &block.values[slot as usize])
    }

    #[inline]
    pub(crate) fn get(&self, key: &LiteralKey) -> Option<Value> {
        self.cell(key).map(|cell| cell.get())
    }

    /// The compiler gets a copy for validation and an opaque address for
    /// code generation, never a borrow of the collector-writable value.
    pub(crate) fn get_with_address(&self, key: &LiteralKey) -> Option<(Value, usize)> {
        let cell = self.cell(key)?;
        Some((cell.get(), cell.as_mut_ptr() as usize))
    }

    /// Canonicalize a successful cold materialization without replacing a
    /// cell address that a compiled generation may already reference.
    pub(crate) fn insert(&mut self, key: LiteralKey, value: Value) {
        let (source, index) = key;
        let block_key = (source, index / WIDTH);
        let block = self.blocks.entry(block_key).or_default();
        let slot = index % WIDTH;
        assert_eq!(
            block.occupied & (1 << slot),
            0,
            "literal cells canonicalize once"
        );
        let young = block.young.get_mut();
        if *young == 0 {
            self.young.get_mut().push(block_key);
        }
        *young |= 1 << slot;
        block.values[slot as usize].set(value);
        block.occupied |= 1 << slot;
    }

    pub(crate) fn remove_sources(&mut self, identities: &FxHashSet<usize>) {
        self.young
            .get_mut()
            .retain(|(identity, _)| !identities.contains(identity));
        self.blocks
            .retain(|(identity, _), _| !identities.contains(identity));
    }

    pub(crate) fn prepare_collection(&self, _mutator: &MutatorToken, heap: &otter_gc::GcHeap) {
        self.young.borrow_mut().retain(|key| {
            let block = &self.blocks[key];
            let mut young = 0;
            for (slot, value) in block.slots(block.young.get()) {
                if value
                    .get()
                    .as_raw_gc()
                    .is_some_and(|raw| heap.in_young_region(raw))
                {
                    young |= 1 << slot;
                }
            }
            block.young.set(young);
            young != 0
        });
    }

    pub(crate) fn trace_roots(
        &self,
        roots: RootSet,
        _mutator: &MutatorToken,
        visitor: &mut otter_gc::RootTrace<'_>,
    ) {
        match roots {
            RootSet::All => {
                for (_, value) in self
                    .blocks
                    .values()
                    .flat_map(|block| block.slots(block.occupied))
                {
                    value.trace_extra(visitor);
                }
            }
            RootSet::Young => {
                for key in self.young.borrow().iter() {
                    let block = &self.blocks[key];
                    for (_, value) in block.slots(block.young.get()) {
                        value.trace_extra(visitor);
                    }
                }
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.iter().count()
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }

    #[cfg(test)]
    pub(crate) fn contains_key(&self, key: &LiteralKey) -> bool {
        self.cell(key).is_some()
    }

    #[cfg(test)]
    pub(crate) fn keys(&self) -> impl Iterator<Item = LiteralKey> + '_ {
        self.iter().map(|(key, _)| key)
    }

    #[cfg(test)]
    pub(crate) fn iter(&self) -> impl Iterator<Item = (LiteralKey, &RootCell<Value>)> {
        self.blocks.iter().flat_map(|(&(source, index), block)| {
            block
                .slots(block.occupied)
                .map(move |(slot, cell)| ((source, index * WIDTH + slot), cell))
        })
    }

    #[cfg(test)]
    pub(crate) fn clear_value_for_test(&mut self, key: &LiteralKey) {
        self.cell(key)
            .expect("prepared literal cell")
            .set(Value::hole());
    }

    #[cfg(test)]
    pub(crate) fn queued_keys_for_test(&self, _mutator: &MutatorToken) -> Vec<LiteralKey> {
        self.young
            .borrow()
            .iter()
            .flat_map(|&(source, index)| {
                let block = &self.blocks[&(source, index)];
                block
                    .slots(block.young.get())
                    .map(move |(slot, _)| (source, index * WIDTH + slot))
            })
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn queued_blocks_for_test(&self, _mutator: &MutatorToken) -> usize {
        self.young.borrow().len()
    }
}
