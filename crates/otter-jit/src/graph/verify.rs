//! Checked-build validation of scheduled SSA after each Graph transformation.
//!
//! # Contents
//! - [Entries] pins the two possible entry identities across layout edits.
//! - [recovery] proves source liveness and deoptimization inputs.
//! - [Schedule] validates control edges before computing dominance.
//! - [allocation] checks machine locations by symbolic execution.
//! - [operands] checks machine types independently of register assignment.
//!
//! # Invariants
//! - Only the layout defines executable nodes. Arena ids outlive dead code.
//! - A phi input is read on its own predecessor edge. Other uses must follow
//!   the definition in the block or be dominated from another block.
//! - Every external entry is a distinct root. OSR cannot inherit parameters
//!   or checks from the normal entry, even if emitted immediately after it.
//!
//! # See also
//! - [super::dominators] handles the shared virtual root.
//! - [super::builder::Built] owns the layout and source snapshots.

use otter_vm::JitCompileSnapshot;
use rustc_hash::FxHashMap;

use super::{
    builder::Built,
    bytecode::Analysis,
    dominators::{Dominators, successors},
    ir::{BlockId, Graph, Kind, Node, NodeId, Repr},
};

pub(super) mod allocation;
mod operands;
mod recovery;

use recovery::{Recovery, Sources};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Site {
    block: BlockId,
    node: Option<NodeId>,
}

#[derive(Debug)]
struct Failure {
    pass: &'static str,
    site: Option<Site>,
    reason: &'static str,
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Graph after {}", self.pass)?;
        if let Some(site) = self.site {
            write!(f, " b{}", site.block.0)?;
            if let Some(id) = site.node {
                write!(f, " v{}", id.0)?;
            }
        }
        write!(f, " — {}", self.reason)
    }
}

pub(super) struct Entries<'a> {
    sources: Sources<'a>,
    normal: BlockId,
    osr: Option<BlockId>,
}

impl<'a> Entries<'a> {
    pub(super) fn capture(built: &Built, osr_pc: Option<u32>, analysis: &'a Analysis) -> Self {
        let normal = *built.layout.first().expect("Graph builder missing entry");
        assert_eq!(
            built.osr_entry.is_some(),
            osr_pc.is_some(),
            "Graph builder OSR entry"
        );
        Self {
            normal,
            sources: Sources::new(analysis, built),
            osr: built.osr_entry,
        }
    }

    /// Up front the builder must import exactly the interpreter window at
    /// the requested PC. Later passes may discard unused imports or merge
    /// the jump target into the entry, so this is a construction invariant.
    pub(super) fn verify_osr_imports(
        &self,
        built: &Built,
        analysis: &Analysis,
        pc: u32,
        register_count: u16,
    ) {
        let entry = self.osr.expect("OSR entry requested");
        let graph = &built.graph;
        let block = graph.block(entry);
        let control = block.control.expect("validated terminator");
        let target = &analysis.blocks[analysis.block_of[pc as usize]];
        let live = analysis.live_at(pc);
        let mut expected = (0..register_count).filter(|&reg| live.contains(reg));
        let valid = target.reachable
            && target.start == pc
            && matches!(graph.node(control).kind, Kind::Jump(_))
            && block.body.iter().all(|&id| {
                matches!(graph.node(id).kind,
                Kind::InitialRegister(reg) if expected.next() == Some(reg))
            })
            && expected.next().is_none();
        assert!(
            valid,
            "Graph after builder::build b{} v{} — invalid OSR imports at {pc}",
            entry.0, control.0
        );
    }

    #[track_caller]
    pub(super) fn verify(&self, pass: &'static str, view: &JitCompileSnapshot, built: &Built) {
        if let Err(error) = self.check(pass, view, built) {
            let node = error
                .site
                .and_then(|s| s.node)
                .and_then(|id| built.graph.nodes.get(id.0 as usize));
            panic!("{error} {node:?}");
        }
    }

    fn check(
        &self,
        pass: &'static str,
        view: &JitCompileSnapshot,
        built: &Built,
    ) -> Result<(), Failure> {
        let graph = &built.graph;
        let mut schedule = Schedule {
            graph,
            pass,
            positions: vec![None; graph.nodes.len()],
            scheduled: vec![false; graph.blocks.len()],
            site: None,
        };
        schedule.index(self, view, built)?;
        schedule.edges(&built.layout)?;
        let dominators = Dominators::compute(graph, &built.layout);
        schedule.uses(Recovery {
            dom: &dominators,
            built,
            sources: &self.sources,
            root: view,
        })
    }

    fn contains(&self, id: BlockId) -> bool {
        self.normal == id || self.osr == Some(id)
    }
}

struct Schedule<'a> {
    graph: &'a Graph,
    pass: &'static str,
    positions: Vec<Option<usize>>,
    scheduled: Vec<bool>,
    site: Option<Site>,
}

impl Schedule<'_> {
    fn error(&self, reason: &'static str) -> Failure {
        Failure {
            pass: self.pass,
            site: self.site,
            reason,
        }
    }

    fn index(
        &mut self,
        entries: &Entries<'_>,
        root: &JitCompileSnapshot,
        built: &Built,
    ) -> Result<(), Failure> {
        let graph = self.graph;
        if built.layout.first() != Some(&entries.normal) {
            return Err(self.error("normal entry changed"));
        }
        if built.osr_entry != entries.osr || entries.osr == Some(entries.normal) {
            return Err(self.error("OSR entry changed or aliases normal entry"));
        }
        if graph.inlined.len() != built.inline_views.len() {
            return Err(self.error("missing inline source snapshot"));
        }
        let source = |origin: u16| match origin {
            0 => Some(root),
            i => built
                .inline_views
                .get(usize::from(i) - 1)
                .map(|v| v.as_ref()),
        };
        for (index, body) in graph.inlined.iter().enumerate() {
            if usize::from(body.parent) > index
                || body.function_id != built.inline_views[index].code_block.id
                || source(body.parent)
                    .and_then(|view| view.instructions.get(body.call_pc as usize))
                    .is_none_or(|site| site.byte_pc != body.call_byte_pc)
            {
                return Err(self.error("invalid inline parent or call site"));
            }
        }

        for &id in &built.layout {
            self.site = Some(Site {
                block: id,
                node: None,
            });
            let Some(block) = graph.blocks.get(id.0 as usize) else {
                return Err(self.error("unknown block"));
            };
            if std::mem::replace(&mut self.scheduled[id.0 as usize], true) {
                return Err(self.error("duplicate block"));
            }
            self.site = Some(Site {
                block: id,
                node: block.control,
            });
            let control = block
                .control
                .ok_or_else(|| self.error("missing terminator"))?;
            if entries.contains(id) != block.predecessors.is_empty() {
                return Err(self.error("entry has predecessors or non-entry has none"));
            }
            for (pos, &value) in block
                .phis
                .iter()
                .chain(&block.body)
                .chain(&block.control)
                .enumerate()
            {
                self.site = Some(Site {
                    block: id,
                    node: Some(value),
                });
                let Some(node) = graph.nodes.get(value.0 as usize) else {
                    return Err(self.error("unknown scheduled node"));
                };
                if self.positions[value.0 as usize].replace(pos).is_some() {
                    return Err(self.error("node scheduled twice"));
                }
                if node.block != Some(id) || node.kind.is_constant() {
                    return Err(self.error("wrong node owner"));
                }
                let is_control = matches!(
                    node.kind,
                    Kind::Jump(_)
                        | Kind::JumpLoop(_)
                        | Kind::Branch { .. }
                        | Kind::Return
                        | Kind::Deopt(_)
                );
                if is_control != (value == control) || (is_control && node.repr != Repr::None) {
                    return Err(self.error("invalid terminator"));
                }
                if matches!(node.kind, Kind::Phi) != (pos < block.phis.len()) {
                    return Err(self.error("misplaced phi"));
                }
                if matches!(node.kind, Kind::Phi)
                    && (node.inputs.is_empty() || node.inputs.len() != block.predecessors.len())
                {
                    return Err(self.error("phi predecessor count"));
                }
                let view =
                    source(node.origin).ok_or_else(|| self.error("unknown source origin"))?;
                if node.pc as usize >= view.instructions.len() {
                    return Err(self.error("PC outside source"));
                }
                match &node.kind {
                    Kind::InitialRegister(reg)
                        if !entries.contains(id)
                            || node.origin != 0
                            || *reg >= root.code_block.register_count =>
                    {
                        return Err(self.error("invalid entry register"));
                    }
                    Kind::Generic { pc, registers }
                        if node.origin != 0
                            || *pc != node.pc
                            || registers.len() != node.inputs.len()
                            || registers
                                .iter()
                                .any(|&r| r >= root.code_block.register_count) =>
                    {
                        return Err(self.error("invalid baseline window"));
                    }
                    _ => {}
                }
            }
        }
        if let Some(osr) = entries.osr
            && self.scheduled.get(osr.0 as usize) != Some(&true)
        {
            self.site = Some(Site {
                block: osr,
                node: None,
            });
            return Err(self.error("OSR entry removed"));
        }
        Ok(())
    }

    fn edges(&mut self, layout: &[BlockId]) -> Result<(), Failure> {
        let mut counts = FxHashMap::default();
        for &id in layout {
            self.site = Some(Site {
                block: id,
                node: self.graph.block(id).control,
            });
            for target in successors(self.graph, id) {
                if self.scheduled.get(target.0 as usize) != Some(&true) {
                    return Err(self.error("edge to absent block"));
                }
                *counts.entry((id, target)).or_insert(0usize) += 1;
            }
        }
        for &id in layout {
            self.site = Some(Site {
                block: id,
                node: self.graph.block(id).control,
            });
            for &pred in &self.graph.block(id).predecessors {
                let count = counts
                    .get_mut(&(pred, id))
                    .filter(|n| **n > 0)
                    .ok_or_else(|| self.error("predecessor without control edge"))?;
                *count -= 1;
            }
        }
        if let Some((&(id, _), _)) = counts.iter().find(|(_, n)| **n != 0) {
            self.site = Some(Site {
                block: id,
                node: self.graph.block(id).control,
            });
            return Err(self.error("missing predecessor"));
        }
        Ok(())
    }

    fn uses(&mut self, proof: Recovery<'_>) -> Result<(), Failure> {
        let graph = self.graph;
        let dominators = proof.dom;
        for &id in &proof.built.layout {
            let block = graph.block(id);
            self.site = Some(Site {
                block: id,
                node: block.control,
            });
            if !dominators.reachable(id) {
                return Err(self.error("unreachable block"));
            }
            for (pos, &value) in block
                .phis
                .iter()
                .chain(&block.body)
                .chain(&block.control)
                .enumerate()
            {
                self.site = Some(Site {
                    block: id,
                    node: Some(value),
                });
                let node = graph.node(value);
                for (index, &input) in node.inputs.iter().enumerate() {
                    let (use_block, before) = if matches!(node.kind, Kind::Phi) {
                        (block.predecessors[index], usize::MAX)
                    } else {
                        (id, pos)
                    };
                    self.available(dominators, input, use_block, before)?;
                }
                operands::check(graph, node).map_err(|reason| self.error(reason))?;
                self.recovery(proof, id, pos, node)?;
            }
        }
        Ok(())
    }

    fn available(
        &self,
        dom: &Dominators,
        input: NodeId,
        use_block: BlockId,
        before: usize,
    ) -> Result<(), Failure> {
        let Some(producer) = self.graph.nodes.get(input.0 as usize) else {
            return Err(self.error("unknown input"));
        };
        if producer.repr == Repr::None {
            return Err(self.error("input has no value"));
        }
        if producer.kind.is_constant() {
            return Ok(());
        }
        let Some((block, position)) = producer.block.zip(self.positions[input.0 as usize]) else {
            return Err(self.error("use of removed definition"));
        };
        if !dom.dominates(block, use_block) || (block == use_block && position >= before) {
            return Err(self.error("definition does not dominate use"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
