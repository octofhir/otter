//! Source resolution for owned and borrowed JavaScript stack views.
//!
//! Error reporting needs a complete owned stack, while bounded diagnostic
//! samplers must inspect frame metadata before allocating owned strings. This
//! module keeps both paths on one frame-resolution implementation.
//!
//! # Contents
//! - [`StackFrameSnapshotView`] borrows one resolved instruction and its source.
//! - `native_stack_snapshot` uses this source resolver for owned and borrowed walks.
//!
//! # Invariants
//! - Foreign function ids are resolved through their owning execution context.
//! - Source positions use the shared compiler span table in logical PCs.
//! - A borrowed view lives only for its callback invocation; it never outlives
//!   an owned sibling context used to resolve that frame.
//! - Each site already names the instruction to report. A suspended caller
//!   stays at its call instruction until completion.
//!
//! # See also
//! - [`crate::run_control::StackFrameSnapshot`]
//! - [`crate::cpu_profile`]

use crate::execution_context::ResolvedFunction;

/// Borrowed metadata for one active JavaScript frame.
#[derive(Debug, Clone, Copy)]
pub(crate) struct StackFrameSnapshotView<'a> {
    /// VM-global function id.
    pub(crate) function_id: u32,
    /// Source-declared function name or the canonical unknown marker.
    pub(crate) function_name: &'a str,
    /// Per-function module URL, falling back to the owning module name.
    pub(crate) module: &'a str,
    /// Source byte span at the sampled instruction.
    pub(crate) span: (u32, u32),
    /// Source retained by this exact owning code chunk, never an ambient URL map.
    pub(crate) source: Option<&'a crate::source_registry::ModuleSource>,
}

impl<'a> StackFrameSnapshotView<'a> {
    pub(crate) fn at(entry: &'a ResolvedFunction<'_>, instruction: usize) -> Self {
        let function = entry.source();
        let pc = if instruction < function.code.len() {
            instruction as u32
        } else {
            0
        };
        let module = entry.module_url();
        Self {
            function_id: entry.id,
            function_name: function.name.as_str(),
            module,
            span: function.spans.span_at(pc).unwrap_or(function.span),
            source: entry.owner.source(module),
        }
    }

    pub(crate) fn into_snapshot(self) -> crate::StackFrameSnapshot {
        crate::StackFrameSnapshot {
            function_id: self.function_id,
            function_name: self.function_name.to_owned(),
            module: self.module.to_owned(),
            span: self.span,
            source_position: self.source.and_then(|source| {
                let (line, column) = source.line_col(self.span.0);
                Some(crate::ErrorSourcePosition {
                    script_name: self.module.to_owned(),
                    line_number: line,
                    start_column: column.saturating_sub(1),
                    source_line: source.line_source(line)?,
                })
            }),
        }
    }

    pub(crate) fn into_call_site(self) -> crate::CallSiteInfo {
        let (line, column, source_line) = self
            .source
            .and_then(|source| {
                let (line, column) = source.line_col(self.span.0);
                Some((line, column, Some(source.line_text(line)?.to_owned())))
            })
            .unwrap_or_default();
        let text = |n| self.source?.line_text(n).map(str::to_owned);
        let source_line_before = line.checked_sub(1).and_then(text);
        let source_lines_after: Vec<_> = (1..=8)
            .filter_map(|offset| text(line.saturating_add(offset)))
            .collect();
        crate::CallSiteInfo {
            function_name: self.function_name.to_owned(),
            script_name: self.module.to_owned(),
            line_number: line,
            column_number: column,
            column,
            source_line,
            source_line_before,
            source_line_after: source_lines_after.first().cloned(),
            source_lines_after,
        }
    }
}
