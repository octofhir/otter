//! Source and value proofs for eager and post-effect Graph reconstruction.
//!
//! # Contents
//! - [Sources] shares bytecode liveness across all transformation checks.
//! - [Schedule::recovery] validates both exit positions at the scheduled use.
//! - A deferred receiver and its return recipe agree on shape and inputs.
//! - [Schedule::reconstruction_values] expands virtual fields iteratively.
//!
//! # Invariants
//! - The register set is exact, including suspended callers after their call.
//! - Only post-effect states can read the current result. A moved guard may
//!   resume at a loop entry in an enclosing body. A completed call cannot.
//! - A virtual recipe has no physical home. Every concrete field does, and
//!   its definition has to reach the exit even when used only for deopt.
//!
//! # See also
//! - [crate::graph::builder] creates source and caller states.
//! - [crate::graph::frame] lowers the verified states to machine locations.

use super::{
    Analysis, BlockId, Built, Dominators, Failure, JitCompileSnapshot, Kind, Node, NodeId, Repr,
    Schedule,
};
use crate::graph::ir::{FrameState, FrameStateId};
use crate::graph::recipes::Event;
use rustc_hash::{FxHashMap, FxHashSet};

pub(super) struct Sources<'a> {
    root: &'a Analysis,
    inlined: Vec<Analysis>,
}

impl<'a> Sources<'a> {
    pub(super) fn new(root: &'a Analysis, built: &Built) -> Self {
        let inlined = built
            .inline_views
            .iter()
            .map(|body| {
                Analysis::build(&body.code_block).expect("inlined bytecode must admit analysis")
            })
            .collect();
        Self { root, inlined }
    }

    fn get(&self, origin: u16) -> &Analysis {
        match origin {
            0 => self.root,
            n => &self.inlined[usize::from(n) - 1],
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Recovery<'a> {
    pub(super) sources: &'a Sources<'a>,
    pub(super) root: &'a JitCompileSnapshot,
    pub(super) built: &'a Built,
    pub(super) dom: &'a Dominators,
}

impl Recovery<'_> {
    fn source(&self, origin: u16) -> &JitCompileSnapshot {
        match origin {
            0 => self.root,
            n => &self.built.inline_views[usize::from(n) - 1],
        }
    }
}

impl Schedule<'_> {
    pub(super) fn recovery(
        &self,
        proof: Recovery<'_>,
        block: BlockId,
        position: usize,
        node: &Node,
    ) -> Result<(), Failure> {
        let properties = node.kind.properties();
        if properties.eager_deopt && node.eager.is_none() {
            return Err(self.error("missing eager frame"));
        }
        if properties.lazy_deopt && node.lazy.is_none() {
            return Err(self.error("missing post-effect frame"));
        }
        if let Kind::Generic { registers, .. } = &node.kind {
            let reads = &proof.sources.root.instructions[node.pc as usize].reads;
            let mut seen = FxHashSet::default();
            if !reads
                .iter()
                .copied()
                .filter(|reg| seen.insert(*reg))
                .eq(registers.iter().copied())
                || node
                    .inputs
                    .iter()
                    .any(|&id| self.graph.node(id).repr != Repr::Tagged)
            {
                return Err(self.error("incomplete baseline register inputs"));
            }
        }
        for (state, after) in [(node.eager, false), (node.lazy, true)] {
            let Some(id) = state else { continue };
            let mut frame = self.lookup(id)?;
            let mut origin = node.origin;
            if let Kind::MaterializeReceiver(index) = node.kind {
                let matches_source = !after
                    && origin == 0
                    && frame.pc == node.pc
                    && proof
                        .sources
                        .root
                        .instructions
                        .get(node.pc as usize)
                        .is_some_and(|op| op.op == otter_bytecode::Op::Return);
                let matches_fields = match frame.registers.as_slice() {
                    [(_, recipe)] => {
                        self.graph
                            .receiver_groups
                            .get(index as usize)
                            .is_some_and(|group| {
                                group.matches_recipe(self.graph, *recipe, &node.inputs)
                            })
                    }
                    _ => false,
                };
                if !matches_source || !matches_fields {
                    return Err(self.error("receiver allocation and return recipe disagree"));
                }
            }
            if after {
                if frame.pc != node.pc + 1 {
                    return Err(self.error("post-effect exit replays or skips an instruction"));
                }
            } else if properties.lazy_deopt {
                if frame.pc != node.pc {
                    return Err(self.error("pre-effect call state is not at the call"));
                }
            } else {
                // A hoisted guard resumes the outer loop before it enters an
                // inline callee. Follow only the original lexical call path.
                while origin != 0 && proof.source(origin).code_block.id != frame.function_id {
                    origin = self.graph.inlined[usize::from(origin) - 1].parent;
                }
            }
            if origin != node.origin {
                let outer = proof.sources.get(origin);
                if !outer.block_of.get(frame.pc as usize).is_some_and(|&block| {
                    outer.loops.contains_key(&block) && outer.blocks[block].start == frame.pc
                }) {
                    return Err(
                        self.error("eager exit dropped an inline frame outside a loop header")
                    );
                }
            }
            let before = position + usize::from(after);
            let mut expanded = FxHashMap::default();
            loop {
                let source = proof.source(origin);
                let analysis = proof.sources.get(origin);
                let pc = frame.pc as usize;
                if frame.function_id != source.code_block.id
                    || frame.register_count != source.code_block.register_count
                    || pc > analysis.instructions.len()
                    || frame.byte_pc
                        != analysis
                            .instructions
                            .get(pc)
                            .map_or_else(|| source.code_block.bytecode_byte_len(), |i| i.byte_pc)
                {
                    return Err(self.error("invalid recovery source or PC"));
                }
                let live = if pc == analysis.instructions.len() {
                    frame.registers.is_empty()
                } else {
                    analysis
                        .live_at(frame.pc)
                        .iter()
                        .eq(frame.registers.iter().map(|&(reg, _)| reg))
                };
                if !live {
                    return Err(self.error("incorrect live register set"));
                }
                self.reconstruction_values(frame, proof.dom, block, before, &mut expanded)?;
                match (origin, &frame.caller) {
                    (0, None) => break,
                    (0, Some(_)) | (_, None) => return Err(self.error("incomplete inline chain")),
                    (_, Some(caller)) => {
                        let body = &self.graph.inlined[usize::from(origin) - 1];
                        origin = body.parent;
                        frame = self.lookup(caller.state)?;
                        let call = &proof.sources.get(origin).instructions[body.call_pc as usize];
                        if frame.pc != body.call_pc + 1
                            || !call.writes.contains(&caller.return_register)
                        {
                            return Err(self.error("wrong inline return site"));
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn lookup(&self, id: FrameStateId) -> Result<&FrameState, Failure> {
        self.graph
            .frame_states
            .get(id.0 as usize)
            .ok_or_else(|| self.error("missing frame state"))
    }

    fn reconstruction_values(
        &self,
        frame: &FrameState,
        dom: &Dominators,
        block: BlockId,
        before: usize,
        expanded: &mut FxHashMap<NodeId, bool>,
    ) -> Result<(), Failure> {
        use std::collections::hash_map::Entry;

        for value in frame.values() {
            self.graph.walk_recipe(value, |event| {
                match event {
                    Event::Enter(id) => {
                        let node = self.graph.node(id);
                        if node.block.is_some()
                            || node.eager.is_some()
                            || node.lazy.is_some()
                            || node.repr != Repr::Tagged
                        {
                            return Err(self.error("invalid virtual object placement"));
                        }
                        match expanded.entry(id) {
                            Entry::Vacant(entry) => {
                                entry.insert(false);
                            }
                            Entry::Occupied(entry) if *entry.get() => return Ok(false),
                            Entry::Occupied(_) => return Err(self.error("cyclic virtual object")),
                        }
                    }
                    Event::Finish(id, kind, arity) => {
                        if !kind.accepts_field_count(arity) {
                            return Err(self.error("invalid virtual field count"));
                        }
                        expanded.insert(id, true);
                    }
                    Event::Operand(id) => {
                        let Some(node) = self.graph.nodes.get(id.0 as usize) else {
                            return Err(self.error("unknown reconstruction operand"));
                        };
                        if node.repr == Repr::Word {
                            return Err(self.error("raw word in JavaScript frame"));
                        }
                        self.available(dom, id, block, before)?;
                    }
                }
                Ok(true)
            })?;
        }
        Ok(())
    }
}
