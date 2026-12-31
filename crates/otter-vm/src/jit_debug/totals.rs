//! Aggregate JIT decisions independently of retained diagnostic payloads.
//!
//! # Contents
//! - [JitDebugTotals] counts terminal compilation attempts and runtime events.
//! - [JitInlineSiteTotals] groups charges and refusal reasons by source function and PC.
//! - [Observation] carries only the data needed before reserving a detail slot.
//!
//! # Invariants
//! - Counters saturate. A repeat of the same site never adds a site or sums
//!   cumulative feedback samples. The latest available sample wins on merge.
//! - Compilation success describes emitted generations, including those
//!   later refused installation. Lowering counts refer to emitted decisions.
//! - Storage scales with distinct observed sources and reasons, never with
//!   repeated execution or the length of the detail stream.
//!
//! # See also
//! - [super::JitDebugReport] owns one batch and merges consecutive batches.

use super::{
    JitCompilerDiagnostic, JitDebugCompileOutcome, JitDebugEvent, JitDebugTier,
    JitInlineLoweringOutcome, JitInlineRejectionReason,
};
use crate::jit_inline_plan::{InlineAdmission, InlineLimit};
use serde::Serialize;
use std::collections::BTreeMap;

/// Counts read from the existing source feedback at preparation time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JitCallSample {
    /// Observed calls at this logical PC, saturated at the feedback limit.
    pub executions: u32,
    /// Observed entries of the caller. Zero means frequency is unknown.
    pub caller_entries: u64,
}

/// Breakdown for one source call, shared by all targets and compilations.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JitInlineSiteTotals {
    /// Most recent source observation, without multiplying by compile attempts.
    pub sample: Option<JitCallSample>,
    /// Candidate bodies made available to the compiler.
    pub prepared: u64,
    /// Candidates refused during snapshot preparation.
    pub rejected: u64,
    /// Targets accepted by the optimizing planner.
    pub selected: u64,
    /// Targets outside the optimizing plan.
    pub not_selected: u64,
    /// Prepared targets refused by each optimizing planner limit.
    pub planner_rejections: BTreeMap<InlineLimit, u64>,
    /// Full instruction count charged for selected bodies.
    pub absolute_charge: u64,
    /// Frequency-adjusted non-small instruction count charged.
    pub cumulative_charge: u64,
    /// Selected targets with no retained splice in the completed parent.
    pub selected_without_splice: u64,
    /// Completed body splices.
    pub inlined: u64,
    /// Explicit refusals reported by the backend.
    pub lowering_rejections: u64,
}

/// Terminal outcomes per compilation tier.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JitCompilationTotals {
    /// Terminal requests that never entered the compiler.
    pub pre_hook_exits: u64,
    /// Finished attempts that entered the compiler hook.
    pub attempts: u64,
    /// Compilations that produced a code object.
    pub generations: u64,
    /// Produced mappings rejected by the installer.
    pub install_declines: u64,
}

/// Aggregate counts for the entire capture, including omitted details.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JitDebugTotals {
    /// Request and generation totals, split by compilation tier.
    pub compilation: BTreeMap<JitDebugTier, JitCompilationTotals>,
    /// Unique source calls indexed by caller function id and logical PC.
    pub inline_sites: BTreeMap<u32, BTreeMap<u32, JitInlineSiteTotals>>,
    /// Candidate refusal counts, preserving typed reason payloads.
    #[serde(serialize_with = "serialize_rejections")]
    pub bake_rejections: BTreeMap<JitInlineRejectionReason, u64>,
    /// Final direct-call decisions across targets and generations.
    pub direct_call_lowerings: u64,
    /// Final static-native decisions.
    pub native_call_lowerings: u64,
    /// Native exits observed at interpreter entry boundaries.
    pub bails: u64,
    /// Deoptimizations of generated callees.
    pub generation_deopts: u64,
    /// Recovered inline frames.
    pub inline_deopt_frames: u64,
    /// Individual named store runtime entries, including coalesced events.
    pub property_stores: u64,
}

fn serialize_rejections<S: serde::Serializer>(
    counts: &BTreeMap<JitInlineRejectionReason, u64>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    #[derive(Serialize)]
    struct Row<'a> {
        reason: &'a JitInlineRejectionReason,
        count: u64,
    }
    serializer.collect_seq(counts.iter().map(|(reason, &count)| Row { reason, count }))
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum Observation {
    Detail,
    Plan(super::JitInlinePlanDecision),
    PreHook(JitDebugTier),
    Compile(JitDebugTier, bool),
    Declined(JitDebugTier),
    Candidate(
        u32,
        u32,
        Option<JitCallSample>,
        Option<JitInlineRejectionReason>,
    ),
    Lowered(u32, u32, bool),
    Direct,
    Native,
    Bail,
    GenerationDeopt,
    InlineFrame,
    Store(u64),
}

impl From<&JitDebugEvent> for Observation {
    fn from(value: &JitDebugEvent) -> Self {
        use JitDebugEvent::*;
        match *value {
            CompileFinished {
                tier,
                pre_hook_exit: Some(_),
                ..
            } => Self::PreHook(tier),
            CompileFinished {
                tier, ref outcome, ..
            } => Self::Compile(
                tier,
                matches!(outcome, JitDebugCompileOutcome::Compiled { .. }),
            ),
            InstallDeclined { tier, .. } => Self::Declined(tier),
            InlinePlan { decision, .. } => Self::Plan(decision),
            InlineCandidate {
                caller_function_id,
                instruction_pc,
                sample,
                bake_rejection,
                ..
            } => Self::Candidate(caller_function_id, instruction_pc, sample, bake_rejection),
            InlineLowered {
                parent_function_id,
                instruction_pc,
                ref outcome,
                ..
            } => Self::Lowered(
                parent_function_id,
                instruction_pc,
                matches!(outcome, JitInlineLoweringOutcome::Inlined),
            ),
            DirectCallLowered { .. } => Self::Direct,
            StaticNativeCallLowered { .. } => Self::Native,
            Bail { .. } => Self::Bail,
            EnteredGenerationDeopt { .. } => Self::GenerationDeopt,
            InlineDeoptFrame { .. } => Self::InlineFrame,
            PropertyStoreRuntime { count, .. } => Self::Store(count),
            CompilePrepared { .. }
            | PropertyCacheIrSite { .. }
            | DirectCallPlan { .. }
            | StaticNativeCallPlan { .. } => Self::Detail,
        }
    }
}

impl From<&JitCompilerDiagnostic> for Observation {
    fn from(value: &JitCompilerDiagnostic) -> Self {
        match *value {
            JitCompilerDiagnostic::InlinePlan(decision) => Self::Plan(decision),
            JitCompilerDiagnostic::InlineLowered {
                parent_function_id,
                instruction_pc,
                ref outcome,
                ..
            } => Self::Lowered(
                parent_function_id,
                instruction_pc,
                matches!(outcome, JitInlineLoweringOutcome::Inlined),
            ),
            JitCompilerDiagnostic::DirectCallLowered { .. } => Self::Direct,
            JitCompilerDiagnostic::StaticNativeCallLowered { .. } => Self::Native,
        }
    }
}

fn add(total: &mut u64, n: u64) {
    *total = total.saturating_add(n);
}

impl JitDebugTotals {
    /// Number of distinct source PCs with an inline decision.
    #[must_use]
    pub fn unique_inline_sites(&self) -> usize {
        self.inline_sites.values().map(BTreeMap::len).sum()
    }

    fn site(&mut self, fid: u32, pc: u32) -> &mut JitInlineSiteTotals {
        self.inline_sites
            .entry(fid)
            .or_default()
            .entry(pc)
            .or_default()
    }

    pub(super) fn observe(&mut self, item: Observation) {
        match item {
            Observation::Detail => {}
            Observation::Plan(decision) => {
                let site = self.site(decision.parent_function_id, decision.instruction_pc);
                if let InlineAdmission::Rejected { reason } = decision.admission {
                    add(&mut site.not_selected, 1);
                    add(site.planner_rejections.entry(reason).or_default(), 1);
                } else {
                    add(&mut site.selected, 1);
                    add(&mut site.absolute_charge, decision.instructions.into());
                    add(
                        &mut site.cumulative_charge,
                        decision.admission.charge(decision.instructions).into(),
                    );
                    add(
                        &mut site.selected_without_splice,
                        u64::from(decision.retained_splices == 0),
                    );
                }
            }
            Observation::PreHook(tier) => add(
                &mut self.compilation.entry(tier).or_default().pre_hook_exits,
                1,
            ),
            Observation::Compile(tier, generated) => {
                let c = self.compilation.entry(tier).or_default();
                add(&mut c.attempts, 1);
                add(&mut c.generations, u64::from(generated));
            }
            Observation::Declined(tier) => add(
                &mut self.compilation.entry(tier).or_default().install_declines,
                1,
            ),
            Observation::Candidate(fid, pc, sample, reason) => {
                let site = self.site(fid, pc);
                site.sample = sample.or(site.sample);
                if let Some(reason) = reason {
                    add(&mut site.rejected, 1);
                    add(self.bake_rejections.entry(reason).or_default(), 1);
                } else {
                    add(&mut site.prepared, 1);
                }
            }
            Observation::Lowered(fid, pc, inlined) => {
                let site = self.site(fid, pc);
                if inlined {
                    add(&mut site.inlined, 1);
                } else {
                    add(&mut site.lowering_rejections, 1);
                }
            }
            Observation::Direct => add(&mut self.direct_call_lowerings, 1),
            Observation::Native => add(&mut self.native_call_lowerings, 1),
            Observation::Bail => add(&mut self.bails, 1),
            Observation::GenerationDeopt => add(&mut self.generation_deopts, 1),
            Observation::InlineFrame => add(&mut self.inline_deopt_frames, 1),
            Observation::Store(count) => add(&mut self.property_stores, count),
        }
    }

    pub(super) fn merge(&mut self, other: Self) {
        for (tier, counts) in other.compilation {
            let c = self.compilation.entry(tier).or_default();
            add(&mut c.pre_hook_exits, counts.pre_hook_exits);
            add(&mut c.attempts, counts.attempts);
            add(&mut c.generations, counts.generations);
            add(&mut c.install_declines, counts.install_declines);
        }
        for (fid, sites) in other.inline_sites {
            for (pc, counts) in sites {
                let s = self.site(fid, pc);
                s.sample = counts.sample.or(s.sample);
                add(&mut s.selected, counts.selected);
                add(&mut s.not_selected, counts.not_selected);
                add(&mut s.absolute_charge, counts.absolute_charge);
                add(&mut s.cumulative_charge, counts.cumulative_charge);
                for (reason, count) in counts.planner_rejections {
                    add(s.planner_rejections.entry(reason).or_default(), count);
                }
                add(
                    &mut s.selected_without_splice,
                    counts.selected_without_splice,
                );
                add(&mut s.prepared, counts.prepared);
                add(&mut s.rejected, counts.rejected);
                add(&mut s.inlined, counts.inlined);
                add(&mut s.lowering_rejections, counts.lowering_rejections);
            }
        }
        for (reason, count) in other.bake_rejections {
            add(self.bake_rejections.entry(reason).or_default(), count);
        }
        add(&mut self.direct_call_lowerings, other.direct_call_lowerings);
        add(&mut self.native_call_lowerings, other.native_call_lowerings);
        add(&mut self.bails, other.bails);
        add(&mut self.generation_deopts, other.generation_deopts);
        add(&mut self.inline_deopt_frames, other.inline_deopt_frames);
        add(&mut self.property_stores, other.property_stores);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jit_debug::{JIT_DEBUG_EVENT_LIMIT, JitDebugReport, JitDebugRequest, JitDebugState};

    fn candidate(n: u32) -> JitDebugEvent {
        JitDebugEvent::InlineCandidate {
            caller_function_id: 41,
            instruction_pc: 7,
            tier: JitDebugTier::Optimizing,
            callee_function_id: Some(42),
            sample: Some(JitCallSample {
                executions: n,
                caller_entries: 3,
            }),
            bake_rejection: (n == 7).then_some(JitInlineRejectionReason::DepthLimit),
        }
    }

    #[test]
    fn omission_and_batch_boundaries_preserve_decisions_without_summing_samples() {
        let mut state = JitDebugState::new(JitDebugRequest::events());
        let tier = JitDebugTier::Optimizing;
        for _ in 0..JIT_DEBUG_EVENT_LIMIT {
            let event = candidate(3);
            state.record((&event).into(), || event);
        }
        for observation in [
            Observation::from(&candidate(7)),
            Observation::PreHook(tier),
            Observation::Compile(tier, false),
            Observation::Compile(tier, true),
            Observation::Declined(tier),
            Observation::Lowered(41, 7, true),
            Observation::Lowered(41, 7, false),
            Observation::GenerationDeopt,
            Observation::Bail,
        ] {
            state.record(observation, || panic!("detail after truncation"));
        }
        let first = state.take_report().unwrap();
        assert_eq!(first.dropped_events(), 9);
        let totals = first.totals();
        assert_eq!(totals.unique_inline_sites(), 1);
        assert_eq!(
            totals.compilation[&tier],
            JitCompilationTotals {
                pre_hook_exits: 1,
                attempts: 2,
                generations: 1,
                install_declines: 1
            }
        );
        assert_eq!((totals.bails, totals.generation_deopts), (1, 1));
        let site = &totals.inline_sites[&41][&7];
        assert_eq!(
            (
                site.prepared,
                site.rejected,
                site.inlined,
                site.lowering_rejections
            ),
            (JIT_DEBUG_EVENT_LIMIT as u64, 1, 1, 1)
        );
        assert_eq!(site.sample.unwrap().executions, 7);
        let json = serde_json::to_value(totals).unwrap();
        assert_eq!(json["bakeRejections"][0]["reason"]["kind"], "depthLimit");
        assert_eq!(json["bakeRejections"][0]["count"], 1);
        let combined = first.merged(JitDebugReport::from_events(vec![candidate(9)]));
        assert_eq!(combined.dropped_events(), 10);
        let site = &combined.totals().inline_sites[&41][&7];
        assert_eq!(site.sample.unwrap().executions, 9);
        assert_eq!(site.prepared, JIT_DEBUG_EVENT_LIMIT as u64 + 1);
        assert_eq!(
            state.take_report().unwrap().totals(),
            &JitDebugTotals::default()
        );
    }

    #[test]
    fn per_arm_decisions_preserve_charges_and_limits_when_merged() {
        let decision = crate::jit_debug::JitInlinePlanDecision {
            parent_function_id: 41,
            instruction_pc: 7,
            callee_function_id: 42,
            target_index: Some(1),
            instructions: 151,
            admission: InlineAdmission::Repeated,
            retained_splices: 2,
        };
        let mut totals = JitDebugTotals::default();
        for _ in 0..2 {
            let mut batch = JitDebugTotals::default();
            batch.observe(Observation::Plan(decision));
            batch.observe(Observation::Plan(crate::jit_debug::JitInlinePlanDecision {
                target_index: Some(0),
                admission: InlineAdmission::Rejected {
                    reason: InlineLimit::CumulativeBudget,
                },
                retained_splices: 0,
                ..decision
            }));
            totals.merge(batch);
        }
        let site = &totals.inline_sites[&41][&7];
        assert_eq!(
            (
                site.selected,
                site.not_selected,
                site.selected_without_splice
            ),
            (2, 2, 0)
        );
        assert_eq!((site.absolute_charge, site.cumulative_charge), (302, 152));
        let json = serde_json::to_value(site).unwrap();
        assert_eq!(json["plannerRejections"]["cumulativeBudget"], 2);
        let json = serde_json::to_value(decision).unwrap();
        assert_eq!(json["targetIndex"], 1);
        assert_eq!(json["admission"]["kind"], "repeated");
    }
}
