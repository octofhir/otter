//! Logical instruction layout for shrinking a fully emitted function.
//!
//! # Contents
//! - [BodyLayout] maps instruction boundaries and relocates the body in one pass.
//!
//! # Invariants
//! - A deleted instruction maps to its next surviving successor. The exclusive
//!   end boundary is valid for ranges, never for a branch or handler target.
//! - Rewrites preserve successors. The bytecode builder compacts packed storage.
//! - All labels have been bound. Closure operands still await finalization.
//!
//! # See also
//! - [crate::compiler::Compiler::finish_body] inserts the prologue.
//! - [crate::arguments_elision] proves which copies have no observable uses.

use crate::function_context::FunctionContext;
use otter_bytecode::SpanEntry;

pub(crate) struct BodyLayout {
    boundaries: Vec<u32>,
}

impl BodyLayout {
    pub(crate) fn new(keep: impl ExactSizeIterator<Item = bool>) -> Self {
        let mut boundaries = Vec::with_capacity(keep.len() + 1);
        let mut next = 0;
        for retained in keep {
            boundaries.push(next);
            next += u32::from(retained);
        }
        boundaries.push(next);
        Self { boundaries }
    }

    fn pc(&self, old: u32) -> u32 {
        self.boundaries[old as usize]
    }

    fn end(&self) -> u32 {
        *self.boundaries.last().expect("end boundary")
    }

    fn target(&self, old: u32) -> u32 {
        let pc = self.pc(old);
        assert!(pc < self.end(), "branch past end of function");
        pc
    }

    fn retained(&self, old: u32) -> bool {
        self.pc(old) != self.pc(old + 1)
    }

    fn relocate_edge(&self, old: u32, delta: i32) -> i32 {
        let destination = (old + 1).checked_add_signed(delta).expect("bound label");
        let distance = i64::from(self.target(destination)) - i64::from(self.pc(old) + 1);
        i32::try_from(distance).expect("compaction cannot lengthen a jump")
    }

    fn relocate_spans(&self, spans: &mut Vec<SpanEntry>) {
        // A run starting on removed instructions can still cover a retained
        // instruction. At a collapsed boundary the last run owns that point.
        spans.retain_mut(|entry| {
            entry.pc = self.pc(entry.pc);
            entry.pc < self.end()
        });
        spans.dedup_by(|later, earlier| {
            if later.pc != earlier.pc {
                return false;
            }
            earlier.span = later.span;
            true
        });
        spans.dedup_by_key(|entry| entry.span);
    }

    fn relocate_site(&self, site: &mut u32) -> bool {
        if !self.retained(*site) {
            return false;
        }
        *site = self.pc(*site);
        true
    }

    pub(crate) fn apply(&self, function: &mut FunctionContext) {
        assert_eq!(function.code.len() + 1, self.boundaries.len());
        function.code.retain(
            |pc| self.retained(pc),
            |pc, delta| self.relocate_edge(pc, delta),
        );
        self.relocate_spans(&mut function.spans);
        function
            .number_hint_sites
            .retain_mut(|pc| self.relocate_site(pc));
        function
            .class_hint_sites
            .retain_mut(|(pc, _)| self.relocate_site(pc));
        function
            .closure_ctx_patches
            .retain_mut(|(pc, _)| self.relocate_site(pc));
        function.code.handlers.retain_mut(|handler| {
            handler.start = self.pc(handler.start);
            handler.end = self.pc(handler.end);
            if handler.start == handler.end {
                return false;
            }
            handler.target = self.target(handler.target);
            true
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collapsed_span_runs_keep_the_last_change_and_drop_the_end() {
        let layout = BodyLayout::new([false, true, false, true, false, true, false].into_iter());
        let mut spans = [(0, 1), (1, 2), (2, 3), (3, 2), (4, 4), (6, 5)]
            .map(|(pc, line)| SpanEntry {
                pc,
                span: (line, line + 1),
            })
            .to_vec();
        layout.relocate_spans(&mut spans);
        assert_eq!(
            spans,
            [
                SpanEntry {
                    pc: 0,
                    span: (2, 3)
                },
                SpanEntry {
                    pc: 2,
                    span: (4, 5)
                }
            ]
        );
    }

    #[test]
    fn jumps_into_a_deleted_run_land_at_the_next_instruction_in_both_directions() {
        let layout = BodyLayout::new([true, false, true, false, false, true].into_iter());
        for (pc, delta, expected) in [(0, 2, 1), (5, -5, -2), (2, 0, 0)] {
            assert_eq!(layout.relocate_edge(pc, delta), expected);
        }
    }
}
