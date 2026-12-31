//! Which inline candidates one optimizing compilation builds in place of
//! their calls.
//!
//! The compiled function's call sites are candidates, and an admitted
//! candidate's own call sites are candidates below it. Every candidate has a
//! frequency, how often its call runs per run of the compiled function (the
//! product of the per-entry call frequencies along its path), and a size in
//! bytecode instructions: its own body's. The bodies it calls are candidates
//! of their own, each sized and charged when it is admitted, so what a
//! callee's own optimized code happened to inline never decides whether the
//! callee is built in place: that would make the choice depend on which
//! function finished compiling first.
//!
//! Preparation and graph construction use one policy on distinct trees.
//! Feedback predicts viable paths before snapshot allocation. Construction
//! charges the bodies that actually survived preparation and have linkage.
//!
//! # Contents
//! - [`InlineCandidate`] / [`InlineTree`] — one candidate and the tree that
//!   lists a body's candidates.
//! - [`InlineAdmission`] is the planner's decision for each offered identity.
//! - [`choose_inlined`] visits only funded parents, in deterministic order.
//!
//! # Invariants
//! - A candidate below [`crate::jit::JIT_MIN_INLINING_FREQUENCY`] is never
//!   admitted unless it is small, nor is anything below it. A small body
//!   costs no more built in place than its call does, and the frequencies
//!   come from runs before the function was optimized, which may not have
//!   reached a branch that later turns hot.
//! - A small body (at most [`crate::jit::JIT_SMALL_INLINE_INSTRUCTIONS`]) is
//!   admitted as soon as it is reached and charges only the absolute budget,
//!   [`crate::jit::JIT_MAX_INLINED_INSTRUCTIONS_ABSOLUTE`].
//! - Other bodies are admitted in decreasing frequency per instruction of
//!   their size while the cumulative budget,
//!   [`crate::jit::JIT_MAX_INLINED_INSTRUCTIONS_CUMULATIVE`], holds their
//!   charge with a fifth more in reserve. For a target observed at least twice
//!   per root entry, the cumulative charge is half its size, rounded up.
//!   The absolute code-growth limit charges every body in full, and the
//!   bodies below an admitted one still compete for their own space. A body that does not fit is skipped and smaller
//!   ones are still tried.
//! - A body that is not small, runs at most once per run of the compiled
//!   function and itself makes more than
//!   [`crate::jit::JIT_MAX_INLINED_CALLEE_INVOKES`] calls per entry is never
//!   admitted: building it in place saves one call, and it is compiled on
//!   its own, where its calls have a budget.
//! - Only an admitted body's own candidates become candidates.
//! - A site without call feedback has an unknown frequency; unknown
//!   candidates rank below every known one, smaller first. A missing link
//!   makes the whole path frequency unknown. Depth limits bound even chains
//!   of zero-cost bodies. A candidate identity is paid at most once.
//! - A candidate that already runs [`crate::jit::JIT_INLINE_RECURSION`] times
//!   on its inline path is never admitted: the graph builder would not build
//!   it.
//!
//! # See also
//! - `otter_jit::graph::inline_plan` lists prepared bodies as the tree.
//! - `crate::interp::inline_snapshot_budget` lists feedback as the tree.

#![forbid(unsafe_code)]

use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::hash::Hash;

use rustc_hash::FxHashMap;
use serde::Serialize;

use crate::jit::{
    JIT_INLINE_RECURSION, JIT_MAX_INLINED_CALLEE_INVOKES, JIT_MAX_INLINED_INSTRUCTIONS_ABSOLUTE,
    JIT_MAX_INLINED_INSTRUCTIONS_CUMULATIVE, JIT_MIN_INLINING_FREQUENCY,
    JIT_SMALL_INLINE_INSTRUCTIONS,
};

/// One body that may be built in place of its call.
#[derive(Debug, Clone)]
pub struct InlineCandidate<K> {
    /// The tree's identity of the candidate.
    pub key: K,
    /// Calls per entry of the body holding the site, when it has feedback.
    pub site_frequency: Option<f32>,
    /// Bytecode instructions of the candidate's own body.
    pub instructions: u32,
    /// Calls the candidate's own body makes per entry, summed over its call
    /// sites with feedback.
    pub invokes: f32,
    /// How many bodies on the candidate's inline path, the compiled function
    /// included, run its function.
    pub recursion: usize,
}

/// The candidates of every body.
pub trait InlineTree {
    /// Identity of one candidate; the compiled function has none.
    type Key: Clone + Eq + Hash;

    /// The candidates of the body `body` names, `None` for the compiled
    /// function, in a deterministic order.
    fn candidates(&mut self, body: Option<&Self::Key>) -> Vec<InlineCandidate<Self::Key>>;
}

/// Why an offered path cannot enter the optimizing plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum InlineLimit {
    /// The next frame would exceed the nesting bound for its size.
    Depth,
    /// The function is already present too often on this path.
    Recursion,
    /// The measured frequency per root entry is too low.
    LowFrequency,
    /// A rarely entered body would bring too many additional calls.
    CalleeInvokes,
    /// The discounted charge and reserve exceed the cumulative budget.
    CumulativeBudget,
    /// The full size would exceed the absolute growth bound.
    AbsoluteBudget,
}

/// Final funding state. A selected body can still fail to splice.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum InlineAdmission {
    /// A small body consumes only absolute growth.
    Small,
    /// A ranked body pays its full cost.
    Ranked,
    /// Repeated execution earns the half-size cumulative charge.
    Repeated,
    /// No cost was charged and no descendants were offered.
    Rejected {
        /// Decisive policy bound.
        reason: InlineLimit,
    },
}

impl InlineAdmission {
    /// Whether construction may attempt the splice.
    #[must_use]
    pub fn selected(self) -> bool {
        !matches!(self, Self::Rejected { .. })
    }

    /// Cumulative instruction charge, excluding temporary headroom.
    #[must_use]
    pub fn charge(self, instructions: u32) -> u32 {
        match self {
            Self::Small | Self::Rejected { .. } => 0,
            Self::Ranked => instructions,
            Self::Repeated => instructions.div_ceil(2),
        }
    }
}

/// Depth allowed for this many instructions, including the candidate.
#[must_use]
pub fn depth_limit(instructions: u32) -> u8 {
    if instructions <= JIT_SMALL_INLINE_INSTRUCTIONS {
        crate::jit::JIT_SMALL_INLINE_DEPTH
    } else {
        crate::jit::JIT_INLINE_DEPTH
    }
}

/// Observations along one path. A missing sample cannot be replaced by
/// the parent's execution rate or by a later descendant's local count.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Demand {
    frequency: Option<f32>,
    depth: u8,
}

impl Demand {
    pub(crate) const ROOT: Self = Self {
        frequency: Some(1.0),
        depth: 0,
    };

    pub(crate) fn descend(self, instructions: u32, site: Option<f32>) -> Result<Self, InlineLimit> {
        if self.depth >= depth_limit(instructions) {
            return Err(InlineLimit::Depth);
        }
        let frequency = self
            .frequency
            .zip(site)
            .map(|(parent, site)| parent * site)
            .filter(|f| f.is_finite() && *f >= 0.0);
        if instructions > JIT_SMALL_INLINE_INSTRUCTIONS
            && frequency.is_some_and(|f| f < JIT_MIN_INLINING_FREQUENCY)
        {
            return Err(InlineLimit::LowFrequency);
        }
        Ok(Self {
            frequency,
            depth: self.depth + 1,
        })
    }
}

struct Queued<K> {
    key: K,
    demand: Demand,
    size: u32,
    order: usize,
}

impl<K> Queued<K> {
    fn score(&self) -> Option<f32> {
        self.demand
            .frequency
            .map(|frequency| frequency / self.size.max(1) as f32)
    }
}

impl<K> PartialEq for Queued<K> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl<K> Eq for Queued<K> {}

impl<K> PartialOrd for Queued<K> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl<K> Ord for Queued<K> {
    /// Greater is admitted first.
    fn cmp(&self, other: &Self) -> Ordering {
        match (self.score(), other.score()) {
            (Some(a), Some(b)) => a.total_cmp(&b),
            (Some(_), None) => Ordering::Greater,
            (None, Some(_)) => Ordering::Less,
            (None, None) => other.size.cmp(&self.size),
        }
        .then_with(|| other.order.cmp(&self.order))
    }
}

struct Chooser<'t, T: InlineTree> {
    tree: &'t mut T,
    queue: BinaryHeap<Queued<T::Key>>,
    decisions: FxHashMap<T::Key, InlineAdmission>,
    total: u32,
    cumulative: u32,
    order: usize,
}

impl<T: InlineTree> Chooser<'_, T> {
    fn offer_candidates(&mut self, body: Option<&T::Key>, parent: Demand) {
        for candidate in self.tree.candidates(body) {
            let InlineCandidate {
                key,
                site_frequency,
                instructions,
                invokes,
                recursion,
            } = candidate;
            if self.decisions.contains_key(&key) {
                continue;
            }
            let demand = if recursion >= JIT_INLINE_RECURSION {
                Err(InlineLimit::Recursion)
            } else {
                parent.descend(instructions, site_frequency)
            };
            let demand = match demand {
                Ok(demand) => demand,
                Err(reason) => {
                    self.decisions
                        .insert(key, InlineAdmission::Rejected { reason });
                    continue;
                }
            };
            if instructions <= JIT_SMALL_INLINE_INSTRUCTIONS {
                self.decide(key, demand, instructions, InlineAdmission::Small);
            } else if invokes > JIT_MAX_INLINED_CALLEE_INVOKES
                && demand.frequency.is_none_or(|frequency| frequency <= 1.0)
            {
                self.decisions.insert(
                    key,
                    InlineAdmission::Rejected {
                        reason: InlineLimit::CalleeInvokes,
                    },
                );
            } else {
                self.queue.push(Queued {
                    key,
                    demand,
                    size: instructions,
                    order: self.order,
                });
                self.order += 1;
            }
        }
    }

    /// A single commit point for both budgets and the descendant walk.
    /// Check remaining capacity before adding even an untrusted body size.
    fn decide(&mut self, key: T::Key, demand: Demand, size: u32, admission: InlineAdmission) {
        let charge = admission.charge(size);
        let reserved = charge.saturating_add(charge / 5);
        let outcome = if size > JIT_MAX_INLINED_INSTRUCTIONS_ABSOLUTE - self.total {
            InlineAdmission::Rejected {
                reason: InlineLimit::AbsoluteBudget,
            }
        } else if reserved > JIT_MAX_INLINED_INSTRUCTIONS_CUMULATIVE - self.cumulative {
            InlineAdmission::Rejected {
                reason: InlineLimit::CumulativeBudget,
            }
        } else {
            admission
        };
        if !outcome.selected() {
            self.decisions.insert(key, outcome);
            return;
        }
        self.total += size;
        self.cumulative += charge;
        self.decisions.insert(key.clone(), outcome);
        self.offer_candidates(Some(&key), demand);
    }

    fn run(mut self) -> FxHashMap<T::Key, InlineAdmission> {
        self.offer_candidates(None, Demand::ROOT);
        while let Some(queued) = self.queue.pop() {
            if self.decisions.contains_key(&queued.key) {
                continue;
            }
            let admission = if queued
                .demand
                .frequency
                .is_some_and(|frequency| frequency >= 2.0)
            {
                InlineAdmission::Repeated
            } else {
                InlineAdmission::Ranked
            };
            self.decide(queued.key, queued.demand, queued.size, admission);
        }
        self.decisions
    }
}

/// One compact decision per offered identity, independent of debug capture.
#[must_use]
pub fn choose_inlined<T: InlineTree>(tree: &mut T) -> FxHashMap<T::Key, InlineAdmission> {
    Chooser {
        tree,
        queue: BinaryHeap::new(),
        decisions: FxHashMap::default(),
        total: 0,
        cumulative: 0,
        order: 0,
    }
    .run()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tree of named bodies: each entry lists a body's candidates.
    struct Fixture(Vec<(Option<&'static str>, Vec<InlineCandidate<&'static str>>)>);

    impl InlineTree for Fixture {
        type Key = &'static str;

        fn candidates(
            &mut self,
            body: Option<&&'static str>,
        ) -> Vec<InlineCandidate<&'static str>> {
            self.0
                .iter()
                .find(|(owner, _)| owner.as_ref() == body)
                .map(|(_, candidates)| candidates.clone())
                .unwrap_or_default()
        }
    }

    fn candidate(
        key: &'static str,
        frequency: f32,
        instructions: u32,
    ) -> InlineCandidate<&'static str> {
        InlineCandidate {
            key,
            site_frequency: Some(frequency),
            instructions,
            invokes: 0.0,
            recursion: 0,
        }
    }

    #[test]
    fn hot_bodies_take_the_budget_before_cold_ones() {
        let mut tree = Fixture(vec![
            (
                None,
                vec![
                    candidate("cold", 1.0, 200),
                    candidate("loop", 1.0, 100),
                    candidate("rare", 0.05, 40),
                    candidate("tiny", 0.01, 4),
                ],
            ),
            (Some("loop"), vec![candidate("hot", 100.0, 150)]),
        ]);
        let chosen = choose_inlined(&mut tree);
        // `loop` ranks above `cold` (1/100 > 1/200) and exposes `hot`, which
        // then fills the budget before `cold`; `rare` is too rare; a small
        // body is always taken.
        assert!(chosen["loop"].selected() && chosen["hot"].selected() && chosen["tiny"].selected());
        assert!(!chosen["cold"].selected() && !chosen["rare"].selected());
    }

    #[test]
    fn repeatedly_called_targets_can_admit_more_bodies_within_the_growth_limit() {
        let arms = |frequency| {
            Fixture(vec![(
                None,
                ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l"]
                    .map(|key| candidate(key, frequency, 150))
                    .to_vec(),
            )])
        };
        let cold = choose_inlined(&mut arms(1.0))
            .into_values()
            .filter(|d| d.selected())
            .count();
        let hot = choose_inlined(&mut arms(4.0))
            .into_values()
            .filter(|d| d.selected())
            .count();
        assert!(hot > cold);
        assert!(hot * 150 <= JIT_MAX_INLINED_INSTRUCTIONS_ABSOLUTE as usize);
        assert!(hot < 12);
    }

    #[test]
    fn a_once_entered_body_that_makes_many_calls_is_compiled_on_its_own() {
        let calling = |key, frequency, invokes| InlineCandidate {
            invokes,
            ..candidate(key, frequency, 60)
        };
        let mut tree = Fixture(vec![(
            None,
            vec![
                calling("driver", 1.0, 400.0),
                calling("hot", 300.0, 6.0),
                calling("plain", 1.0, 2.0),
            ],
        )]);
        let chosen = choose_inlined(&mut tree);
        // The driver saves one call; the hot body saves hundreds.
        assert_eq!(
            chosen["driver"],
            InlineAdmission::Rejected {
                reason: InlineLimit::CalleeInvokes
            }
        );
        assert!(chosen["hot"].selected() && chosen["plain"].selected());
    }

    #[test]
    fn missing_evidence_cannot_outbid_observed_paths_or_claim_repetition() {
        let mut missing = candidate("parent", 1.0, 4);
        missing.site_frequency = None;
        let mut tree = Fixture(vec![
            (
                None,
                vec![missing, candidate("a", 0.2, 140), candidate("b", 0.2, 140)],
            ),
            (
                Some("parent"),
                vec![
                    candidate("unknown", 10.0, 60),
                    InlineCandidate {
                        invokes: 20.0,
                        ..candidate("busy", 10.0, 60)
                    },
                ],
            ),
        ]);
        let plan = choose_inlined(&mut tree);
        assert_eq!(plan["a"], InlineAdmission::Ranked);
        assert_eq!(plan["b"], InlineAdmission::Ranked);
        assert_eq!(
            plan["unknown"],
            InlineAdmission::Rejected {
                reason: InlineLimit::CumulativeBudget
            }
        );
        assert_eq!(
            plan["busy"],
            InlineAdmission::Rejected {
                reason: InlineLimit::CalleeInvokes
            }
        );
    }

    #[test]
    fn one_charge_per_identity_and_checked_limits() {
        let mut tree = Fixture(vec![
            (
                None,
                vec![
                    candidate("hot", 2.0, 151),
                    candidate("hot", 2.0, 151),
                    candidate("other", 1.0, 160),
                    candidate("large", 1.0, u32::MAX),
                    InlineCandidate {
                        recursion: JIT_INLINE_RECURSION,
                        ..candidate("recursive", 1.0, 2)
                    },
                ],
            ),
            (Some("recursive"), vec![candidate("hidden", 100.0, 1)]),
        ]);
        let plan = choose_inlined(&mut tree);
        assert_eq!(plan["hot"], InlineAdmission::Repeated);
        assert_eq!(plan["hot"].charge(151), 76);
        assert_eq!(plan["other"], InlineAdmission::Ranked);
        assert_eq!(
            plan["large"],
            InlineAdmission::Rejected {
                reason: InlineLimit::AbsoluteBudget
            }
        );
        assert_eq!(
            plan["recursive"],
            InlineAdmission::Rejected {
                reason: InlineLimit::Recursion
            }
        );
        assert!(!plan.contains_key("hidden"));
    }

    #[test]
    fn depth_bounds_the_walk_even_for_zero_cost_descendants() {
        struct Chain;
        impl InlineTree for Chain {
            type Key = u8;
            fn candidates(&mut self, body: Option<&u8>) -> Vec<InlineCandidate<u8>> {
                vec![InlineCandidate {
                    key: body.copied().unwrap_or(0) + 1,
                    site_frequency: None,
                    instructions: 0,
                    invokes: 0.0,
                    recursion: 0,
                }]
            }
        }
        let plan = choose_inlined(&mut Chain);
        let limit = depth_limit(0);
        assert_eq!(plan.len(), usize::from(limit) + 1);
        assert_eq!(plan[&limit], InlineAdmission::Small);
        assert_eq!(
            plan[&(limit + 1)],
            InlineAdmission::Rejected {
                reason: InlineLimit::Depth
            }
        );
    }
}
