//! Shared resource bound for owned plain and method inline snapshot trees,
//! and the choice of the bodies an optimizing compilation prepares.
//!
//! # Contents
//! - [`InlineSnapshotBudget`] — maximum nesting, deeper for small bodies, a
//!   per-root bound on prepared bodies, the call frequency of the body being
//!   baked, and the chosen inline paths when a choice was made.
//! - [`InvokeCosts`] shares one scalar estimate per function within a request.
//! - [`InlineSite`] distinguishes receiver arms even when the method body is shared.
//! - [`FeedbackTree`] — the call and method sites of bodies, read from their
//!   feedback, as the candidate tree [`crate::jit_inline_plan`] chooses from.
//!
//! # Invariants
//! - An unfunded Graph records eligible root call byte PCs without
//!   walking the inline tree. A reached site charges its source once, even
//!   when several method targets share that bytecode.
//! - Every prepared candidate consumes the same budget before preparing its descendants.
//! - Rejected or failed candidates never replenish work already performed.
//! - Each body is a fresh owned snapshot; depth bounds recursive preparation.
//! - A candidate's frequency is its site's calls per entry of the body that
//!   holds it, times that body's own frequency; the root runs once. A site
//!   below [`crate::jit::JIT_MIN_INLINING_FREQUENCY`] is never prepared
//!   unless its body is small: no optimizing caller inlines it. A site
//!   without call feedback leaves the rest of the path unmeasured.
//! - With a choice, a body that is not small is prepared only on a chosen
//!   path: the compiler chooses again over the prepared tree with the same
//!   feedback, so preparing more would only cost the isolate thread.
//! - Graph lowering independently chooses, by frequency, which prepared
//!   bodies it inlines.
//!
//! # See also
//! - `jit_compile::bake_inline_body` owns each descendant's source and feedback.

use super::super::jit_bake_env::BakeEnv;
use crate::ExecutionContext;
use crate::jit_debug::JitInlineRejectionReason as Rejection;
use crate::jit_inline_plan::{Demand, InlineAdmission, InlineCandidate, InlineLimit, InlineTree};
use otter_bytecode::Op;

/// Apportion a site's calls per entry across the observed receiver arms.
/// Sum in u64 because the independently saturating counters can each reach u32::MAX.
pub(super) fn method_frequencies(
    targets: &[crate::PolyMethodTarget],
    site_frequency: Option<f32>,
) -> impl Iterator<Item = Option<f32>> + '_ {
    let total: u64 = targets
        .iter()
        .map(|target| u64::from(target.hits.get()))
        .sum();
    targets.iter().map(move |target| {
        site_frequency
            .filter(|_| total != 0)
            .map(|frequency| frequency * (f64::from(target.hits.get()) / total as f64) as f32)
    })
}

/// No cost or feedback survives the request. Only ranked bodies can be
/// excluded by the residual call count, even down a recursive path.
#[derive(Default)]
struct InvokeCosts(rustc_hash::FxHashMap<u32, f32>);

impl InvokeCosts {
    fn for_body(
        &mut self,
        env: &BakeEnv,
        context: &ExecutionContext,
        body: &crate::CodeBlock,
    ) -> f32 {
        if body.instruction_count() <= crate::jit::JIT_SMALL_INLINE_INSTRUCTIONS {
            return 0.0;
        }
        *self
            .0
            .entry(body.id)
            .or_insert_with(|| env.inline_body_invokes(context, body))
    }
}

fn calls(body: &crate::CodeBlock) -> impl Iterator<Item = crate::CodeBlockInstruction<'_>> {
    use otter_bytecode::wordcode::SiteKind;
    body.code.iter().filter(|instruction| {
        matches!(
            SiteKind::of(instruction.op),
            SiteKind::Method | SiteKind::Call
        )
    })
}

impl BakeEnv {
    /// Calls `code_block` makes per entry that would stay calls where it is
    /// built in place: its sites with call feedback, less those whose every
    /// target is a small body, a native or an intrinsic.
    fn inline_body_invokes(
        &self,
        context: &ExecutionContext,
        code_block: &crate::CodeBlock,
    ) -> f32 {
        let small = |function_id: u32| {
            context.for_function(function_id).ok().is_some_and(|owner| {
                owner.exec_function(function_id).is_some_and(|body| {
                    body.instruction_count() <= crate::jit::JIT_SMALL_INLINE_INSTRUCTIONS
                })
            })
        };
        let mut invokes = 0.0;
        for instruction in calls(code_block) {
            let index = instruction.instruction_pc as usize;
            let Some(frequency) = code_block.call_frequency_at(index) else {
                continue;
            };
            let method = (code_block.op(instruction) == Op::CallMethodValue)
                .then(|| {
                    instruction
                        .property_ic_site()
                        .and_then(|site| self.method_target_feedback(site))
                })
                .flatten();
            let stays = match method {
                Some(crate::MethodCallFeedback::Mono { method_fid, .. }) => !small(method_fid),
                Some(crate::MethodCallFeedback::Poly(targets)) => {
                    targets.iter().any(|target| !small(target.method_fid))
                }
                _ => match code_block.call_distribution_at(index) {
                    Some(crate::feedback::CallSiteDistribution::Mono(target)) => {
                        match target.target {
                            crate::feedback::OrdinaryCallTarget::Bytecode(callee)
                            | crate::feedback::OrdinaryCallTarget::FunctionPrototypeCall(callee) => {
                                !small(callee)
                            }
                            _ => false,
                        }
                    }
                    _ => true,
                },
            };
            if stays {
                invokes += frequency;
            }
        }
        invokes
    }
}

/// Stable across sorting and pruning of a polymorphic target chain.
/// The same method on different receiver shapes owns distinct snapshots.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct InlineSite {
    pub(super) byte_pc: u32,
    receiver: crate::object::ShapeId,
}

impl InlineSite {
    pub(super) fn plain(byte_pc: u32) -> Self {
        Self {
            byte_pc,
            receiver: crate::object::ShapeId::UNASSIGNED,
        }
    }

    pub(super) fn method(byte_pc: u32, receiver: crate::object::ShapeId) -> Self {
        Self { byte_pc, receiver }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct InlineEdge {
    byte_pc: u32,
    function_id: u32,
    receiver: crate::object::ShapeId,
}

impl InlineSite {
    fn to(self, function_id: u32) -> InlineEdge {
        InlineEdge {
            byte_pc: self.byte_pc,
            receiver: self.receiver,
            function_id,
        }
    }
}

type InlinePath = smallvec::SmallVec<[InlineEdge; 6]>;
type Decisions = rustc_hash::FxHashMap<InlinePath, InlineAdmission>;

enum InlinePreparation {
    Immediate,
    Deferred(rustc_hash::FxHashSet<u32>),
    Chosen(Decisions),
}

pub(super) struct InlineSnapshotBudget {
    preparation: InlinePreparation,
    costs: InvokeCosts,
    remaining: usize,
    /// Frequency of every entered body, outermost first, relative to one
    /// run of the root.
    demands: smallvec::SmallVec<[Demand; 8]>,
    /// The path of the body being baked.
    path: InlinePath,
    /// Depth of the outermost entered body prepared off the chosen paths,
    /// whose subtree the choice does not cover.
    unchosen_from: Option<usize>,
}

impl InlineSnapshotBudget {
    pub(super) fn new() -> Self {
        Self {
            preparation: InlinePreparation::Immediate,
            costs: InvokeCosts::default(),
            remaining: 64,
            demands: smallvec::SmallVec::new(),
            path: InlinePath::new(),
            unchosen_from: None,
        }
    }

    pub(super) fn deferred() -> Self {
        Self {
            preparation: InlinePreparation::Deferred(Default::default()),
            ..Self::new()
        }
    }

    /// A budget that prepares, besides small bodies, only `chosen` paths.
    pub(super) fn chosen(chosen: Decisions) -> Self {
        Self {
            remaining: 256,
            preparation: InlinePreparation::Chosen(chosen),
            ..Self::new()
        }
    }

    pub(super) fn plan(interp: &BakeEnv, context: &ExecutionContext, root: u32) -> Self {
        let mut tree = FeedbackTree {
            interp,
            context,
            root,
            costs: InvokeCosts::default(),
        };
        let decisions = crate::jit_inline_plan::choose_inlined(&mut tree);
        Self {
            costs: tree.costs,
            ..Self::chosen(decisions)
        }
    }

    /// Reuse the planning estimate or compute it for a body reached through
    /// a synthetic receiver that had no source feedback path.
    pub(super) fn invokes(
        &mut self,
        env: &BakeEnv,
        context: &ExecutionContext,
        body: &crate::CodeBlock,
    ) -> f32 {
        self.costs.for_body(env, context, body)
    }

    pub(super) fn into_deferred_sites(self) -> rustc_hash::FxHashSet<u32> {
        match self.preparation {
            InlinePreparation::Deferred(sites) => sites,
            _ => Default::default(),
        }
    }

    /// Apply the same depth and demand rules as final graph planning.
    /// An inherited receiver without a source site is outside the planned
    /// paths until its subtree finishes.
    pub(super) fn enter(
        &mut self,
        site: Option<InlineSite>,
        function_id: u32,
        instructions: u32,
        site_frequency: Option<f32>,
    ) -> Result<(), Rejection> {
        let parent = self.demands.last().copied().unwrap_or(Demand::ROOT);
        let demand =
            parent
                .descend(instructions, site_frequency)
                .map_err(|reason| match reason {
                    InlineLimit::Depth => Rejection::DepthLimit,
                    InlineLimit::LowFrequency => Rejection::LowFrequency,
                    reason => Rejection::Plan { reason },
                })?;
        if self.remaining == 0 {
            return Err(Rejection::BodyBudget);
        }
        if let InlinePreparation::Deferred(sites) = &mut self.preparation {
            sites.extend(site.map(|s| s.byte_pc));
            return Err(Rejection::DeferredUntilUsed);
        }
        self.path.push(
            site.unwrap_or_else(|| InlineSite::plain(u32::MAX))
                .to(function_id),
        );
        if site.is_none() && self.unchosen_from.is_none() {
            self.unchosen_from = Some(self.path.len());
        }
        if instructions > crate::jit::JIT_SMALL_INLINE_INSTRUCTIONS
            && self.unchosen_from.is_none()
            && let InlinePreparation::Chosen(paths) = &self.preparation
        {
            let rejection = match paths.get(&self.path) {
                Some(InlineAdmission::Rejected { reason }) => {
                    Some(Rejection::Plan { reason: *reason })
                }
                None => Some(Rejection::PathNotSelected),
                _ => None,
            };
            if let Some(reason) = rejection {
                self.path.pop();
                return Err(reason);
            }
        }
        self.remaining -= 1;
        self.demands.push(demand);
        Ok(())
    }

    pub(super) fn leave(&mut self) {
        self.demands
            .pop()
            .expect("inline preparation leaves an entered body");
        if self.unchosen_from == Some(self.path.len()) {
            self.unchosen_from = None;
        }
        self.path.pop();
    }
}

/// The call and method sites of bodies, read from their feedback.
struct FeedbackTree<'a> {
    interp: &'a BakeEnv,
    context: &'a ExecutionContext,
    root: u32,
    costs: InvokeCosts,
}

/// How a candidate's function must admit being built in place.
#[derive(Clone, Copy)]
enum SiteKind {
    Plain,
    Construct,
    Method,
}

impl FeedbackTree<'_> {
    /// Run `f` over the body of `function_id`.
    fn with_body<R>(
        &self,
        function_id: u32,
        f: impl FnOnce(&crate::CodeBlock) -> Option<R>,
    ) -> Option<R> {
        let owner = self.context.for_function(function_id).ok()?;
        f(owner.exec_function(function_id)?)
    }

    /// The sites of `code_block` that may hold an inline candidate.
    fn sites(
        &self,
        code_block: &crate::CodeBlock,
    ) -> Vec<(InlineSite, u32, Option<f32>, SiteKind)> {
        let mut sites = Vec::new();
        for instruction in calls(code_block) {
            let index = instruction.instruction_pc as usize;
            if !code_block.admits_graph_splice_at(index as u32) {
                continue;
            }
            let op = code_block.op(instruction);
            let Some(byte_pc) = code_block.instruction_byte_pc(index) else {
                continue;
            };
            let site_frequency = code_block.call_frequency_at(index);
            if op == Op::CallMethodValue {
                match instruction
                    .property_ic_site()
                    .and_then(|site| self.interp.method_target_feedback(site))
                {
                    Some(crate::MethodCallFeedback::Mono {
                        method_fid,
                        recv_shape,
                        ..
                    }) => {
                        sites.push((
                            InlineSite::method(byte_pc, recv_shape),
                            method_fid,
                            site_frequency,
                            SiteKind::Method,
                        ));
                    }
                    Some(crate::MethodCallFeedback::Poly(targets)) => {
                        sites.extend(
                            targets
                                .iter()
                                .zip(method_frequencies(&targets, site_frequency))
                                .map(|(target, frequency)| {
                                    (
                                        InlineSite::method(byte_pc, target.recv_shape),
                                        target.method_fid,
                                        frequency,
                                        SiteKind::Method,
                                    )
                                }),
                        );
                    }
                    _ => {}
                }
            }
            let kind = match op {
                Op::New => SiteKind::Construct,
                Op::NewSpread | Op::SuperConstruct | Op::SuperConstructSpread | Op::CallSpread => {
                    continue;
                }
                _ => SiteKind::Plain,
            };
            let Some(crate::feedback::CallSiteDistribution::Mono(target)) =
                code_block.call_distribution_at(index)
            else {
                continue;
            };
            if let crate::feedback::OrdinaryCallTarget::Bytecode(callee)
            | crate::feedback::OrdinaryCallTarget::FunctionPrototypeCall(callee) = target.target
            {
                sites.push((InlineSite::plain(byte_pc), callee, site_frequency, kind));
            }
        }
        sites
    }
}

impl InlineTree for FeedbackTree<'_> {
    type Key = InlinePath;

    fn candidates(&mut self, body: Option<&InlinePath>) -> Vec<InlineCandidate<InlinePath>> {
        let path = body.cloned().unwrap_or_default();
        let function_id = path.last().map_or(self.root, |edge| edge.function_id);
        let sites = self
            .with_body(function_id, |code_block| Some(self.sites(code_block)))
            .unwrap_or_default();
        sites
            .into_iter()
            .filter_map(|(site, callee, site_frequency, kind)| {
                let owner = self.context.for_function(callee).ok()?;
                let code_block = owner.exec_function(callee)?;
                let admitted = code_block.admits_graph_inlining()
                    && match kind {
                        SiteKind::Plain => {
                            code_block.admits_generated_call(crate::jit::JitDirectCallKind::Plain)
                                && code_block.splices_without_argument_frame()
                        }
                        SiteKind::Construct => {
                            code_block
                                .admits_generated_call(crate::jit::JitDirectCallKind::Construct)
                                && code_block.splices_without_argument_frame()
                                && !code_block.is_derived_constructor
                                && !code_block.is_arrow()
                        }
                        SiteKind::Method => {
                            code_block
                                    .admits_generated_call(crate::jit::JitDirectCallKind::Method)
                                    && !code_block.requires_argument_frame()
                                    // A direct method links an existing entry.
                                    && self.interp.current_direct_callee_plan(code_block).is_some()
                        }
                    };
                if !admitted {
                    return None;
                }
                let instructions = code_block.instruction_count();
                let invokes = self.costs.for_body(self.interp, self.context, code_block);
                let mut key = path.clone();
                key.push(site.to(callee));
                Some(InlineCandidate {
                    key,
                    site_frequency,
                    instructions,
                    invokes,
                    recursion: usize::from(callee == self.root)
                        + path
                            .iter()
                            .filter(|edge| edge.function_id == callee)
                            .count(),
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn method_target_shares_partition_the_observed_site_frequency() {
        let target = |hits| crate::PolyMethodTarget {
            method_fid: 1,
            recv_shape: crate::object::ShapeId::for_test(1),
            prototype: crate::MethodLookupProof::own(),
            method_field: crate::object::FieldLocation::inline(0),
            hits: crate::HitCount::new(hits),
        };
        let frequencies =
            |hits: [u32; 2], site| method_frequencies(&hits.map(target), site).collect::<Vec<_>>();
        assert_eq!(frequencies([3, 1], Some(12.0)), [Some(9.0), Some(3.0)]);
        assert_eq!(frequencies([u32::MAX; 2], Some(2.0)), [Some(1.0); 2]);
        assert_eq!(frequencies([0, 0], Some(1.0)), [None, None]);
        assert_eq!(frequencies([3, 1], None), [None, None]);
    }

    #[test]
    fn snapshot_work_is_bounded_across_siblings_and_nesting() {
        let mut budget = InlineSnapshotBudget::new();
        for _ in 0..crate::jit::JIT_INLINE_DEPTH {
            budget
                .enter(Some(InlineSite::plain(0)), 0, 20, None)
                .unwrap();
        }
        assert_eq!(
            budget.enter(Some(InlineSite::plain(0)), 0, 20, None),
            Err(Rejection::DepthLimit)
        );
        // Small bodies nest deeper.
        for _ in crate::jit::JIT_INLINE_DEPTH..crate::jit::JIT_SMALL_INLINE_DEPTH {
            budget
                .enter(Some(InlineSite::plain(0)), 0, 4, None)
                .unwrap();
        }
        assert_eq!(
            budget.enter(Some(InlineSite::plain(0)), 0, 4, None),
            Err(Rejection::DepthLimit)
        );
        for _ in 0..crate::jit::JIT_SMALL_INLINE_DEPTH {
            budget.leave();
        }
        for _ in crate::jit::JIT_SMALL_INLINE_DEPTH..64 {
            budget
                .enter(Some(InlineSite::plain(0)), 0, 20, None)
                .unwrap();
            budget.leave();
        }
        assert_eq!(
            budget.enter(Some(InlineSite::plain(0)), 0, 4, None),
            Err(Rejection::BodyBudget)
        );
    }

    #[test]
    fn a_choice_prepares_only_chosen_paths_and_small_bodies() {
        let chosen = [
            InlinePath::from_slice(&[InlineSite::plain(8).to(1)]),
            InlinePath::from_slice(&[InlineSite::plain(8).to(1), InlineSite::plain(4).to(2)]),
        ];
        let mut budget = InlineSnapshotBudget::chosen(
            chosen
                .into_iter()
                .map(|p| (p, InlineAdmission::Ranked))
                .collect(),
        );
        assert_eq!(
            budget.enter(Some(InlineSite::plain(8)), 2, 20, None),
            Err(Rejection::PathNotSelected)
        );
        budget
            .enter(Some(InlineSite::plain(8)), 1, 20, None)
            .unwrap();
        budget
            .enter(Some(InlineSite::plain(4)), 2, 20, None)
            .unwrap();
        budget.leave();
        assert_eq!(
            budget.enter(Some(InlineSite::plain(6)), 2, 20, None),
            Err(Rejection::PathNotSelected)
        );
        budget
            .enter(Some(InlineSite::plain(6)), 3, 4, None)
            .unwrap();
        budget.leave();
        // A receiver's inherited method and its subtree are outside the choice.
        budget.enter(None, 5, 20, None).unwrap();
        budget
            .enter(Some(InlineSite::plain(2)), 6, 20, None)
            .unwrap();
        budget.leave();
        budget.leave();
        assert_eq!(
            budget.enter(Some(InlineSite::plain(2)), 6, 20, None),
            Err(Rejection::PathNotSelected)
        );
    }

    #[test]
    fn rarely_reached_sites_are_not_prepared() {
        let mut budget = InlineSnapshotBudget::new();
        assert_eq!(
            budget.enter(Some(InlineSite::plain(0)), 0, 20, Some(0.05)),
            Err(Rejection::LowFrequency)
        );
        // A small body costs no more inlined than its call.
        budget
            .enter(Some(InlineSite::plain(0)), 0, 4, Some(0.05))
            .unwrap();
        budget.leave();
        budget
            .enter(Some(InlineSite::plain(0)), 0, 20, Some(0.5))
            .unwrap();
        // A site run once per entry of a body reached half the time.
        budget
            .enter(Some(InlineSite::plain(0)), 0, 20, Some(1.0))
            .unwrap();
        budget.leave();
        assert_eq!(
            budget.enter(Some(InlineSite::plain(0)), 0, 20, Some(0.15)),
            Err(Rejection::LowFrequency)
        );
        budget
            .enter(Some(InlineSite::plain(0)), 0, 20, Some(4.0))
            .unwrap();
    }

    #[test]
    fn receiver_identity_survives_reordering_at_a_shared_callee() {
        let site = |id| InlineSite::method(12, crate::object::ShapeId::from_raw(id));
        let reason = InlineLimit::CumulativeBudget;
        let mut budget = InlineSnapshotBudget::chosen(
            [
                (
                    InlinePath::from_slice(&[site(1).to(42)]),
                    InlineAdmission::Repeated,
                ),
                (
                    InlinePath::from_slice(&[site(2).to(42)]),
                    InlineAdmission::Rejected { reason },
                ),
            ]
            .into_iter()
            .collect(),
        );
        assert_eq!(
            budget.enter(Some(site(2)), 42, 120, Some(1.0)),
            Err(Rejection::Plan { reason })
        );
        budget.enter(Some(site(1)), 42, 120, Some(2.0)).unwrap();
        budget.leave();
        assert_eq!(
            budget.enter(Some(site(3)), 42, 120, Some(2.0)),
            Err(Rejection::PathNotSelected)
        );
    }
}
