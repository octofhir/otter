//! Which prepared inline bodies one optimizing compilation builds in place
//! of their calls.
//!
//! The snapshot of the compiled function holds a tree of prepared bodies:
//! each call or method site with a baked body is a candidate, and each
//! candidate's own sites are candidates below it. The choice is
//! [`otter_vm::jit_inline_plan::choose_inlined`] over that tree, the same
//! choice that decided which bodies to prepare.
//!
//! # Contents
//! - [`decisions`] relates the planner selection to final graph origins.
//! - [`InlinePlan`] retains one typed funding decision per offered snapshot.
//!
//! # Invariants
//! - A candidate's site frequency is its caller snapshot's baked frequency
//!   for that exact target, including its observed share at a polymorphic
//!   site. Its cost is the candidate body's own bytecode size.
//! - Method candidates require a generated call plan; Template-only leaf
//!   bodies do not enter the Graph inline budget.
//! - Sites are offered in byte PC order, then by function: map order never
//!   decides a tie.
//!
//! # See also
//! - [`super::builder`] builds an admitted body where its call stands.
//! - `otter_vm::interp::inline_snapshot_budget` prepares the candidates.

use std::sync::Arc;

use otter_vm::jit::JitCompileSnapshot;
use otter_vm::jit_inline_plan::{InlineAdmission, InlineCandidate, InlineTree, choose_inlined};
use rustc_hash::FxHashMap;
use smallvec::SmallVec;

/// The prepared bodies one compilation inlines, by snapshot identity.
#[derive(Debug, Default)]
pub(crate) struct InlinePlan {
    funding: FxHashMap<*const JitCompileSnapshot, InlineAdmission>,
}

/// The functions of the bodies an inline path runs through.
type Path = SmallVec<[u32; 8]>;

/// The prepared bodies as a candidate tree.
struct SnapshotTree<'a> {
    root: &'a JitCompileSnapshot,
    /// Each offered body and the functions on its path, itself excluded.
    bodies: FxHashMap<*const JitCompileSnapshot, (&'a JitCompileSnapshot, Path)>,
}

impl InlineTree for SnapshotTree<'_> {
    type Key = *const JitCompileSnapshot;

    fn candidates(&mut self, body: Option<&Self::Key>) -> Vec<InlineCandidate<Self::Key>> {
        let (view, mut path) = match body {
            None => (self.root, Path::new()),
            Some(key) => self.bodies[key].clone(),
        };
        path.push(view.code_block.id);
        sites(view)
            .into_iter()
            .map(|(_, _, body)| {
                let key = Arc::as_ptr(body);
                self.bodies.insert(key, (body.as_ref(), path.clone()));
                InlineCandidate {
                    key,
                    site_frequency: body.inline_frequency,
                    instructions: body.code_block.instruction_count(),
                    invokes: body.invokes,
                    recursion: path
                        .iter()
                        .filter(|&&function_id| function_id == body.code_block.id)
                        .count(),
                }
            })
            .collect()
    }
}

impl InlinePlan {
    /// Choose the bodies the compilation of `root` inlines.
    #[must_use]
    pub(crate) fn choose(root: &JitCompileSnapshot) -> Self {
        let mut tree = SnapshotTree {
            root,
            bodies: FxHashMap::default(),
        };
        Self {
            funding: choose_inlined(&mut tree),
        }
    }

    /// Whether `body` was chosen.
    #[must_use]
    pub(crate) fn admits(&self, body: &JitCompileSnapshot) -> bool {
        self.funding
            .get(&std::ptr::from_ref(body))
            .is_some_and(|d| d.selected())
    }
}

/// Use exactly the planner's target eligibility and ordering for diagnostics.
fn sites(view: &JitCompileSnapshot) -> Vec<(u32, Option<u32>, &Arc<JitCompileSnapshot>)> {
    let plain = view
        .inline_callees
        .iter()
        .map(|(&byte_pc, callee)| (byte_pc, None, &callee.body));
    let methods = view.method_targets.iter().flat_map(|(&byte_pc, methods)| {
        methods.iter().filter_map(move |method| {
            method.callee.as_ref()?;
            Some((byte_pc, Some(method.target_index), method.body.as_ref()?))
        })
    });
    let mut sites: Vec<(u32, Option<u32>, &Arc<JitCompileSnapshot>)> =
        plain.chain(methods).collect();
    sites.sort_by_key(|&(byte_pc, arm, body)| (byte_pc, body.code_block.id, arm));
    sites
}

/// Only committed parent origins contribute sites. Count each retained
/// splice separately, including duplicates introduced by loop peeling.
pub(super) fn decisions(
    root: &JitCompileSnapshot,
    built: &super::builder::Built,
) -> Vec<otter_vm::JitCompilerDiagnostic> {
    let mut splices = FxHashMap::default();
    for (body, snapshot) in built.graph.inlined.iter().zip(&built.inline_views) {
        let key = (
            usize::from(body.parent),
            body.call_byte_pc,
            Arc::as_ptr(snapshot),
        );
        *splices.entry(key).or_insert(0u32) += 1;
    }
    let mut diagnostics = Vec::new();
    for (parent, view) in std::iter::once(root)
        .chain(built.inline_views.iter().map(Arc::as_ref))
        .enumerate()
    {
        for (byte_pc, target_index, body) in sites(view) {
            let Ok(index) = view
                .instructions
                .binary_search_by_key(&byte_pc, |instruction| instruction.byte_pc)
            else {
                continue;
            };
            let key = (parent, byte_pc, Arc::as_ptr(body));
            diagnostics.push(otter_vm::JitCompilerDiagnostic::InlinePlan(
                otter_vm::jit_debug::JitInlinePlanDecision {
                    parent_function_id: view.code_block.id,
                    instruction_pc: view.instructions[index].instruction_pc(&view.code_block),
                    callee_function_id: body.code_block.id,
                    target_index,
                    instructions: body.code_block.instruction_count(),
                    admission: built.inline_plan.funding[&Arc::as_ptr(body)],
                    retained_splices: splices.get(&key).copied().unwrap_or_default(),
                },
            ));
        }
    }
    diagnostics
}
