//! Independent symbolic execution of Graph register and spill assignments.
//!
//! # Contents
//! - Eager and post-effect recipe validation against the expected SSA values.
//! - [Machine] interprets the emitted moves, clobbers and definition stores.
//! - [collection] models relocation at calls and collecting slow paths.
//! - [check] meets incoming location facts to a fixed point including loops.
//!
//! # Invariants
//! - A location proves a value only if every incoming path agrees. Entry and
//!   OSR start independently with no initialized machine locations.
//! - An edge reads all sources before any write. Its phi identities change
//!   only after the corresponding inputs have been proved.
//! - Only a constant can materialize without a reaching definition. The
//!   allocator's own holder tables and liveness decisions are never consulted.
//!
//! # See also
//! - [crate::graph::emission::edge_moves] supplies both encoders' assignments.
//! - [crate::graph::regalloc] constructs the allocation under test.

mod collection;

use super::{BlockId, Graph, NodeId, Repr, successors};
use crate::graph::{
    emission,
    ir::{FrameStateId, InputPolicy, Kind, ResultPolicy, StateValues},
    regalloc::{Allocation, Location, Move},
    registers::RegisterContract,
};
use rustc_hash::FxHashMap;
use std::collections::VecDeque;

type Facts = FxHashMap<Location, NodeId>;

#[derive(Debug)]
struct Fault {
    block: BlockId,
    node: NodeId,
    reason: &'static str,
    location: Option<Location>,
    wanted: Option<NodeId>,
    found: Option<NodeId>,
}

impl std::fmt::Display for Fault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "allocation b{} v{} — {} at {:?}, expected {:?}, found {:?}",
            self.block.0, self.node.0, self.reason, self.location, self.wanted, self.found
        )
    }
}

struct Machine<'a> {
    graph: &'a Graph,
    states: &'a StateValues,
    allocation: &'a Allocation,
    contract: RegisterContract,
    block: BlockId,
    node: NodeId,
}

impl Machine<'_> {
    fn fault(&self, reason: &'static str, location: Option<Location>) -> Fault {
        Fault {
            block: self.block,
            node: self.node,
            reason,
            location,
            wanted: None,
            found: None,
        }
    }

    fn read(&self, facts: &Facts, location: Location) -> Option<NodeId> {
        match location {
            Location::Constant(id) => self
                .graph
                .nodes
                .get(id.0 as usize)?
                .kind
                .is_constant()
                .then_some(id),
            _ => facts.get(&location).copied(),
        }
    }

    fn require(&self, facts: &Facts, location: Location, expected: NodeId) -> Result<(), Fault> {
        let found = self.read(facts, location);
        if found != Some(expected) {
            return Err(Fault {
                wanted: Some(expected),
                found,
                ..self.fault("wrong operand", Some(location))
            });
        }
        Ok(())
    }

    fn write(&self, facts: &mut Facts, to: Location, value: NodeId) -> Result<(), Fault> {
        let repr = self.graph.node(value).repr;
        let valid = match to {
            Location::Gp(reg) => self.contract.general.contains(&reg) && !repr.is_float(),
            Location::Fp(reg) => self.contract.floating.contains(&reg) && repr.is_float(),
            Location::TaggedSlot(slot) => {
                slot < self.allocation.tagged_slots && repr == Repr::Tagged
            }
            Location::UntaggedSlot(slot) => {
                slot < self.allocation.untagged_slots && repr != Repr::Tagged
            }
            Location::Constant(_) => false,
        };
        if !valid {
            return Err(self.fault("invalid destination", Some(to)));
        }
        facts.insert(to, value);
        Ok(())
    }

    fn define(&self, facts: &mut Facts, location: Location) -> Result<(), Fault> {
        self.write(facts, location, self.node)?;
        if self.allocation.definition_spills.contains(&self.node) {
            let home = self
                .allocation
                .spill
                .get(&self.node)
                .ok_or_else(|| self.fault("missing spill", None))?;
            self.write(facts, *home, self.node)?;
        }
        Ok(())
    }

    fn accepts(&self, policy: InputPolicy, location: Location, input: NodeId) -> bool {
        use Location::{Constant, Fp, Gp};
        let register = matches!(location, Gp(_) | Fp(_));
        match policy {
            InputPolicy::Register => register,
            InputPolicy::Any => true,
            InputPolicy::Home => {
                location == Constant(input) || self.allocation.spill.get(&input) == Some(&location)
            }
            InputPolicy::RegisterOrConstant => register || location == Constant(input),
            InputPolicy::RegisterOrUnsigned(limit) => {
                register
                    || (location == Constant(input)
                        && matches!(self.graph.node(input).kind,
                    Kind::ConstInt32(n) if (0..=i32::from(limit)).contains(&n)))
            }
            InputPolicy::FixedGp(reg) => location == Gp(reg),
            InputPolicy::FixedGpOrConstant(reg) => {
                location == Gp(reg) || location == Constant(input)
            }
        }
    }

    /// Exit-only stores do not change the continuing path. A call has
    /// already clobbered all registers by the time it reports an exit.
    fn exit(
        &self,
        facts: &Facts,
        state: FrameStateId,
        stores: &[Move],
        locations: &[Location],
    ) -> Result<(), Fault> {
        let expected = self.states.of(state);
        if expected.len() != locations.len() {
            return Err(self.fault("incomplete recovery recipe", None));
        }
        let mut stored = Facts::default();
        for m in stores {
            let value = self
                .read(facts, m.from)
                .ok_or_else(|| self.fault("lost exit value", Some(m.from)))?;
            if !matches!(m.to, Location::TaggedSlot(_) | Location::UntaggedSlot(_))
                || self.allocation.spill.get(&value) != Some(&m.to)
            {
                return Err(self.fault("wrong recovery spill", Some(m.to)));
            }
            self.write(&mut stored, m.to, value)?;
        }
        for (&location, &value) in locations.iter().zip(expected) {
            self.require(
                if stored.contains_key(&location) {
                    &stored
                } else {
                    facts
                },
                location,
                value,
            )?;
        }
        Ok(())
    }

    fn instruction(&self, facts: &mut Facts) -> Result<(), Fault> {
        let code = self.allocation.node(self.node);
        if code.skipped {
            return Ok(());
        }
        let data = self.graph.node(self.node);
        for m in &code.moves {
            let value = self
                .read(facts, m.from)
                .ok_or_else(|| self.fault("uninitialized move", Some(m.from)))?;
            self.write(facts, m.to, value)?;
        }
        if data.inputs.len() != code.inputs.len() {
            return Err(self.fault("operand count", None));
        }
        for (&value, &location) in data.inputs.iter().zip(&code.inputs) {
            self.require(facts, location, value)?;
        }

        let constraints = data.kind.constraints(data.inputs.len(), &self.contract);
        for (index, &policy) in constraints.inputs.iter().enumerate() {
            if !self.accepts(policy, code.inputs[index], data.inputs[index]) {
                return Err(self.fault("input contract", Some(code.inputs[index])));
            }
        }
        let call = data.kind.properties().call;
        let mut scratch = smallvec::SmallVec::<[Location; 8]>::new();
        for temp in code
            .gp_temps
            .iter()
            .chain(&constraints.fixed_gp_clobbers)
            .copied()
            .map(Location::Gp)
            .chain(code.fp_temps.iter().copied().map(Location::Fp))
        {
            // Call temporaries die before the hardware return defines its
            // fixed output. An implicit clobber can also be a fixed output.
            let result_conflict = code.result == Some(temp)
                && !call
                && !matches!(temp, Location::Gp(reg) if constraints.fixed_gp_clobbers.contains(&reg)
                    && constraints.result == ResultPolicy::FixedGp(reg));
            if code.inputs.contains(&temp) || scratch.contains(&temp) || result_conflict {
                return Err(self.fault("conflicting temporary", Some(temp)));
            }
            scratch.push(temp);
            facts.remove(&temp);
        }
        if code.gp_temps.len() != usize::from(constraints.gp_temps)
            || code.fp_temps.len() != usize::from(constraints.fp_temps)
        {
            return Err(self.fault("temporary count", None));
        }
        self.collect(facts)?;
        if call {
            facts.retain(|loc, _| !matches!(loc, Location::Gp(_) | Location::Fp(_)));
        }
        if let Some(state) = data.eager {
            self.exit(
                facts,
                state,
                self.allocation.eager_spills(self.node),
                self.allocation.eager_locations(self.node),
            )?;
        }
        // A Generic operation publishes into the interpreter window.
        // Its ABI return word does not define an SSA result.
        if data.repr != Repr::None
            && let ResultPolicy::FixedGp(reg) = constraints.result
            && code.result != Some(Location::Gp(reg))
        {
            return Err(self.fault("fixed output", code.result));
        }
        if let Some(result) = code.result {
            self.define(facts, result)?;
        }
        if let Some(state) = data.lazy {
            self.exit(
                facts,
                state,
                self.allocation.lazy_spills(self.node),
                self.allocation.lazy_locations(self.node),
            )?;
        }
        Ok(())
    }

    fn edge(&mut self, incoming: &Facts, target: BlockId) -> Result<Facts, Fault> {
        let mut outgoing = incoming.clone();
        for m in emission::edge_moves(self.allocation, self.block, target) {
            let value = self
                .read(incoming, m.from)
                .ok_or_else(|| self.fault("uninitialized edge move", Some(m.from)))?;
            self.write(&mut outgoing, m.to, value)?;
        }
        let block = self.graph.block(target);
        let index = block
            .predecessors
            .iter()
            .position(|&pred| pred == self.block)
            .ok_or_else(|| self.fault("unknown edge", None))?;
        for &phi in &block.phis {
            self.node = phi;
            let code = self.allocation.node(phi);
            if code.skipped {
                continue;
            }
            let result = code
                .result
                .ok_or_else(|| self.fault("missing phi destination", None))?;
            self.require(&outgoing, result, self.graph.node(phi).inputs[index])?;
        }
        for &phi in &block.phis {
            self.node = phi;
            let code = self.allocation.node(phi);
            if !code.skipped {
                self.define(&mut outgoing, code.result.expect("validated phi"))?;
            }
        }
        Ok(outgoing)
    }
}

fn check(
    graph: &Graph,
    layout: &[BlockId],
    allocation: &Allocation,
    contract: RegisterContract,
) -> Result<(), Fault> {
    let states = graph.all_state_values();
    let mut pending = VecDeque::new();
    let mut entries = vec![None; graph.blocks.len()];
    for &id in layout {
        if graph.block(id).predecessors.is_empty() {
            entries[id.0 as usize] = Some(Facts::default());
            pending.push_back(id);
        }
    }
    while let Some(block) = pending.pop_front() {
        let mut facts = entries[block.0 as usize].clone().expect("reached block");
        let data = graph.block(block);
        let control = data.control.expect("verified control");
        let mut machine = Machine {
            graph,
            states: &states,
            allocation,
            contract,
            block,
            node: control,
        };
        for &id in data.body.iter().chain(&data.control) {
            machine.node = id;
            machine.instruction(&mut facts)?;
        }
        for target in successors(graph, block) {
            machine.node = control;
            let next = machine.edge(&facts, target)?;
            let entry = &mut entries[target.0 as usize];
            if let Some(old) = entry {
                let size = old.len();
                old.retain(|loc, value| next.get(loc) == Some(value));
                if old.len() == size {
                    continue;
                }
            } else {
                *entry = Some(next);
            }
            pending.push_back(target);
        }
    }
    Ok(())
}

pub(crate) fn verify(
    graph: &Graph,
    layout: &[BlockId],
    allocation: &Allocation,
    contract: RegisterContract,
) {
    if let Err(error) = check(graph, layout, allocation, contract) {
        panic!("{error} {:?}", graph.node(error.node).kind);
    }
}

#[cfg(test)]
mod tests;
