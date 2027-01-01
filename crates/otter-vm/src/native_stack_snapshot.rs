//! Source diagnostics from the one published JavaScript caller chain.
//!
//! # Contents
//! - [`FrameSite`] — one raw, unresolved activation site.
//! - [`ThrowProvenance`] — where an in-flight exception was thrown, raw until
//!   the exception crosses into Rust or is reported.
//! - [`Interpreter::capture_active_sites`] — scalar walk of the published
//!   chain, innermost first, with no source resolution.
//! - [`resolve_frame_sites`] — owned snapshots from previously captured sites.
//! - Physical and inline locations use the same frozen source coordinates.
//! - Virtual inline parents from code-owned safepoint recipes.
//!
//! # Invariants
//! Each physical JavaScript activation is visited once; host frames carry no
//! source position and are skipped. Every activation's PC identifies its
//! current source operation: suspended compiled callers resolve the exact
//! child/request return site; active helpers publish their current operation.
//! Interpreter callers stand at the call instruction.
//! Inline parents have recipes rather than physical frames. The
//! walk reads scalar metadata without allocation in the GC heap or JS reentry.
//! Captured sites name function ids and code positions only; they are
//! resolved before any code they name can be reclaimed: a throw settles them
//! into frames at its host boundary, and every report of an
//! uncaught exception resolves them before its run returns.
//!
//! # See also
//! - [`crate::stack_snapshot`] for source resolution.
//! - [`crate::Interpreter::jit_native_frames`] for the published chain.

use crate::stack_snapshot::StackFrameSnapshotView;
use crate::{ExecutionContext, Interpreter, StackFrameSnapshot};

/// One unresolved activation site from the published caller chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FrameSite {
    /// A physical activation standing at an instruction index.
    Instruction { function_id: u32, pc: u32 },
    /// A virtual inline parent recorded by a code-owned byte PC.
    Inline { function_id: u32, byte_pc: u32 },
}

impl FrameSite {
    fn function_id(self) -> u32 {
        match self {
            Self::Instruction { function_id, .. } | Self::Inline { function_id, .. } => function_id,
        }
    }

    /// Inline byte offsets must identify an instruction boundary. The
    /// frozen coordinate table suffices even when no CodeBlock exists.
    fn view<'a>(
        self,
        entry: &'a crate::execution_context::ResolvedFunction<'_>,
    ) -> Option<StackFrameSnapshotView<'a>> {
        let pc = match self {
            Self::Instruction { pc, .. } => pc as usize,
            Self::Inline { byte_pc, .. } => entry.source().code.instruction_at_byte_pc(byte_pc)?,
        };
        Some(StackFrameSnapshotView::at(entry, pc))
    }
}

/// Where an in-flight exception was thrown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ThrowProvenance {
    /// Raw sites of the activation chain at the throw, innermost first.
    Sites(Vec<FrameSite>),
    /// Frames resolved at the exception's host boundary, or carried
    /// by a completed run's failure.
    Frames(Vec<StackFrameSnapshot>),
}

impl Interpreter {
    /// Record the site of a new exception, unless a nested exception that is
    /// still propagating already owns the provenance.
    pub(crate) fn record_throw_site(&mut self) {
        if self.pending_throw_provenance.is_none() {
            let sites = self.capture_active_sites(usize::MAX);
            self.pending_throw_provenance = Some(ThrowProvenance::Sites(sites));
        }
    }

    /// Replace the pending provenance with already resolved frames.
    pub(crate) fn set_uncaught_frames(&mut self, frames: Vec<StackFrameSnapshot>) {
        self.pending_throw_provenance = Some(ThrowProvenance::Frames(frames));
    }

    /// Forget the pending provenance: a handler absorbed its exception.
    pub(crate) fn clear_throw_provenance(&mut self) {
        self.pending_throw_provenance = None;
    }

    /// Resolve pending raw sites into frames while the code they name is live.
    pub(crate) fn settle_throw_provenance(&mut self, context: &ExecutionContext) {
        if let Some(ThrowProvenance::Sites(sites)) = &self.pending_throw_provenance {
            let frames = resolve_frame_sites(context, sites, usize::MAX);
            self.pending_throw_provenance = Some(ThrowProvenance::Frames(frames));
        }
    }

    /// The pending provenance as owned frames, leaving it in place.
    pub(crate) fn pending_uncaught_frames(&self) -> Vec<StackFrameSnapshot> {
        match &self.pending_throw_provenance {
            Some(ThrowProvenance::Sites(sites)) => self.resolve_sites_in_code_space(sites),
            Some(ThrowProvenance::Frames(frames)) => frames.clone(),
            None => Vec::new(),
        }
    }

    /// Take the pending provenance as owned frames.
    pub(crate) fn take_uncaught_frames(&mut self) -> Vec<StackFrameSnapshot> {
        match self.pending_throw_provenance.take() {
            Some(ThrowProvenance::Sites(sites)) => self.resolve_sites_in_code_space(&sites),
            Some(ThrowProvenance::Frames(frames)) => frames,
            None => Vec::new(),
        }
    }

    /// Take the pending provenance, or snapshot the live chain when no throw
    /// recorded one (a failure raised outside any throw site).
    pub(crate) fn take_uncaught_frames_or_snapshot(
        &mut self,
        context: Option<&ExecutionContext>,
    ) -> Vec<StackFrameSnapshot> {
        match (&self.pending_throw_provenance, context) {
            (None, Some(context)) => self.snapshot_active_frames(context, usize::MAX),
            _ => self.take_uncaught_frames(),
        }
    }

    /// Resolved frames pending for the in-flight exception, if any.
    #[cfg(test)]
    pub(crate) fn pending_frames_for_test(&self) -> Option<&Vec<StackFrameSnapshot>> {
        match &self.pending_throw_provenance {
            Some(ThrowProvenance::Frames(frames)) => Some(frames),
            _ => None,
        }
    }

    /// Resolve sites through the VM's code space, each against the exact live
    /// chunk that owns its function; a site whose chunk is gone is skipped.
    fn resolve_sites_in_code_space(&self, sites: &[FrameSite]) -> Vec<StackFrameSnapshot> {
        sites
            .iter()
            .filter_map(|site| {
                let entry = self.entry_function(None, site.function_id()).ok()?;
                Some(site.view(&entry)?.into_snapshot())
            })
            .collect()
    }

    pub(crate) fn snapshot_active_frames(
        &self,
        context: &ExecutionContext,
        limit: usize,
    ) -> Vec<StackFrameSnapshot> {
        resolve_frame_sites(context, &self.capture_active_sites(limit), limit)
    }

    /// The innermost activations, after `skip` of them, as an error's
    /// captured stack — at most `limit` frames.
    pub(crate) fn error_stack_draft(
        &self,
        context: &ExecutionContext,
        skip: usize,
        limit: usize,
    ) -> crate::object::ErrorStackDraft {
        let mut draft = crate::object::ErrorStackDraft::default();
        let total = skip.saturating_add(limit);
        let mut index = 0;
        visit_frame_sites(context, &self.capture_active_sites(total), total, |frame| {
            if index >= skip {
                draft.push(frame);
            }
            index += 1;
            true
        });
        draft
    }

    /// Raw sites of the innermost published JavaScript activations, at most
    /// `limit` of them, innermost first.
    ///
    /// Reads only frame headers and safepoint records: no names, modules,
    /// source positions or allocations beyond the returned vector.
    pub(crate) fn capture_active_sites(&self, limit: usize) -> Vec<FrameSite> {
        let mut sites = Vec::new();
        for (address, child) in self.jit_native_frames_with_children() {
            if sites.len() >= limit {
                break;
            }
            // SAFETY: every published record stays live while it is linked.
            let native = unsafe { &*address };
            // A Host child owns its compiled caller's return anchor even
            // though it has no JS source.
            if native.header.kind == crate::native_abi::NativeFrameKind::Host {
                continue;
            }
            let anchor = self.jit_child_return_pc(native, child);
            let call = self
                .jit_anchored_safepoint(native, anchor)
                .expect("published source anchor must resolve exactly");
            // Inline parents recorded outermost first; the innermost one is
            // the most recent activation.
            if let Some(record) = &call {
                sites.extend(
                    record
                        .inline_frames
                        .iter()
                        .rev()
                        .map(|frame| FrameSite::Inline {
                            function_id: frame.function_id,
                            byte_pc: frame.byte_pc,
                        }),
                );
            }
            sites.push(FrameSite::Instruction {
                function_id: native.header.function_id,
                pc: self.jit_frame_source_pc(native, anchor, call.as_deref()),
            });
        }
        sites
    }

    pub(crate) fn visit_active_frame_snapshots(
        &self,
        context: &ExecutionContext,
        limit: usize,
        visit: impl FnMut(StackFrameSnapshotView<'_>) -> bool,
    ) {
        visit_frame_sites(context, &self.capture_active_sites(limit), limit, visit);
    }
}

/// Owned snapshots of `sites` (innermost first), at most `limit` frames.
pub(crate) fn resolve_frame_sites(
    context: &ExecutionContext,
    sites: &[FrameSite],
    limit: usize,
) -> Vec<StackFrameSnapshot> {
    let mut result = Vec::new();
    visit_frame_sites(context, sites, limit, |frame| {
        result.push(frame.into_snapshot());
        true
    });
    result
}

fn visit_frame_sites(
    context: &ExecutionContext,
    sites: &[FrameSite],
    limit: usize,
    mut visit: impl FnMut(StackFrameSnapshotView<'_>) -> bool,
) {
    let mut remaining = limit;
    for &site in sites {
        if remaining == 0 {
            break;
        }
        let entry = context.resolve_function(site.function_id()).ok();
        let view = match entry.as_ref() {
            Some(entry) => {
                let Some(view) = site.view(entry) else {
                    continue;
                };
                view
            }
            None if matches!(site, FrameSite::Instruction { .. }) => StackFrameSnapshotView {
                function_id: site.function_id(),
                function_name: "<unknown>",
                module: context.module_name(),
                span: (0, 0),
                source: None,
            },
            None => continue,
        };
        if !visit(view) {
            break;
        }
        remaining -= 1;
    }
}
