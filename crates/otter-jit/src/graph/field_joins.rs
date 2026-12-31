//! Forward own fields and context slots across merged paths of completed stores.
//!
//! # Contents
//! - `forward_own_fields` and `forward_context_slots` rewrite tagged loads.
//! - `Search` proves a value for each predecessor and records any required phis.
//!
//! # Invariants
//! - A proof follows the same field or context slot through completed
//!   stores. Context phis select the receiver corresponding to each edge;
//!   OSR reads the slot from the interpreter's incoming context.
//! - Overlapping writes stop a search. The load's existing receiver/dependency
//!   guards stay in place. No new memory access or speculation is introduced.
//! - Only an incoming context is read on an external edge. Other receiver
//!   definitions stop the search. Unresolved cycles and clobbers decline.
//! - Phis carry tagged values through the normal allocator and frame states.
//!
//! # See also
//! - `super::redundancy` handles dominating definitions.
//! - `super::effects` owns the overlapping-write relation.

use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;

use super::effects::{AbstractHeap, HeapSet, clobberize};
use super::ir::{BlockId, Graph, Kind, NodeId, Repr};
use otter_vm::object::FieldLocation;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Field {
    receiver: NodeId,
    address: Address,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Address {
    Own { bank: FieldLocation, atom: u32 },
    Context(i32),
}

impl Address {
    fn heap(self) -> AbstractHeap {
        match self {
            Self::Own { atom, .. } => AbstractHeap::Field(atom),
            Self::Context(offset) => AbstractHeap::ContextSlot(offset),
        }
    }

    fn is_context(self) -> bool {
        matches!(self, Self::Context(_))
    }
}

impl Field {
    fn read(node: &super::ir::Node) -> Option<Self> {
        if node.repr != Repr::Tagged {
            return None;
        }
        let address = match node.kind {
            Kind::LoadOwnField { field, atom } => Address::Own { bank: field, atom },
            Kind::LoadContextSlot(offset) => Address::Context(offset),
            _ => return None,
        };
        Some(Self {
            receiver: node.inputs[0],
            address,
        })
    }

    fn written(graph: &Graph, node: &super::ir::Node) -> Option<(Self, NodeId)> {
        let address = match node.kind {
            Kind::StoreOwnField { field, atom, .. } => Address::Own { bank: field, atom },
            Kind::StoreContextSlot(offset) => Address::Context(offset),
            _ => return None,
        };
        let value = node.inputs[1];
        (graph.node(value).repr == Repr::Tagged).then_some((
            Self {
                receiver: node.inputs[0],
                address,
            },
            value,
        ))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Definition {
    StoreValue(NodeId),
    OsrLoad { receiver: NodeId, block: BlockId },
    Phi(usize),
}

struct Merge {
    block: BlockId,
    inputs: SmallVec<[Definition; 3]>,
}

struct Search<'a> {
    graph: &'a Graph,
    function_entry: BlockId,
    osr_entry: Option<BlockId>,
    /// The number of nodes/edges this one lookup can read.
    remaining: u16,
    /// An active query and an unavailable value both decline that path.
    exits: FxHashMap<(BlockId, Field), Option<Definition>>,
    merges: Vec<Merge>,
    found_store: bool,
}

impl Search<'_> {
    fn entry(&mut self, block: BlockId, field: Field) -> Option<Definition> {
        if block == self.function_entry || self.osr_entry == Some(block) {
            return None;
        }
        let receiver = self.graph.node(field.receiver);
        // A receiver computed here is a new definition on each visit. A
        // context phi is the already-established context from its edge.
        let incoming = if receiver.block == Some(block) {
            if receiver.kind != Kind::Phi || !field.address.is_context() {
                return None;
            }
            Some(receiver.inputs.as_slice())
        } else {
            None
        };
        let data = self.graph.block(block);
        self.remaining = self.remaining.checked_sub(1)?;
        let inputs: SmallVec<[Definition; 3]> = data
            .predecessors
            .iter()
            .enumerate()
            .map(|(index, &predecessor)| {
                let receiver = incoming.map_or(field.receiver, |inputs| inputs[index]);
                self.exit(predecessor, Field { receiver, ..field })
            })
            .collect::<Option<_>>()?;
        let first = *inputs.first()?;
        if inputs.iter().all(|&input| input == first) {
            return Some(first);
        }
        let index = self.merges.len();
        self.merges.push(Merge { block, inputs });
        Some(Definition::Phi(index))
    }

    fn exit(&mut self, block: BlockId, field: Field) -> Option<Definition> {
        if let Some(&answer) = self.exits.get(&(block, field)) {
            return answer;
        }
        self.exits.insert((block, field), None);
        let answer = self.prove_exit(block, field);
        self.exits.insert((block, field), answer);
        answer
    }

    fn prove_exit(&mut self, block: BlockId, field: Field) -> Option<Definition> {
        let data = self.graph.block(block);
        for &node in data.control.iter().chain(data.body.iter().rev()) {
            self.remaining = self.remaining.checked_sub(1)?;
            let node = self.graph.node(node);
            if let Some((written, value)) = Field::written(self.graph, node)
                && written == field
            {
                self.found_store = true;
                return Some(Definition::StoreValue(value));
            }
            if clobberize(&node.kind)
                .writes
                .iter()
                .any(|&heap| heap.overlaps(field.address.heap()))
            {
                return None;
            }
        }
        if self.osr_entry == Some(block)
            && field.address.is_context()
            && self.graph.node(field.receiver).block == Some(block)
            && matches!(
                self.graph.node(field.receiver).kind,
                Kind::InitialRegister(_)
            )
        {
            return Some(Definition::OsrLoad {
                receiver: field.receiver,
                block,
            });
        }
        self.entry(block, field)
    }
}

/// Promote a context read after merged stores before phi representation
/// selection, so numeric counters can remain unboxed across the back edge.
pub(super) fn forward_context_slots(
    graph: &mut Graph,
    layout: &[BlockId],
    osr_entry: Option<BlockId>,
) {
    forward(graph, layout, osr_entry, true);
}

/// Replace a guarded tagged load only when different incoming stores supply it.
pub(super) fn forward_own_fields(
    graph: &mut Graph,
    layout: &[BlockId],
    osr_entry: Option<BlockId>,
) {
    forward(graph, layout, osr_entry, false);
}

fn forward(graph: &mut Graph, layout: &[BlockId], osr_entry: Option<BlockId>, context: bool) {
    let Some(&function_entry) = layout.first() else {
        return;
    };
    let stored: FxHashSet<Address> = layout
        .iter()
        .flat_map(|&block| &graph.block(block).body)
        .filter_map(|&node| Field::written(graph, graph.node(node)).map(|(field, _)| field))
        .map(|field| field.address)
        .filter(|address| address.is_context() == context)
        .collect();
    if stored.is_empty() {
        return;
    }
    let mut replaced = FxHashMap::default();
    let mut osr_loads = FxHashMap::default();
    let mut joined = FxHashMap::default();
    let source = (graph.position, graph.origin);
    for &block in layout {
        let body = graph.block(block).body.clone();
        let mut writes = HeapSet::default();
        for load in body {
            let data = graph.node(load);
            let Some(field) = Field::read(data) else {
                for heap in clobberize(&data.kind).writes {
                    writes.add(heap);
                }
                continue;
            };
            if !stored.contains(&field.address) || writes.overlaps(field.address.heap()) {
                continue;
            }
            let mut search = Search {
                graph,
                function_entry,
                osr_entry,
                remaining: 128,
                exits: FxHashMap::default(),
                merges: Vec::new(),
                found_store: false,
            };
            let Some(Definition::Phi(index)) = search.entry(block, field) else {
                continue;
            };
            if !search.found_store {
                continue;
            }
            let merges = search.merges;
            let pc = data.pc;
            let origin = data.origin;
            let mut phis = Vec::with_capacity(merges.len());
            for merge in merges {
                let inputs: SmallVec<[NodeId; 3]> = merge
                    .inputs
                    .iter()
                    .map(|input| match *input {
                        Definition::StoreValue(node) => node,
                        Definition::Phi(index) => phis[index],
                        Definition::OsrLoad { receiver, block } => {
                            let Address::Context(offset) = field.address else {
                                unreachable!("only lexical slots can read the OSR context");
                            };
                            *osr_loads.entry((receiver, offset)).or_insert_with(|| {
                                graph.position = pc;
                                graph.origin = origin;
                                let load = graph.add_node(
                                    Kind::LoadContextSlot(offset),
                                    &[receiver],
                                    Repr::Tagged,
                                );
                                graph.node_mut(load).block = Some(block);
                                graph.block_mut(block).body.push(load);
                                load
                            })
                        }
                    })
                    .collect();
                let phi = *joined
                    .entry((merge.block, inputs))
                    .or_insert_with_key(|(_, inputs)| {
                        graph.position = pc;
                        graph.origin = origin;
                        let phi = graph.add_node(Kind::Phi, inputs, Repr::Tagged);
                        graph.node_mut(phi).block = Some(merge.block);
                        graph.block_mut(merge.block).phis.push(phi);
                        phi
                    });
                phis.push(phi);
            }
            replaced.insert(load, phis[index]);
        }
    }
    (graph.position, graph.origin) = source;
    if replaced.is_empty() {
        return;
    }
    for &block in layout {
        graph
            .block_mut(block)
            .body
            .retain(|node| !replaced.contains_key(node));
    }
    super::redundancy::rewrite_uses(graph, layout, &replaced);
}
