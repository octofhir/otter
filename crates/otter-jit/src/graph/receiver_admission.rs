//! Constructor receiver admission and opt-in decisions for graph artifacts.
//!
//! # Contents
//! - [Candidates] owns live receivers and the fixed-point rejection log.
//! - [observation] selects the defining field of a store.
//! - [Decision] records physical blockers, scalar replacement and conditional
//!   return materialization for each receiver.
//! - [recheck] repeats the exact field observation test after store selection.
//!
//! # Invariants
//! - A physical destination makes all of its stored receivers physical. Each
//!   destination leaves the live set once and drains its edges at most once.
//! - Only original node ids survive a failed speculative walk.
//! - Diagnostics never change a store, observation, dependency or allocation.
//! - A changed observation alone does not imply that every later use is legal.
//!
//! # See also
//! - [super::escape] owns admission and virtual field state.
//! - [super::field_store_selection] chooses the final store representations.

use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;
use std::sync::Arc;

use otter_vm::jit::{JitCacheIrOp, JitCompileSnapshot};

use super::ir::{BlockId, FrameStateId, Graph, Kind, NodeId};
use crate::field_store::FieldStoreOwner;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Cause {
    UnsupportedUse { at: NodeId, input: usize },
    LazyState(NodeId),
    LoopState(FrameStateId),
    StoredIntoPhysical(NodeId),
    SelfReference(NodeId),
    ExternalBarrier(NodeId),
    LoopCarriedWrite(NodeId),
    MissingEagerObject(NodeId),
    CyclicStorage,
    IdentityUse(NodeId),
    IdentityMerge { block: BlockId, slot: usize },
    SnapshotBudget(NodeId),
    RetryBudget,
    MissingReceiver(NodeId),
    ShapeMerge(BlockId),
    RepresentationMerge { block: BlockId, slot: usize },
    LoopMerge { block: BlockId, slot: usize },
    MissingStoreProof(NodeId),
    ObservingStore { at: NodeId, shape: u32 },
    UnsupportedTransition(NodeId),
    NonContiguousSlot(NodeId),
    UnsupportedStoreSlot(NodeId),
    IncompatibleLoad(NodeId),
    MissingLoadSlot(NodeId),
    MissingOwnLoad(NodeId),
    ShapeMismatch(NodeId),
    MissingMethodCell(NodeId),
    ReturnUse(NodeId),
    ReturnGroupLimit(NodeId),
    MaterializedAtReturn(NodeId),
    Virtualized,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Observation {
    Required { accepts_numbers: bool },
    Redundant,
    Unproved,
}

#[derive(Debug)]
pub(super) struct Decision {
    pub(super) receiver: NodeId,
    pub(super) cause: Cause,
    after_selection: Option<Observation>,
}

impl Decision {
    pub(super) fn new(receiver: NodeId, cause: Cause) -> Self {
        Self {
            receiver,
            cause,
            after_selection: None,
        }
    }

    pub(super) fn write(&self, out: &mut String) {
        use std::fmt::Write;
        let action = match self.cause {
            Cause::Virtualized => "virtual",
            Cause::MaterializedAtReturn(_) => "partial",
            _ => "physical",
        };
        let _ = write!(
            out,
            "; escape::eliminate_allocations receiver=v{} result={action} reason={:?}",
            self.receiver.0, self.cause
        );
        if let Some(result) = self.after_selection {
            let _ = write!(
                out,
                " after=field_store_selection::finalize observation={result:?}"
            );
        }
        out.push('\n');
    }
}

/// Select the one applicable program or defining shape, including a proof
/// for a store whose owner list is empty because no category can widen.
pub(super) fn observation(source: &JitCompileSnapshot, kind: &Kind, shape: u32) -> Observation {
    let selected: Option<&FieldStoreOwner> = match kind {
        Kind::StoreNamedProperty {
            plan,
            byte_pc,
            receiver,
            proved,
            owners,
            ..
        } => {
            let index = plan.program().map(usize::from).or_else(|| {
                super::feedback::store_node_programs(source, *byte_pc, receiver.exact(), *proved)?
                    .iter().position(|program| matches!(
                        program.ops.first(),
                        Some(JitCacheIrOp::GuardShape { object: 0, shape: guarded }) if *guarded == shape
                    ))
            });
            index.and_then(|i| owners.get(i))
        }
        Kind::StoreOwnField { owners, .. } | Kind::StoreDoubleOwnField { owners, .. } => {
            if owners.is_empty() {
                return Observation::Redundant;
            }
            owners
                .iter()
                .find(|(owner, _)| *owner == shape)
                .map(|(_, record)| record)
        }
        _ => None,
    };
    match selected {
        None => Observation::Unproved,
        Some(owner) if owner.observes() => Observation::Required {
            accepts_numbers: owner.int32 && owner.double && owner.int32_constant.is_none(),
        },
        Some(_) => Observation::Redundant,
    }
}

/// A persistent blocker rules out a successful second walk. Recheck only
/// those exact sites, without rebuilding phis or interning any graph values.
pub(super) fn recheck(
    graph: &mut Graph,
    view: &JitCompileSnapshot,
    inline_views: &[Arc<JitCompileSnapshot>],
) {
    let mut decisions = std::mem::take(&mut graph.receiver_decisions);
    for decision in &mut decisions {
        if let Cause::ObservingStore { at, shape } = decision.cause {
            let source = super::metadata::source_view(view, inline_views, graph, at);
            let data = graph.node(at);
            let live = data
                .block
                .is_some_and(|b| graph.block(b).body.contains(&at))
                && data.inputs.first() == Some(&decision.receiver);
            decision.after_selection = Some(if live {
                observation(source, &data.kind, shape)
            } else {
                Observation::Unproved
            });
        }
    }
    graph.receiver_decisions = decisions;
}

pub(super) struct Candidates {
    pub(super) live: FxHashSet<NodeId>,
    pub(super) decisions: Option<Vec<Decision>>,
    stored: FxHashMap<NodeId, SmallVec<[(NodeId, Cause); 2]>>,
    pending: SmallVec<[NodeId; 4]>,
}

impl Candidates {
    pub(super) fn new(live: FxHashSet<NodeId>, capture: bool) -> Self {
        Self {
            live,
            stored: FxHashMap::default(),
            pending: SmallVec::new(),
            decisions: capture.then(Vec::new),
        }
    }

    /// Inspect one use of a still-live candidate. A store can create an
    /// implication between two candidates or cause immediate escape.
    pub(super) fn check_use(&mut self, at: NodeId, kind: &Kind, inputs: &[NodeId], input: usize) {
        let value = inputs[input];
        match (kind, input) {
            (
                Kind::StoreNamedProperty { .. }
                | Kind::StoreOwnField { .. }
                | Kind::StoreDoubleOwnField { .. }
                | Kind::WriteBarrier,
                1,
            ) => {
                let receiver = inputs[0];
                if receiver == value {
                    self.reject(value, Cause::SelfReference(at));
                    return;
                }
                let reason = if matches!(kind, Kind::WriteBarrier) {
                    Cause::ExternalBarrier(at)
                } else {
                    Cause::StoredIntoPhysical(at)
                };
                if self.live.contains(&receiver) {
                    let values = self.stored.entry(receiver).or_default();
                    if values.last().is_none_or(|(last, _)| *last != value) {
                        values.push((value, reason));
                    }
                } else {
                    self.reject(value, reason);
                }
            }
            (
                Kind::StoreNamedProperty { .. }
                | Kind::StoreOwnField { .. }
                | Kind::StoreDoubleOwnField { .. }
                | Kind::WriteBarrier
                | Kind::LoadOwnField { .. }
                | Kind::LoadNumberOwnField { .. }
                | Kind::LoadNamedProperty { .. }
                | Kind::CheckShapes { .. }
                | Kind::LoadGuardedMethod { .. },
                0,
            ) => {}
            // The field walk checks the return's actual source, branch and layout.
            (Kind::Return, 0) => {}
            _ => self.reject(value, Cause::UnsupportedUse { at, input }),
        }
    }

    /// Withdraw a receiver whose first blocker has already been recorded.
    pub(super) fn discard(&mut self, receiver: NodeId) {
        let removed = self.live.remove(&receiver);
        debug_assert!(removed);
        if self.stored.contains_key(&receiver) {
            self.pending.push(receiver);
        }
    }

    pub(super) fn reject(&mut self, receiver: NodeId, cause: Cause) {
        if self.live.contains(&receiver) {
            self.discard(receiver);
            if let Some(decisions) = &mut self.decisions {
                decisions.push(Decision::new(receiver, cause));
            }
        }
    }

    /// Walk only edges of escaped objects, including escapes discovered by a
    /// speculative field walk. Cycles terminate because removal is monotone.
    pub(super) fn propagate(&mut self) {
        while let Some(physical) = self.pending.pop() {
            if let Some(values) = self.stored.remove(&physical) {
                for (value, cause) in values {
                    self.reject(value, cause);
                }
            }
        }
    }

    /// Dense recovery recipes can only point backward. Peel zero-indegree
    /// vertices once, before any speculative mutation. The remainder is a
    /// cycle or reachable from one, and must stay physical with it.
    pub(super) fn reject_cycles(&mut self) {
        if self.stored.is_empty() {
            return;
        }
        let mut incoming: FxHashMap<NodeId, usize> = FxHashMap::default();
        for (&object, fields) in &self.stored {
            incoming.entry(object).or_default();
            for &(child, _) in fields {
                *incoming.entry(child).or_default() += 1;
            }
        }
        let mut sources: Vec<_> = incoming
            .iter()
            .filter_map(|(&id, &degree)| (degree == 0).then_some(id))
            .collect();
        while let Some(id) = sources.pop() {
            incoming.remove(&id);
            if let Some(fields) = self.stored.get(&id) {
                for &(child, _) in fields {
                    let degree = incoming.get_mut(&child).expect("incoming field edge");
                    *degree -= 1;
                    if *degree == 0 {
                        sources.push(child);
                    }
                }
            }
        }
        for id in incoming.into_keys() {
            self.reject(id, Cause::CyclicStorage);
        }
        self.propagate();
    }

    pub(super) fn publish(self, graph: &mut Graph, returns: &[super::receiver_exit::ReturnSite]) {
        if let Some(mut decisions) = self.decisions {
            let partial: FxHashMap<_, _> = returns
                .iter()
                .flat_map(|site| site.receivers.iter().map(|&id| (id, site.at)))
                .collect();
            decisions.extend(self.live.into_iter().map(|id| {
                let cause = partial
                    .get(&id)
                    .copied()
                    .map_or(Cause::Virtualized, Cause::MaterializedAtReturn);
                Decision::new(id, cause)
            }));
            decisions.sort_unstable_by_key(|decision| decision.receiver.0);
            graph.receiver_decisions = decisions;
        }
    }
}

/// Rejections become effective together when this walk ends. Record the
/// first failed proof before later uses encounter the incomplete state.
pub(super) struct Rejections<'a> {
    pub(super) ids: FxHashSet<NodeId>,
    decisions: &'a mut Option<Vec<Decision>>,
}

impl<'a> Rejections<'a> {
    pub(super) fn new(decisions: &'a mut Option<Vec<Decision>>) -> Self {
        Self {
            ids: FxHashSet::default(),
            decisions,
        }
    }

    pub(super) fn reject(&mut self, receiver: NodeId, cause: Cause) {
        if self.ids.insert(receiver)
            && let Some(decisions) = self.decisions
        {
            decisions.push(Decision::new(receiver, cause));
        }
    }

    pub(super) fn reject_store(
        &mut self,
        receiver: NodeId,
        at: NodeId,
        shape: u32,
        result: Observation,
    ) -> bool {
        let cause = match result {
            Observation::Unproved => Cause::MissingStoreProof(at),
            Observation::Required { .. } => Cause::ObservingStore { at, shape },
            Observation::Redundant => return false,
        };
        self.reject(receiver, cause);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use otter_vm::object::FieldLocation;

    fn store(candidates: &mut Candidates, at: u32, receiver: u32, value: u32) {
        let kind = Kind::StoreOwnField {
            field: FieldLocation::inline(0),
            atom: 1,
            owners: Default::default(),
        };
        candidates.check_use(NodeId(at), &kind, &[NodeId(receiver), NodeId(value)], 1);
    }

    #[test]
    fn escape_follows_nested_stores_once_across_cycles_and_retries() {
        let mut candidates = Candidates::new((1..=5).map(NodeId).collect(), true);
        store(&mut candidates, 10, 2, 3);
        store(&mut candidates, 11, 3, 2);
        store(&mut candidates, 12, 1, 2);
        store(&mut candidates, 13, 1, 2);
        let mut rejected = Rejections::new(&mut candidates.decisions);
        rejected.reject(NodeId(1), Cause::MissingStoreProof(NodeId(14)));
        rejected.reject(NodeId(1), Cause::MissingReceiver(NodeId(15)));
        for id in rejected.ids {
            candidates.discard(id);
        }
        candidates.propagate();
        store(&mut candidates, 16, 3, 4);
        candidates.propagate();
        let mut graph = Graph::default();
        candidates.publish(&mut graph, &[]);
        let outcomes: Vec<_> = graph
            .receiver_decisions
            .iter()
            .map(|d| (d.receiver.0, d.cause))
            .collect();
        assert_eq!(
            outcomes,
            [
                (1, Cause::MissingStoreProof(NodeId(14))),
                (2, Cause::StoredIntoPhysical(NodeId(12))),
                (3, Cause::StoredIntoPhysical(NodeId(10))),
                (4, Cause::StoredIntoPhysical(NodeId(16))),
                (5, Cause::Virtualized),
            ]
        );
    }

    #[test]
    fn disabled_capture_propagates_without_a_log_or_recursive_traversal() {
        let mut candidates = Candidates::new((0..4096).map(NodeId).collect(), false);
        for i in (1..4096).rev() {
            store(&mut candidates, i + 4096, i - 1, i);
        }
        candidates.reject(NodeId(0), Cause::LoopState(FrameStateId(0)));
        candidates.propagate();
        assert!(candidates.live.is_empty());
        assert!(candidates.stored.is_empty());
        assert!(candidates.decisions.is_none());
    }

    #[test]
    fn numeric_projection_requires_both_physical_encodings_and_no_constant() {
        let view = JitCompileSnapshot::without_feedback(1, 0, 0, vec![]);
        for (int32, double, constant, accepts_numbers) in [
            (true, true, None, true),
            (true, true, Some(7), false),
            (true, false, None, false),
            (false, true, None, false),
        ] {
            let kind = Kind::StoreOwnField {
                field: FieldLocation::inline(0),
                atom: 1,
                owners: Box::new([(
                    16,
                    FieldStoreOwner {
                        owner_shape: 16,
                        stored_shapes: Default::default(),
                        nullish_mask: 0,
                        int32,
                        double,
                        int32_constant: constant,
                    },
                )]),
            };
            assert_eq!(
                observation(&view, &kind, 16),
                Observation::Required { accepts_numbers }
            );
            assert_eq!(observation(&view, &kind, 24), Observation::Unproved);
        }
    }
}
