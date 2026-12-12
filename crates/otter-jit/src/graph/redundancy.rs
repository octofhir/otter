//! Global redundancy elimination: a value, load or check that a dominating
//! node with the same operation and inputs already produced, over memory no
//! path between them writes, is that node.
//!
//! The pass walks the dominator tree with a table of available nodes. A node
//! whose operation, payload, inputs and representation match a live entry is
//! replaced by it: its uses, frame states included, read the dominating node
//! and it leaves its block. Otherwise a node that may be reused becomes
//! available until a write that overlaps what it reads. Entering a block,
//! the writes of every block on a path from its immediate dominator to it
//! (the block itself when it heads a loop) retire the entries they overlap.
//!
//! # Contents
//! - [`eliminate`] — replace every redundant node in `layout`; a field or
//!   context-slot or lossless element store answers reads of the same word.
//! - A successful tagged element load proves presence. Constant bounds checks
//!   on the same length keep the largest dominating nonnegative index.
//! - One dense traversal workspace and one undo stack serve the entire pass.
//! - Rewrite operands in place, preserving each node's input allocation.
//! - A compact set of live reads limits clobber scans to memory-dependent
//!   entries. Only synthesized store facts need their own operation payload.
//!
//! # Invariants
//! - A node whose payload names a site of the body it was built for (a
//!   byte pc into that body's feedback and proofs) matches only nodes of
//!   the same body, unless the two sites prove the same realm and read.
//! - Only nodes that write nothing, cannot call, collect, throw or deopt
//!   lazily, and are values or guards take part. A guard that passed with
//!   the same inputs over the same memory passes again; a load over the same
//!   memory reads the same word; a value of the same inputs is the same.
//! - A store's value stands for a later read of exactly the word it wrote
//!   (the same object or base input, field or offset), in the read's
//!   representation. Element forwarding requires identical base, index and
//!   storage width. Any possibly aliasing write invalidates the entry.
//! - What a node reads and writes is [`effects::clobberize`]; an entry lives
//!   only while nothing that overlaps its reads may have run since it.
//! - Nodes whose value differs between two runs with the same inputs (the
//!   back-edge countdown, entry registers, phis, allocations, native leaves)
//!   and the subscription proofs [`super::dependency_checks`] places never
//!   take part.
//! - A replaced node's eager or lazy state goes with it: the dominating node
//!   ran first, so the state it was checked against already held.
//!
//! # See also
//! - [`super::effects`] — the alias model.
//! - [`super::dominators`] — the tree the walk follows.
//! - [`super::licm`] — moves invariant nodes out of loops before this pass.

use rustc_hash::FxHashMap;
use smallvec::SmallVec;
use std::sync::Arc;

use otter_vm::{
    JitCompileSnapshot,
    jit::{BindingHitProof, JitElementRepr},
};

use super::dominators::Dominators;
use super::effects::{self, AbstractHeap, HeapSet};
use super::element_alias::SlotWrites;
use super::ir::{BlockId, Graph, Kind, NodeId, Repr};

/// The identity of an available node, short of its payload: the operation,
/// its inputs and representation, and the body whose source view a
/// source-relative payload indexes.
type Key = (
    std::mem::Discriminant<Kind>,
    SmallVec<[NodeId; 3]>,
    Repr,
    u16,
);

/// Whether `kind` means the same thing in every inlined body: its payload
/// names no site of the body it was built for (a byte pc indexes that
/// body's own feedback and proofs).
fn origin_free(kind: &Kind) -> bool {
    matches!(
        kind,
        Kind::Int32Add
            | Kind::Int32Sub
            | Kind::Int32AddWrapping
            | Kind::Int32SubWrapping
            | Kind::Int32Mul
            | Kind::Int32MulWrapping
            | Kind::Int32MulIdentifyZeros
            | Kind::Int32Div
            | Kind::Int32Mod
            | Kind::Int32Negate
            | Kind::Int32BitAnd
            | Kind::Int32BitOr
            | Kind::Int32BitXor
            | Kind::Int32BitNot
            | Kind::Int32ShiftLeft
            | Kind::Int32ShiftRight
            | Kind::Int32ShiftRightLogical
            | Kind::Int32ShiftRightLogicalWrapping
            | Kind::Uint32ShiftRightToFloat64
            | Kind::Int32Compare(_)
            | Kind::Float64Add
            | Kind::Float64Sub
            | Kind::Float64Mul
            | Kind::Float64Div
            | Kind::Float64Negate
            | Kind::Float64Compare(_)
            | Kind::Int32ToTagged
            | Kind::Float64ToTagged
            | Kind::Int32ToFloat64
            | Kind::TruncateFloat64ToInt32
            | Kind::CheckedNumberToInt32
            | Kind::CheckedTaggedToFloat64
            | Kind::CheckedFloat64ToInt32
            | Kind::CheckedTaggedToIndex
            | Kind::CheckedFloat64ToIndex
            | Kind::BooleanToInt32
            | Kind::CheckBounds
            | Kind::CheckArrayBufferProtector
            | Kind::CheckArrayIndexProtector
            | Kind::CheckNumber
            | Kind::CheckString
            | Kind::StringUnitOrSentinel
            | Kind::CheckNotHole
            | Kind::LoadReceiverShape
            | Kind::CheckShapes { .. }
            | Kind::CheckElements { .. }
            | Kind::CheckElementPresent
            | Kind::LoadPresentElement { .. }
            | Kind::LoadElementOrUndefined
            | Kind::LoadShapedProperty { .. }
            | Kind::LoadOwnField { .. }
            | Kind::LoadNumberOwnField { .. }
            | Kind::LoadTaggedField(_)
            | Kind::LoadContextSlot(_)
            | Kind::LoadContextParent
            | Kind::LoadClosureContext
            | Kind::LoadArrayLength { .. }
            | Kind::LoadElementsLength { .. }
            | Kind::LoadElementsBase { .. }
            | Kind::LoadElement(_)
            | Kind::LoadStringLength
    )
}

/// The table key of `node`.
fn key(graph: &Graph, node: NodeId, semantic: Option<SourceRead>) -> Key {
    let data = graph.node(node);
    let origin = if semantic.is_some() || origin_free(&data.kind) {
        0
    } else {
        data.origin
    };
    let inputs = if checked_index(graph, node).is_some() {
        // Constant checks on one SSA length share a stack of increasingly
        // strong facts. A dynamic check always has both inputs in its key.
        smallvec::smallvec![data.inputs[1]]
    } else {
        data.inputs.clone()
    };
    (
        std::mem::discriminant(&data.kind),
        inputs,
        data.repr,
        origin,
    )
}

fn checked_index(graph: &Graph, node: NodeId) -> Option<i32> {
    let data = graph.node(node);
    if data.kind == Kind::CheckBounds
        && let Kind::ConstInt32(index @ 0..) = graph.node(data.inputs[0]).kind
    {
        return Some(index);
    }
    None
}

/// Source-independent meaning of a previously successful read. Its
/// original site still owns guards and reconstruction until that read can
/// be replaced by an earlier execution of the same operation.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SourceRead {
    Binding { realm: u32, proof: BindingHitProof },
    Named { realm: u32, atom: u32 },
}

fn source_read(
    graph: &Graph,
    node: NodeId,
    (view, inlined): (&JitCompileSnapshot, &[Arc<JitCompileSnapshot>]),
) -> Option<SourceRead> {
    let lookup = || super::metadata::source_view(view, inlined, graph, node);
    match graph.node(node).kind {
        Kind::LoadGlobalBinding(pc) => {
            let view = lookup();
            Some(SourceRead::Binding {
                realm: view.literal_allocations.realm_id,
                proof: *view.binding_hit_proofs.get(&pc)?,
            })
        }
        Kind::LoadNamedProperty { byte_pc, .. } => {
            let view = lookup();
            Some(SourceRead::Named {
                realm: view.literal_allocations.realm_id,
                atom: view.property_accesses.get(&byte_pc)?.atom,
            })
        }
        _ => None,
    }
}

struct Entry {
    /// The node that stands for later matches.
    node: NodeId,
    /// Ordinary operations use their original immutable graph payload.
    /// Only a forwarded store needs a separate load kind.
    load: Option<usize>,
    semantic: Option<SourceRead>,
    key: Key,
    reads: SmallVec<[AbstractHeap; 2]>,
    live: bool,
}

impl Entry {
    fn kind<'a>(&self, graph: &'a Graph, loads: &'a [Kind]) -> &'a Kind {
        match self.load {
            Some(i) => &loads[i],
            None => &graph.node(self.node).kind,
        }
    }
}

/// Bits index the entry stack, not SSA nodes. Several forwarded reads
/// can name one stored value. A killed read is restored only on leaving
/// the dominator subtree in which it was invalidated.
#[derive(Default)]
struct LiveReads(SmallVec<[u64; 2]>);

impl LiveReads {
    fn insert(&mut self, slot: usize) {
        let word = slot / 64;
        if word >= self.0.len() {
            self.0.resize(word + 1, 0);
        }
        self.0[word] |= 1 << (slot % 64);
    }

    fn truncate(&mut self, len: usize) {
        self.0.truncate(len.div_ceil(64));
        if !len.is_multiple_of(64)
            && let Some(last) = self.0.get_mut(len / 64)
        {
            *last &= (1u64 << (len % 64)) - 1;
        }
    }

    fn invalidate(&mut self, mut overlaps: impl FnMut(usize) -> bool) {
        for (i, word) in self.0.iter_mut().enumerate() {
            let mut remaining = *word;
            while remaining != 0 {
                let bit = remaining.trailing_zeros() as usize;
                remaining &= remaining - 1;
                if overlaps(i * 64 + bit) {
                    *word &= !(1u64 << bit);
                }
            }
        }
    }
}

/// A load a store makes answerable by its value: `(load kind, inputs,
/// representation, value)`. A field store's value answers a tagged read of
/// the same field of the same object, and its untagged int32 an int32
/// read; a context-slot store answers a read of the same slot.
type ForwardedLoad<'a> = (Kind, &'a [NodeId], Repr, NodeId);

fn forwarded(graph: &Graph, node: NodeId) -> SmallVec<[ForwardedLoad<'_>; 2]> {
    let data = graph.node(node);
    let mut out = SmallVec::new();
    match data.kind {
        Kind::StoreDoubleOwnField { field, atom, .. } => {
            for double_only in [false, true] {
                out.push((
                    Kind::LoadNumberOwnField {
                        field,
                        atom,
                        double_only,
                    },
                    &data.inputs[..1],
                    Repr::Float64,
                    data.inputs[1],
                ));
            }
        }
        Kind::StoreOwnField { field, atom, .. } => {
            let (object, value) = (&data.inputs[..1], data.inputs[1]);
            let load = Kind::LoadOwnField { field, atom };
            if graph.node(value).repr == Repr::Tagged {
                out.push((load.clone(), object, Repr::Tagged, value));
            }
            let stored = graph.node(value);
            if stored.kind == Kind::Int32ToTagged
                && graph.node(stored.inputs[0]).repr == Repr::Int32
            {
                out.push((load, object, Repr::Int32, stored.inputs[0]));
            }
        }
        Kind::StoreContextSlot(offset) => {
            let (base, value) = (&data.inputs[..1], data.inputs[1]);
            if graph.node(value).repr == Repr::Tagged {
                out.push((Kind::LoadContextSlot(offset), base, Repr::Tagged, value));
            }
        }
        Kind::StoreElement(element) => {
            use JitElementRepr as E;
            // Typed stores that narrow, clamp or reinterpret the sign
            // cannot forward the original value. In particular a Uint32
            // load may still need to exit for a negative Int32 operand.
            let (load, repr) = match element {
                E::Boxed => (
                    Kind::LoadPresentElement { exact_int32: false },
                    Repr::Tagged,
                ),
                E::Int32 | E::PackedInt32 => (Kind::LoadElement(element), Repr::Int32),
                E::Float64 => (Kind::LoadElement(element), Repr::Float64),
                _ => return out,
            };
            let value = data.inputs[2];
            if graph.node(value).repr == repr {
                out.push((load, &data.inputs[..2], repr, value));
            }
        }
        _ => {}
    }
    out
}

/// Whether `kind` may stand for another node of the same operation and
/// inputs, or be replaced by one.
fn reusable(graph: &Graph, node: NodeId, effects: &effects::Effects) -> bool {
    let data = graph.node(node);
    match data.kind {
        Kind::Phi
        | Kind::InitialRegister(_)
        | Kind::LoadBackedgeFuel
        | Kind::DecrementBackedgeFuel
        | Kind::StoreBackedgeFuel
        | Kind::Generic { .. }
        | Kind::VirtualObject { .. }
        | Kind::VirtualClosure { .. }
        | Kind::AllocationProjection(_)
        | Kind::NativeLeaf(_)
        | Kind::CheckDependencies
        | Kind::CheckStableShapes(_)
        | Kind::CheckFieldTypes(_)
        | Kind::CheckContextSlot { .. }
        | Kind::CheckClosureContext(_) => return false,
        _ => {}
    }
    let properties = data.kind.properties();
    effects.writes.is_empty()
        && !properties.call
        && !properties.lazy_deopt
        && !properties.can_throw
        && !properties.may_collect
        && (data.repr != Repr::None || effects.guard)
}

/// The heaps the nodes of `block` write.
fn block_writes(graph: &Graph, block: BlockId) -> HeapSet {
    let mut writes = HeapSet::default();
    let data = graph.block(block);
    for &node in data.body.iter().chain(data.control.iter()) {
        for heap in effects::clobberize(&graph.node(node).kind).writes {
            writes.add(heap);
            if heap == AbstractHeap::World {
                return writes;
            }
        }
    }
    writes
}

/// Only blocks that write memory own a heap set. All path walks reuse the
/// same marks and traversal stack, including walks that stop at World.
struct BlockClobbers {
    indices: Vec<u32>,
    sets: Vec<HeapSet>,
    marks: Vec<u32>,
    epoch: u32,
    pending: Vec<BlockId>,
}

impl BlockClobbers {
    fn new(graph: &Graph, layout: &[BlockId]) -> Self {
        let mut indices = vec![u32::MAX; graph.blocks.len()];
        let mut sets = Vec::new();
        for &block in layout {
            let writes = block_writes(graph, block);
            if !writes.is_empty() {
                indices[block.0 as usize] = sets.len() as u32;
                sets.push(writes);
            }
        }
        Self {
            indices,
            sets,
            marks: vec![0; graph.blocks.len()],
            epoch: 0,
            pending: Vec::new(),
        }
    }

    fn writes(&self, block: BlockId) -> Option<&HeapSet> {
        self.sets.get(self.indices[block.0 as usize] as usize)
    }

    /// The writes of every intervening block, including the destination
    /// when a path returns to it.
    fn entry_kills(&mut self, graph: &Graph, dominator: BlockId, block: BlockId) -> HeapSet {
        let mut kills = HeapSet::default();
        let predecessors = &graph.block(block).predecessors;
        if predecessors.as_slice() == [dominator] {
            return kills;
        }
        self.epoch = self.epoch.wrapping_add(1);
        if self.epoch == 0 {
            self.marks.fill(0);
            self.epoch = 1;
        }
        self.pending.clear();
        self.pending
            .extend(predecessors.iter().copied().filter(|&p| p != dominator));
        while let Some(current) = self.pending.pop() {
            let mark = &mut self.marks[current.0 as usize];
            if *mark == self.epoch {
                continue;
            }
            *mark = self.epoch;
            if let Some(set) = self.writes(current) {
                for heap in set.iter() {
                    kills.add(heap);
                    if heap == AbstractHeap::World {
                        return kills;
                    }
                }
            }
            if current != block {
                self.pending.extend(
                    graph
                        .block(current)
                        .predecessors
                        .iter()
                        .copied()
                        .filter(|&p| p != dominator),
                );
            }
        }
        kills
    }
}

/// Replace every node of `layout` a dominating equivalent makes redundant.
/// Returns how many nodes left the graph.
pub(crate) fn eliminate(
    graph: &mut Graph,
    layout: &[BlockId],
    sources: Option<(&JitCompileSnapshot, &[Arc<JitCompileSnapshot>])>,
) -> usize {
    let dominators = Dominators::compute(graph, layout);
    let mut first_child = vec![u32::MAX; graph.blocks.len()];
    let mut next_sibling = vec![u32::MAX; graph.blocks.len()];
    let mut roots = Vec::new();
    for &block in layout {
        match dominators.immediate(block) {
            Some(parent) => {
                // Prepending gives the reverse layout order the work stack
                // needs to enter siblings in layout order.
                next_sibling[block.0 as usize] = first_child[parent.0 as usize];
                first_child[parent.0 as usize] = block.0;
            }
            None if dominators.reachable(block) => roots.push(block),
            None => {}
        }
    }
    let mut removed_checks = 0;
    let mut clobbers = BlockClobbers::new(graph, layout);
    let mut entries: Vec<Entry> = Vec::new();
    let mut loads: Vec<Kind> = Vec::new();
    let mut live_reads = LiveReads::default();
    let mut index: FxHashMap<Key, SmallVec<[usize; 2]>> = FxHashMap::default();
    let mut replaced: FxHashMap<NodeId, NodeId> = FxHashMap::default();
    let mut undo: Vec<usize> = Vec::new();
    // Depth-first over the tree; each frame undoes its block's changes to
    // the table before its siblings run.
    enum Step {
        Enter(BlockId, Option<BlockId>),
        Leave { added: usize, undo_from: usize },
    }
    let mut stack: Vec<Step> = roots
        .iter()
        .rev()
        .map(|&root| Step::Enter(root, None))
        .collect();
    while let Some(step) = stack.pop() {
        match step {
            Step::Leave { added, undo_from } => {
                live_reads.truncate(added);
                for slot in undo.drain(undo_from..) {
                    entries[slot].live = true;
                    live_reads.insert(slot);
                }
                while entries.len() > added {
                    let removed = entries.pop().expect("an added entry");
                    if let Some(i) = removed.load {
                        debug_assert_eq!(i + 1, loads.len());
                        loads.pop();
                    }
                    let std::collections::hash_map::Entry::Occupied(mut entry) =
                        index.entry(removed.key)
                    else {
                        unreachable!("a live entry owns its index");
                    };
                    let slots = entry.get_mut();
                    debug_assert_eq!(slots.last(), Some(&entries.len()));
                    slots.pop();
                    if slots.is_empty() {
                        entry.remove();
                    }
                }
            }
            Step::Enter(block, parent) => {
                let added = entries.len();
                let undo_from = undo.len();
                let mut kill = |graph: &Graph,
                                entries: &mut [Entry],
                                live_reads: &mut LiveReads,
                                loads: &[Kind],
                                heaps: &HeapSet,
                                slots: SlotWrites| {
                    if heaps.is_empty() {
                        return;
                    }
                    live_reads.invalidate(|slot| {
                        let entry = &mut entries[slot];
                        debug_assert!(entry.live && !entry.reads.is_empty());
                        let killed = entry.reads.iter().any(|&read| {
                            heaps.overlaps(read)
                                && !(read == AbstractHeap::Elements
                                    && slots.disjoint(
                                        graph,
                                        entry.kind(graph, loads),
                                        &entry.key.1,
                                    ))
                        });
                        if killed {
                            entry.live = false;
                            if slot < added {
                                undo.push(slot);
                            }
                        }
                        killed
                    });
                };
                if let Some(parent) = parent {
                    let kills = clobbers.entry_kills(graph, parent, block);
                    kill(
                        graph,
                        &mut entries,
                        &mut live_reads,
                        &loads,
                        &kills,
                        SlotWrites::Unknown,
                    );
                } else if graph.block(block).is_loop
                    && let Some(writes) = clobbers.writes(block)
                {
                    kill(
                        graph,
                        &mut entries,
                        &mut live_reads,
                        &loads,
                        writes,
                        SlotWrites::Unknown,
                    );
                }
                let mut body = std::mem::take(&mut graph.block_mut(block).body);
                body.retain(|&node| {
                    if !replaced.is_empty() {
                        for input in &mut graph.node_mut(node).inputs {
                            if let Some(&replacement) = replaced.get(input) {
                                *input = replacement;
                            }
                        }
                    }
                    let effects = effects::clobberize(&graph.node(node).kind);
                    if reusable(graph, node, &effects) {
                        let data = graph.node(node);
                        let semantic =
                            sources.and_then(|sources| source_read(graph, node, sources));
                        let key = key(graph, node, semantic);
                        // A checked read has already rejected holes. Its entry
                        // is killed by exactly the same writes as the guard.
                        if data.kind == Kind::CheckElementPresent
                            && [Repr::Tagged, Repr::Int32].into_iter().any(|repr| {
                                let read = Kind::LoadPresentElement {
                                    exact_int32: repr == Repr::Int32,
                                };
                                let key =
                                    (std::mem::discriminant(&read), data.inputs.clone(), repr, 0);
                                index.get(&key).is_some_and(|slots| {
                                    slots.iter().rev().any(|&i| entries[i].live)
                                })
                            })
                        {
                            removed_checks += 1;
                            return false;
                        }
                        let found = index.get(&key).and_then(|slots| {
                            if let Some(required) = checked_index(graph, node) {
                                // CheckBounds reads only immutable SSA words, so
                                // its last dominating entry cannot be clobbered.
                                let prior = &entries[*slots.last()?];
                                return (checked_index(graph, prior.node)? >= required)
                                    .then_some(prior);
                            }
                            slots
                                .iter()
                                .rev()
                                .map(|&slot| &entries[slot])
                                .find(|entry| {
                                    entry.live
                                        && entry.semantic == semantic
                                        && (semantic.is_some()
                                            || entry.kind(graph, &loads) == &data.kind)
                                })
                        });
                        if let Some(entry) = found {
                            replaced.insert(node, entry.node);
                            return false;
                        }
                        if !effects.reads.is_empty() {
                            live_reads.insert(entries.len());
                        }
                        index.entry(key.clone()).or_default().push(entries.len());
                        entries.push(Entry {
                            node,
                            load: None,
                            semantic,
                            key,
                            reads: effects.reads,
                            live: true,
                        });
                    } else if !effects.writes.is_empty() {
                        let mut heaps = HeapSet::default();
                        for heap in effects.writes {
                            heaps.add(heap);
                        }
                        let mut slots = SlotWrites::default();
                        if matches!(graph.node(node).kind, Kind::StoreElement(_)) {
                            slots.record(graph, node);
                        }
                        kill(graph, &mut entries, &mut live_reads, &loads, &heaps, slots);
                        // What the store wrote is what the same word reads
                        // until the next overlapping write.
                        for (load, inputs, repr, value) in forwarded(graph, node) {
                            let reads = effects::clobberize(&load).reads;
                            let key: Key = (
                                std::mem::discriminant(&load),
                                SmallVec::from_slice(inputs),
                                repr,
                                0,
                            );
                            index.entry(key.clone()).or_default().push(entries.len());
                            if !reads.is_empty() {
                                live_reads.insert(entries.len());
                            }
                            entries.push(Entry {
                                node: value,
                                load: Some(loads.len()),
                                semantic: None,
                                key,
                                reads,
                                live: true,
                            });
                            loads.push(load);
                        }
                    }
                    true
                });
                graph.block_mut(block).body = body;
                // Controls cannot provide new facts. The final rewrite
                // visits them together with phi operands and frame states.
                stack.push(Step::Leave { added, undo_from });
                let mut child = first_child[block.0 as usize];
                while child != u32::MAX {
                    stack.push(Step::Enter(BlockId(child), Some(block)));
                    child = next_sibling[child as usize];
                }
            }
        }
    }
    rewrite_uses(graph, layout, &replaced);
    replaced.len() + removed_checks
}

pub(super) fn rewrite_uses(
    graph: &mut Graph,
    layout: &[BlockId],
    replaced: &FxHashMap<NodeId, NodeId>,
) {
    if replaced.is_empty() {
        return;
    }
    // A replacement may itself have been replaced by a dominating node.
    let resolve = |mut node: NodeId| {
        while let Some(&next) = replaced.get(&node) {
            node = next;
        }
        node
    };
    for &block in layout {
        let data = &graph.blocks[block.0 as usize];
        for node in data
            .phis
            .iter()
            .chain(&data.body)
            .chain(data.control.iter())
        {
            for input in &mut graph.nodes[node.0 as usize].inputs {
                *input = resolve(*input);
            }
        }
    }
    for state in &mut graph.frame_states {
        state.for_each_value_mut(|value| *value = resolve(*value));
    }
    for node in &mut graph.nodes {
        if node.kind.is_virtual_recipe() {
            for input in &mut node.inputs {
                *input = resolve(*input);
            }
        }
    }
}

#[cfg(test)]
#[path = "redundancy_tests.rs"]
mod tests;
