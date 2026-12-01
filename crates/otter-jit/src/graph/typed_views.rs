//! Reuse immutable typed-array element kinds across paths and loop iterations.
//!
//! # Contents
//! - Reuse a matching dominating check on the same tagged value.
//! - Carry fixed view eligibility and length through a parallel loop phi.
//!
//! # Invariants
//! - A matching fixed view publishes an immutable cache and element count.
//!   Its base is reloaded from the current tagged receiver at the access, under
//!   the original detach protection and eager state.
//! - Each tagged definition supplies its own count or miss sentinel. The
//!   parallel Word phi uses the tagged phi's edge order, including OSR and
//!   replacement views.
//! - No byte pointer, object ownership or bounds fact crosses a collection.
//!
//! # See also
//! - `super::dependency_checks` owns the generation's detach protection.
//! - `super::regalloc` assigns tagged values and untagged view counts separately.

use super::dominators::Dominators;
use super::ir::{BlockId, Graph, Kind, NodeId, Repr, TypedViewLayout};
use otter_vm::jit::{JitElementReceiver, JitGuardWidth};
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;

pub(super) fn reuse_types(graph: &mut Graph, layout: &[BlockId]) {
    let mut checks = FxHashMap::<NodeId, SmallVec<[(NodeId, BlockId, usize); 2]>>::default();
    for &block in layout {
        for (position, &node) in graph.block(block).body.iter().enumerate() {
            let data = graph.node(node);
            if matches!(
                data.kind,
                Kind::CheckElements {
                    receiver: JitElementReceiver::Map(_),
                    guards: [None, None],
                    holes: None,
                    cached_base: Some(_),
                }
            ) {
                checks
                    .entry(data.inputs[0])
                    .or_default()
                    .push((node, block, position));
            }
        }
    }
    if checks.is_empty() {
        return;
    }

    let dominators = checks
        .values()
        .any(|sites| sites.len() > 1)
        .then(|| Dominators::compute(graph, layout));
    let mut forwarded = Vec::new();
    for sites in checks.into_values() {
        for &(node, block, position) in &sites {
            let Kind::CheckElements {
                receiver: JitElementReceiver::Map(map),
                cached_base: Some(byte),
                ..
            } = graph.node(node).kind
            else {
                unreachable!("collected cached base");
            };
            let dominates = |&(_, proof, at): &(NodeId, BlockId, usize)| {
                if block == proof {
                    at < position
                } else {
                    dominators
                        .as_ref()
                        .is_some_and(|dom| dom.dominates(proof, block))
                }
            };
            if sites
                .iter()
                .any(|site| dominates(site) && graph.node(site.0).kind == graph.node(node).kind)
            {
                forwarded.push((node, map, byte, None));
            } else if graph.node(graph.node(node).inputs[0]).kind == Kind::Phi {
                if let Some(&length) = graph.block(block).body.get(position + 1)
                    && let Kind::LoadElementsLength {
                        byte: count,
                        width: JitGuardWidth::Word64,
                    } = graph.node(length).kind
                    && graph.node(length).inputs == graph.node(node).inputs
                {
                    forwarded.push((node, map, byte, Some((length, count))));
                }
            }
        }
    }
    // Build probes in source order so node IDs stay deterministic independently
    // of the check table's iteration order.
    forwarded.sort_unstable_by_key(|&(node, ..)| node);
    let saved = (graph.position, graph.origin);
    let mut counts = FxHashMap::default();
    let mut replaced = FxHashMap::default();
    for (node, map, byte, checked_length) in forwarded {
        let value = graph.node(node).inputs[0];
        if let Some((length, count_byte)) = checked_length {
            let view = TypedViewLayout {
                map,
                cached_base: byte,
                length: count_byte,
            };
            if let Some(count) = view_count(graph, &mut counts, value, view) {
                let data = graph.node_mut(node);
                data.kind = Kind::LoadTypedElementsBase {
                    byte,
                    view_length: true,
                };
                data.inputs.push(count);
                replaced.insert(length, count);
            }
        } else {
            graph.node_mut(node).kind = Kind::LoadTypedElementsBase {
                byte,
                view_length: false,
            };
        }
    }
    super::redundancy::rewrite_uses(graph, layout, &replaced);
    for old in replaced.into_keys() {
        let block = graph.node_mut(old).block.take().expect("placed length");
        graph.block_mut(block).body.retain(|&node| node != old);
    }
    (graph.position, graph.origin) = saved;
}

/// A small web of tagged phis that forwards the same value through a
/// backedge. Branch-only joins do not amortize the check across iterations.
#[derive(Default)]
struct Forwarding {
    phis: SmallVec<[NodeId; 8]>,
    definitions: SmallVec<[NodeId; 8]>,
    has_cycle: bool,
}

impl Forwarding {
    fn collect(
        &mut self,
        graph: &Graph,
        value: NodeId,
        active: &mut FxHashSet<NodeId>,
    ) -> Option<()> {
        if active.contains(&value) {
            self.has_cycle = true;
            return Some(());
        }
        if self.phis.contains(&value) || self.definitions.contains(&value) {
            return Some(());
        }
        // Bound per-site compile work and DFS stack depth for large graphs.
        if self.phis.len() + self.definitions.len() >= 64 {
            return None;
        }
        let data = graph.node(value);
        if data.repr != Repr::Tagged || data.kind.is_virtual_recipe() {
            return None;
        }
        if data.kind == Kind::Phi {
            let block = graph.block(data.block?);
            if block.predecessors.is_empty() || block.predecessors.len() != data.inputs.len() {
                return None;
            }
            self.phis.push(value);
            active.insert(value);
            for &input in &data.inputs {
                self.collect(graph, input, active)?;
            }
            active.remove(&value);
        } else {
            data.block?;
            self.definitions.push(value);
        }
        Some(())
    }
}

fn view_count(
    graph: &mut Graph,
    counts: &mut FxHashMap<(NodeId, TypedViewLayout), NodeId>,
    value: NodeId,
    view: TypedViewLayout,
) -> Option<NodeId> {
    if let Some(&count) = counts.get(&(value, view)) {
        return Some(count);
    }
    let mut group = Forwarding::default();
    group.collect(graph, value, &mut FxHashSet::default())?;
    if !group.has_cycle || group.definitions.is_empty() {
        return None;
    }
    for def in group.definitions {
        if counts.contains_key(&(def, view)) {
            continue;
        }
        let data = graph.node(def);
        let block = data.block.expect("placed view input");
        (graph.position, graph.origin) = (data.pc, data.origin);
        let test = graph.add_node(Kind::ProbeTypedView(view), &[def], Repr::Word);
        graph.node_mut(test).block = Some(block);
        graph.block_mut(block).body.push(test);
        counts.insert((def, view), test);
    }

    // Create all phi identities before wiring their potentially cyclic inputs.
    let mut new_phis = SmallVec::<[(NodeId, NodeId); 8]>::new();
    for phi in group.phis {
        if counts.contains_key(&(phi, view)) {
            continue;
        }
        let data = graph.node(phi);
        let block = data.block.expect("placed tagged phi");
        (graph.position, graph.origin) = (data.pc, data.origin);
        let test = graph.add_node(Kind::Phi, &[], Repr::Word);
        graph.node_mut(test).block = Some(block);
        graph.block_mut(block).phis.push(test);
        counts.insert((phi, view), test);
        new_phis.push((phi, test));
    }
    for (phi, test) in new_phis {
        graph.node_mut(test).inputs = graph
            .node(phi)
            .inputs
            .iter()
            .map(|&input| counts[&(input, view)])
            .collect();
    }
    Some(counts[&(value, view)])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::ir::FrameState;

    fn placed(
        graph: &mut Graph,
        block: BlockId,
        kind: Kind,
        inputs: &[NodeId],
        repr: Repr,
    ) -> NodeId {
        let phi = kind == Kind::Phi;
        let value = graph.add_node(kind, inputs, repr);
        graph.node_mut(value).block = Some(block);
        if phi {
            graph.block_mut(block).phis.push(value);
        } else {
            graph.block_mut(block).body.push(value);
        }
        value
    }

    #[test]
    fn each_incoming_view_contributes_its_kind_and_access_retains_its_eager_state() {
        let [entry, osr, header, reuse, replace] =
            [BlockId(0), BlockId(1), BlockId(2), BlockId(3), BlockId(4)];
        let mut graph = Graph::default();
        graph.blocks.resize(5, Default::default());
        graph.block_mut(header).predecessors = vec![entry, osr, reuse, replace];
        graph.block_mut(header).is_loop = true;
        let first = placed(&mut graph, entry, Kind::LoadThis, &[], Repr::Tagged);
        let from_interpreter = placed(&mut graph, osr, Kind::InitialRegister(0), &[], Repr::Tagged);
        let replacement = placed(&mut graph, replace, Kind::LoadThis, &[], Repr::Tagged);
        let view = placed(
            &mut graph,
            header,
            Kind::Phi,
            &[first, from_interpreter],
            Repr::Tagged,
        );
        graph.node_mut(view).inputs.extend([view, replacement]);
        let state = graph.add_frame_state(FrameState {
            pc: 4,
            byte_pc: 21,
            function_id: 1,
            register_count: 1,
            registers: vec![(0, view)],
            caller: None,
        });
        let guard = Kind::CheckElements {
            receiver: JitElementReceiver::Map(2399),
            guards: [None; 2],
            holes: None,
            cached_base: Some(72),
        };
        let check = placed(&mut graph, header, guard.clone(), &[view], Repr::Word);
        let length = placed(
            &mut graph,
            header,
            Kind::LoadElementsLength {
                byte: 32,
                width: JitGuardWidth::Word64,
            },
            &[view],
            Repr::Word,
        );
        let index = graph.constant(Kind::ConstInt32(0));
        let bounds = placed(
            &mut graph,
            header,
            Kind::CheckBounds,
            &[index, length],
            Repr::None,
        );
        let same = placed(&mut graph, header, guard, &[view], Repr::Word);
        for node in [check, same] {
            graph.node_mut(node).eager = Some(state);
        }
        reuse_types(&mut graph, &[entry, osr, header, reuse, replace]);

        let data = graph.node(check);
        assert_eq!(
            data.kind,
            Kind::LoadTypedElementsBase {
                byte: 72,
                view_length: true
            }
        );
        assert_eq!(data.eager, Some(state));
        let predicate = data.inputs[1];
        let phi = graph.node(predicate);
        assert_eq!(phi.kind, Kind::Phi);
        assert_eq!(phi.repr, Repr::Word);
        assert_eq!(graph.node(bounds).inputs[1], predicate);
        assert!(graph.node(length).block.is_none());
        assert_eq!(phi.block, Some(header));
        assert_eq!(phi.inputs[2], predicate);
        for (&input, def) in [phi.inputs.first().unwrap(), &phi.inputs[1], &phi.inputs[3]]
            .into_iter()
            .zip([first, from_interpreter, replacement])
        {
            let test = graph.node(input);
            assert_eq!(
                test.kind,
                Kind::ProbeTypedView(TypedViewLayout {
                    map: 2399,
                    cached_base: 72,
                    length: 32
                })
            );
            assert_eq!(test.inputs.as_slice(), &[def]);
            assert_eq!(test.block, graph.node(def).block);
            assert!(test.eager.is_none());
        }
        assert_eq!(
            graph.node(same).kind,
            Kind::LoadTypedElementsBase {
                byte: 72,
                view_length: false
            }
        );
        assert_eq!(graph.node(same).inputs.as_slice(), &[view]);
        assert_eq!(graph.node(same).eager, Some(state));
    }
}
