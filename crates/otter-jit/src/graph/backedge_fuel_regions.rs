//! One register countdown across nested optimized loops.
//!
//! Individual-loop fuel placement gives the typed loop specializers a
//! countdown to decrement by their batch size. After specialization, an
//! enclosing natural loop can feed those countdowns directly. The hot
//! entry and exit of an inner loop then carry an ordinary SSA value.
//!
//! # Contents
//! - [`carry_nested`] — select regions and replace their fuel placements.
//!
//! # Invariants
//! - The region owns whole existing countdowns and is entered at its
//!   header, including from OSR. The shared cell remains the contract at
//!   calls that can observe fuel and at normal exits.
//! - Only a path that may have decremented since publication writes back.
//!   A later backedge uses the shared value after a possible observer.
//! - Every backedge keeps its poll and its original decrement amount.
//!   Countdown values are untagged across helper calls and moving GC.
//! - A speculative eager exit may leave one partial batch uncharged, as
//!   for an individual carried loop.
//!
//! # See also
//! - [`super::backedge_fuel`] — placement for individual loops and the
//!   interrupt-safe publication boundary.

use std::cmp::Reverse;

use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;

use super::backedge_fuel::{place, place_on_exit, uses_shared_fuel};
use super::builder::LoopHeader;
use super::dominators::successors;
use super::ir::{BlockId, Graph, Kind, NodeId, Repr};
use super::licm::loop_body;

pub(super) fn carry_nested(graph: &mut Graph, layout: &mut Vec<BlockId>, headers: &[LoopHeader]) {
    if headers.len() < 2 {
        return;
    }
    let mut carried = false;
    let mut outer = SmallVec::<[BlockId; 4]>::new();
    for header in headers {
        let header = header.block;
        for &pred in &graph.block(header).predecessors {
            let Some(control) = graph.block(pred).control else {
                continue;
            };
            let node = graph.node(control);
            if node.kind == Kind::JumpLoop(header) {
                if !node.inputs.is_empty() {
                    carried = true;
                } else if outer.last() != Some(&header) {
                    outer.push(header);
                }
            }
        }
    }
    if !carried {
        return;
    }
    let mut candidates: Vec<_> = outer
        .into_iter()
        .map(|header| (header, loop_body(graph, header)))
        .collect();
    candidates.sort_unstable_by_key(|(header, body)| (Reverse(body.len()), *header));
    let mut covered = FxHashSet::default();
    for (header, body) in candidates {
        if !covered.is_disjoint(&body) {
            continue;
        }
        if let Some(mut region) = Region::plan(graph, layout, header, &body) {
            region.mark_publications();
            region.mark_demands(graph);
            region.rewrite(graph, layout, header);
            covered.extend(body);
        }
    }
}

struct Region {
    blocks: Vec<FuelBlock>,
    indices: FxHashMap<BlockId, usize>,
}

struct FuelBlock {
    block: BlockId,
    control: NodeId,
    successors: SmallVec<[BlockId; 2]>,
    first_observer: Option<NodeId>,
    backedge: bool,
    decrement: Option<NodeId>,
    phi: Option<NodeId>,
    dirty_in: bool,
    needs_in: bool,
    needs_out: bool,
    value_in: Option<NodeId>,
    value_out: Option<NodeId>,
}

impl FuelBlock {
    fn dirty_out(&self) -> bool {
        self.backedge || (self.dirty_in && self.first_observer.is_none())
    }
}

impl Region {
    fn plan(
        graph: &Graph,
        layout: &[BlockId],
        header: BlockId,
        body: &FxHashSet<BlockId>,
    ) -> Option<Self> {
        // The surrounding loop must own a complete nested countdown.
        if !body.iter().any(|&block| {
            graph.block(block).control.is_some_and(|control| {
                let node = graph.node(control);
                matches!(node.kind, Kind::JumpLoop(target) if target != header)
                    && !node.inputs.is_empty()
            })
        }) {
            return None;
        }
        let mut indices = FxHashMap::default();
        let mut counters = FxHashMap::default();
        let mut blocks = Vec::with_capacity(body.len());
        for &block in layout.iter().filter(|block| body.contains(block)) {
            let data = graph.block(block);
            if data.predecessors.is_empty()
                || (block != header && data.predecessors.iter().any(|pred| !body.contains(pred)))
            {
                return None;
            }
            let control = data.control?;
            let node = graph.node(control);
            let backedge = matches!(node.kind, Kind::JumpLoop(_));
            let decrement = node.inputs.first().copied().filter(|_| backedge);
            if let Kind::JumpLoop(target) = node.kind {
                if !body.contains(&target) {
                    return None;
                }
                if let Some(decrement) = decrement {
                    let step = graph.node(decrement);
                    let counter = *step.inputs.first()?;
                    if step.kind != Kind::DecrementBackedgeFuel
                        || step.block != Some(block)
                        || !graph.block(target).phis.contains(&counter)
                    {
                        return None;
                    }
                    counters.insert(target, counter);
                }
            }
            let successors = successors(graph, block);
            if matches!(successors.as_slice(), [a, b] if a == b) {
                return None;
            }
            let first_observer = data.body.iter().copied().find(|&id| {
                let node = graph.node(id);
                !matches!(node.kind, Kind::LoadBackedgeFuel | Kind::StoreBackedgeFuel)
                    && (uses_shared_fuel(&node.kind) || node.lazy.is_some())
            });
            indices.insert(block, blocks.len());
            blocks.push(FuelBlock {
                block,
                control,
                successors,
                first_observer,
                backedge,
                decrement,
                phi: None,
                dirty_in: false,
                needs_in: false,
                needs_out: false,
                value_in: None,
                value_out: None,
            });
        }
        if blocks.len() != body.len()
            || !graph
                .block(header)
                .predecessors
                .iter()
                .any(|pred| !body.contains(pred))
        {
            return None;
        }
        for (&block, &phi) in &counters {
            blocks[indices[&block]].phi = Some(phi);
        }
        // Every old entry load and exit store must travel with the phi it
        // belongs to. A neighbouring loop can still read its own cell.
        let mut owned_loads = FxHashSet::default();
        for &block in layout {
            let data = graph.block(block);
            for &phi in &data.phis {
                let node = graph.node(phi);
                if node.repr != Repr::Word {
                    continue;
                }
                let owned = counters.get(&block) == Some(&phi);
                for &input in &node.inputs {
                    let input_node = graph.node(input);
                    if input_node.kind == Kind::LoadBackedgeFuel {
                        if owned != input_node.block.is_some_and(|block| body.contains(&block)) {
                            return None;
                        }
                        if owned {
                            owned_loads.insert(input);
                        }
                    }
                }
            }
            for &id in &data.body {
                let node = graph.node(id);
                if node.kind == Kind::StoreBackedgeFuel {
                    let input = *node.inputs.first()?;
                    let origin = graph.node(input).block?;
                    if (counters.get(&origin) == Some(&input)) != body.contains(&block) {
                        return None;
                    }
                }
            }
        }
        for block in &blocks {
            if graph.block(block.block).body.iter().any(|id| {
                graph.node(*id).kind == Kind::LoadBackedgeFuel && !owned_loads.contains(id)
            }) {
                return None;
            }
        }
        Some(Self { blocks, indices })
    }

    /// Propagate a possible local decrement up to the next fuel observer.
    fn mark_publications(&mut self) {
        let mut work: Vec<_> = self
            .blocks
            .iter()
            .enumerate()
            .filter_map(|(index, block)| block.backedge.then_some(index))
            .collect();
        while let Some(index) = work.pop() {
            for successor in self.blocks[index].successors.clone() {
                let Some(&index) = self.indices.get(&successor) else {
                    continue;
                };
                let block = &mut self.blocks[index];
                if !block.dirty_in {
                    block.dirty_in = true;
                    if block.first_observer.is_none() && !block.backedge {
                        work.push(index);
                    }
                }
            }
        }
    }

    /// Only read shared fuel after an observer where the continuation
    /// reaches a poll or a publication before the next observer.
    fn mark_demands(&mut self, graph: &Graph) {
        let mut work = Vec::new();
        for block in &mut self.blocks {
            let exits = block
                .successors
                .iter()
                .any(|target| !self.indices.contains_key(target));
            block.needs_out = block.backedge || (exits && block.dirty_out());
            block.needs_in = if block.first_observer.is_some() {
                block.dirty_in
            } else {
                block.needs_out
            };
            if block.needs_in {
                work.push(block.block);
            }
        }
        while let Some(block) = work.pop() {
            for pred in &graph.block(block).predecessors {
                let Some(&index) = self.indices.get(pred) else {
                    continue;
                };
                let pred = &mut self.blocks[index];
                pred.needs_out = true;
                if !pred.needs_in && pred.first_observer.is_none() {
                    pred.needs_in = true;
                    work.push(pred.block);
                }
            }
        }
    }

    fn rewrite(&mut self, graph: &mut Graph, layout: &mut Vec<BlockId>, header: BlockId) {
        graph.origin = 0;
        for block in &mut self.blocks {
            let mut body = std::mem::take(&mut graph.block_mut(block.block).body);
            body.retain(|&id| {
                block.decrement != Some(id)
                    && !matches!(
                        graph.node(id).kind,
                        Kind::LoadBackedgeFuel | Kind::StoreBackedgeFuel
                    )
            });
            graph.block_mut(block.block).body = body;
            graph.position = graph.node(block.control).pc;
            if block.needs_in && graph.block(block.block).predecessors.len() > 1 {
                let phi = *block.phi.get_or_insert_with(|| {
                    let phi = graph.add_node(Kind::Phi, &[], Repr::Word);
                    graph.node_mut(phi).block = Some(block.block);
                    graph.block_mut(block.block).phis.push(phi);
                    phi
                });
                block.value_in = Some(phi);
            } else if let Some(phi) = block.phi.take() {
                graph.block_mut(block.block).phis.retain(|&id| id != phi);
            }
            let reload = if block.needs_out && block.first_observer.is_some() {
                let load = graph.add_node(Kind::LoadBackedgeFuel, &[], Repr::Word);
                // The block has no intervening readers of its private
                // value. Reload at the end, after all fuel observers.
                place(graph, block.block, load, false);
                Some(load)
            } else {
                None
            };
            if block.backedge {
                let decrement = *block.decrement.get_or_insert_with(|| {
                    let decrement = graph.add_node(Kind::DecrementBackedgeFuel, &[], Repr::Word);
                    graph.node_mut(block.control).inputs.push(decrement);
                    decrement
                });
                place(graph, block.block, decrement, false);
                if let Some(reload) = reload {
                    set_decrement_input(graph, decrement, reload);
                }
                block.value_out = Some(decrement);
            } else if block.needs_out {
                block.value_out = reload.or(block.value_in);
            }
        }

        let mut entries = FxHashMap::default();
        if self.blocks[self.indices[&header]].needs_in {
            graph.position = graph.node(self.blocks[self.indices[&header]].control).pc;
            for pred in graph.block(header).predecessors.clone() {
                if !self.indices.contains_key(&pred) {
                    let load = graph.add_node(Kind::LoadBackedgeFuel, &[], Repr::Word);
                    place(graph, pred, load, false);
                    entries.insert(pred, load);
                }
            }
        }
        self.forward_values(graph, &entries);
        for block in &self.blocks {
            if let Some(phi) = block.phi {
                let inputs = graph
                    .block(block.block)
                    .predecessors
                    .iter()
                    .map(|pred| self.outgoing(pred, &entries))
                    .collect();
                graph.node_mut(phi).inputs = inputs;
            }
            let mut value_in = block.value_in;
            if block.needs_in && value_in.is_none() {
                let pred = graph.block(block.block).predecessors[0];
                value_in = Some(self.outgoing(&pred, &entries));
            }
            if let Some(decrement) = block.decrement
                && block.first_observer.is_none()
            {
                set_decrement_input(graph, decrement, value_in.expect("a back edge needs fuel"));
            }
            if let Some(observer) = block.first_observer
                && block.dirty_in
            {
                graph.position = graph.node(observer).pc;
                let input = value_in.expect("an observer needs the carried fuel");
                let store = graph.add_node(Kind::StoreBackedgeFuel, &[input], Repr::None);
                let body = &mut graph.block_mut(block.block).body;
                let position = body
                    .iter()
                    .position(|&id| id == observer)
                    .expect("placed observer");
                body.insert(position, store);
                graph.node_mut(store).block = Some(block.block);
            }
            for &target in &block.successors {
                if block.dirty_out() && !self.indices.contains_key(&target) {
                    graph.position = graph.node(block.control).pc;
                    let input = block.value_out.expect("an exit needs the carried fuel");
                    let store = graph.add_node(Kind::StoreBackedgeFuel, &[input], Repr::None);
                    place_on_exit(graph, layout, block.block, target, store);
                }
            }
        }
    }

    /// Every as-yet undefined live output forwards one predecessor. A
    /// chain ends at an entry load, a join, a reload, or a decrement.
    fn forward_values(&mut self, graph: &Graph, entries: &FxHashMap<BlockId, NodeId>) {
        let mut path = Vec::new();
        for start in 0..self.blocks.len() {
            let mut index = start;
            while self.blocks[index].needs_out && self.blocks[index].value_out.is_none() {
                path.push(index);
                let pred = graph.block(self.blocks[index].block).predecessors[0];
                if let Some(&next) = self.indices.get(&pred) {
                    index = next;
                } else {
                    self.blocks[index].value_out = Some(entries[&pred]);
                }
            }
            for pending in path.drain(..) {
                self.blocks[pending].value_out = self.blocks[index].value_out;
            }
        }
    }

    fn outgoing(&self, block: &BlockId, entries: &FxHashMap<BlockId, NodeId>) -> NodeId {
        if let Some(&index) = self.indices.get(block) {
            self.blocks[index]
                .value_out
                .expect("predecessor provides demanded fuel")
        } else {
            entries[block]
        }
    }
}

fn set_decrement_input(graph: &mut Graph, decrement: NodeId, input: NodeId) {
    let inputs = &mut graph.node_mut(decrement).inputs;
    if inputs.is_empty() {
        inputs.push(input);
    } else {
        inputs[0] = input;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::{
        backedge_fuel,
        ir::{BranchKind, FrameStateId},
    };

    struct Fixture {
        graph: Graph,
        layout: Vec<BlockId>,
        headers: [LoopHeader; 2],
        outer: BlockId,
        inner: BlockId,
        observer: BlockId,
        done: BlockId,
        inner_poll: NodeId,
        outer_poll: NodeId,
        first_call: NodeId,
        second_call: NodeId,
        step: NodeId,
    }

    fn fixture(osr_skips_outer_header: bool) -> Fixture {
        let mut graph = Graph::default();
        let layout: Vec<_> = (0..8).map(|_| graph.new_block()).collect();
        let [
            entry,
            osr,
            outer,
            inner,
            inner_latch,
            observer,
            outer_latch,
            done,
        ] = layout[..]
        else {
            unreachable!()
        };
        let choice = graph.constant(Kind::ConstTagged(otter_vm::Value::UNDEFINED.to_bits()));
        let branch = |if_true, if_false| Kind::Branch {
            kind: BranchKind::Truthy,
            if_true,
            if_false,
        };
        let osr_target = if osr_skips_outer_header { inner } else { outer };
        let mut control = |block, kind, inputs: &[NodeId]| {
            let id = graph.add_node(kind, inputs, Repr::None);
            graph.node_mut(id).block = Some(block);
            graph.block_mut(block).control = Some(id);
            id
        };
        control(entry, Kind::Jump(outer), &[]);
        control(osr, Kind::Jump(osr_target), &[]);
        control(outer, branch(inner, done), &[choice]);
        control(inner, branch(inner_latch, observer), &[choice]);
        let inner_poll = control(inner_latch, Kind::JumpLoop(inner), &[]);
        control(observer, branch(outer_latch, done), &[choice]);
        let outer_poll = control(outer_latch, Kind::JumpLoop(outer), &[]);
        control(done, Kind::Return, &[choice]);
        for &block in &layout {
            for target in successors(&graph, block) {
                graph.block_mut(target).predecessors.push(block);
            }
        }
        let mut call = || {
            let node = graph.add_node(
                Kind::Generic {
                    pc: 0,
                    registers: Box::new([]),
                },
                &[],
                Repr::Tagged,
            );
            place(&mut graph, observer, node, false);
            node
        };
        let first_call = call();
        let second_call = call();
        let headers = [outer, inner].map(|block| LoopHeader {
            block,
            state: FrameStateId(0),
            phis: Vec::new(),
            speculate: false,
            hoist: false,
            exit_reasons: SmallVec::new(),
        });
        let mut fixture = Fixture {
            graph,
            layout,
            headers,
            outer,
            inner,
            observer,
            done,
            inner_poll,
            outer_poll,
            first_call,
            second_call,
            step: choice,
        };
        backedge_fuel::carry_in_registers(
            &mut fixture.graph,
            &mut fixture.layout,
            &fixture.headers,
        );
        let decrement = fixture.graph.node(inner_poll).inputs[0];
        fixture.step = fixture.graph.constant(Kind::ConstInt32(16));
        fixture.graph.node_mut(decrement).inputs.push(fixture.step);
        fixture
    }

    #[test]
    fn nested_countdown_flows_through_exits_and_reloads_after_reentry() {
        let Fixture {
            mut graph,
            mut layout,
            headers,
            outer,
            inner,
            observer,
            done,
            inner_poll,
            outer_poll,
            first_call,
            second_call,
            step,
        } = fixture(false);
        carry_nested(&mut graph, &mut layout, &headers);

        let outer_phi = graph.block(outer).phis[0];
        let inner_phi = graph.block(inner).phis[0];
        let inner_decrement = graph.node(inner_poll).inputs[0];
        assert_eq!(
            graph.node(inner_decrement).inputs.as_slice(),
            [inner_phi, step]
        );
        assert_eq!(
            graph.node(inner_phi).inputs.as_slice(),
            [outer_phi, inner_decrement]
        );
        assert!(graph.block(outer).body.is_empty());

        let &[publish, first, second, reload] = graph.block(observer).body.as_slice() else {
            panic!("expected one publication and reload across both calls");
        };
        assert_eq!((first, second), (first_call, second_call));
        assert_eq!(graph.node(publish).kind, Kind::StoreBackedgeFuel);
        assert_eq!(graph.node(publish).inputs.as_slice(), [inner_phi]);
        assert_eq!(graph.node(reload).kind, Kind::LoadBackedgeFuel);
        let outer_decrement = graph.node(outer_poll).inputs[0];
        assert_eq!(graph.node(outer_decrement).inputs.as_slice(), [reload]);
        let [entry, osr, backedge] = graph.node(outer_phi).inputs.as_slice() else {
            panic!("expected a load from each entry and the carried back edge");
        };
        assert_eq!(graph.node(*entry).kind, Kind::LoadBackedgeFuel);
        assert_eq!(graph.node(*osr).kind, Kind::LoadBackedgeFuel);
        assert_eq!(*backedge, outer_decrement);

        let [landing, clean_exit] = graph.block(done).predecessors.as_slice() else {
            panic!("expected published and clean exit edges");
        };
        assert_eq!(*clean_exit, observer);
        assert_eq!(graph.block(*landing).predecessors.as_slice(), [outer]);
        let exit_store = graph.block(*landing).body[0];
        assert_eq!(graph.node(exit_store).kind, Kind::StoreBackedgeFuel);
        assert_eq!(graph.node(exit_store).inputs.as_slice(), [outer_phi]);
    }

    #[test]
    fn osr_bypassing_the_outer_header_keeps_local_countdowns() {
        let Fixture {
            mut graph,
            mut layout,
            headers,
            observer,
            outer_poll,
            ..
        } = fixture(true);
        let original_layout = layout.clone();
        let original_observer = graph.block(observer).body.clone();
        carry_nested(&mut graph, &mut layout, &headers);
        assert_eq!(layout, original_layout);
        assert_eq!(graph.block(observer).body, original_observer);
        assert!(graph.node(outer_poll).inputs.is_empty());
    }
}
