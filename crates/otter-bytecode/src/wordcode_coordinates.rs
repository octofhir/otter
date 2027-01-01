//! Canonical byte offsets and control flow of one frozen body.
//!
//! # Contents
//! - [Coordinates] collects offsets and edges in the existing freeze pass.
//! - [FunctionCode] translates between logical and byte PCs and exposes loop facts.
//!
//! # Invariants
//! The single index holds checkpoints, block starts, loop headers and their
//! last latches, in that order. Entry and byte offset zero are implicit on
//! straight-line bodies. Handler landings start blocks without creating loops.
//! Freeze remembers the first invalid displacement and whether any edge
//! reaches the end. Missing operands always fail structural verification.
//! Only constant indices can change in place after freeze.
//!
//! # See also
//! [super::sites] freezes the instruction array. [crate::encoding] owns widths.

#![forbid(unsafe_code)]

use super::{BodyFacts, FunctionCode, Instruction};
use crate::encoding::wordcode_instruction_bytes;
use crate::opcode_schema::{ControlFlow, SuccessorSpec, opcode_schema};
use smallvec::SmallVec;

const STRIDE: usize = 16;

pub(super) struct Coordinates {
    len: usize,
    bytes: u64,
    points: Vec<u32>,
    starts: SmallVec<[u32; 8]>,
    edges: SmallVec<[(u32, u32); 4]>,
}

impl Coordinates {
    pub(super) fn new(len: usize) -> Self {
        Self {
            len,
            bytes: 0,
            points: Vec::with_capacity(len.saturating_sub(1) / STRIDE),
            starts: SmallVec::new(),
            edges: SmallVec::new(),
        }
    }

    pub(super) fn record(
        &mut self,
        inst: &Instruction,
        overflow: &[u32],
        pc: usize,
        facts: &mut BodyFacts,
    ) {
        if pc != 0 && pc.is_multiple_of(STRIDE) {
            self.points.push(self.bytes as u32);
        }
        self.bytes += u64::from(wordcode_instruction_bytes(inst));
        let schema = opcode_schema(inst.op);
        for successor in schema.successor_shape.exact() {
            match successor {
                SuccessorSpec::RelativeTarget { operand_index, .. } => {
                    let Some(word) = inst.operand_word(overflow, *operand_index) else {
                        continue;
                    };
                    let delta = word as i32;
                    // The slice length is bounded by isize::MAX / size_of::<Instruction>().
                    let target = pc as i64 + 1 + i64::from(delta);
                    if !(0..=self.len as i64).contains(&target) {
                        facts.invalid_branch.get_or_insert((pc as u32, delta));
                    } else if target == self.len as i64 {
                        facts.may_reach_end = true;
                    } else {
                        self.starts.push(target as u32);
                        if target < pc as i64 {
                            self.edges.push((target as u32, pc as u32));
                        }
                    }
                }
                SuccessorSpec::Fallthrough => facts.may_reach_end |= pc + 1 == self.len,
                SuccessorSpec::FrameReturn => {}
            }
        }
        if pc + 1 < self.len
            && !matches!(
                schema.control_flow,
                ControlFlow::Fallthrough | ControlFlow::Call
            )
        {
            self.starts.push((pc + 1) as u32);
        }
    }

    pub(super) fn finish(
        mut self,
        facts: &mut BodyFacts,
        handlers: &[crate::ExceptionHandler],
    ) -> Box<[u32]> {
        facts.byte_len = self.bytes;
        self.starts.extend(handlers.iter().map(|h| h.target));
        if !self.starts.is_empty() {
            self.starts.push(0);
            self.starts.sort_unstable();
            self.starts.dedup();
            facts.blocks = self.starts.len() as u32;
            // Descending latches leave the last source PC first for each header.
            self.edges
                .sort_unstable_by_key(|&(header, latch)| (header, std::cmp::Reverse(latch)));
            self.edges.dedup_by_key(|e| e.0);
            self.points
                .reserve_exact(self.starts.len() + 2 * self.edges.len());
            self.points.extend_from_slice(&self.starts);
            self.points.extend(self.edges.iter().map(|e| e.0));
            self.points.extend(self.edges.iter().map(|e| e.1));
        }
        self.points.into_boxed_slice()
    }
}

impl FunctionCode {
    fn points(&self) -> &[u32] {
        &self.storage.coordinates[..self.len().saturating_sub(1) / STRIDE]
    }

    /// Canonical byte length if the entire body fits byte addressing.
    #[must_use]
    pub fn byte_len(&self) -> Option<u32> {
        self.facts().byte_len.try_into().ok()
    }

    fn group_pc(&self, group: usize) -> u32 {
        if group == 0 {
            0
        } else {
            self.points()[group - 1]
        }
    }

    /// Byte offset for a logical PC. Random lookup reads at most one group.
    #[must_use]
    pub fn instruction_byte_pc(&self, index: usize) -> Option<u32> {
        if index >= self.len() {
            return None;
        }
        self.byte_len()?;
        let group = index / STRIDE;
        let mut pc = self.group_pc(group);
        for inst in &self.instructions()[group * STRIDE..index] {
            pc += u32::from(wordcode_instruction_bytes(inst));
        }
        Some(pc)
    }

    /// Return an instruction only for an exact start, excluding the end marker.
    #[must_use]
    pub fn instruction_at_byte_pc(&self, target: u32) -> Option<usize> {
        if target >= self.byte_len()? {
            return None;
        }
        let group = self.points().partition_point(|&pc| pc <= target);
        let mut pc = self.group_pc(group);
        let mut index = group * STRIDE;
        while pc < target {
            pc += u32::from(wordcode_instruction_bytes(self.get(index)?));
            index += 1;
        }
        (pc == target).then_some(index)
    }

    /// Block starts in ascending order, including entry.
    #[must_use]
    pub fn block_starts(&self) -> &[u32] {
        let blocks = self.facts().blocks as usize;
        if blocks == 0 && !self.is_empty() {
            return &[0];
        }
        let start = self.points().len();
        &self.storage.coordinates[start..start + blocks]
    }

    fn loops(&self) -> (&[u32], &[u32]) {
        let start = self.points().len() + self.facts().blocks as usize;
        let words = &self.storage.coordinates[start..];
        words.split_at(words.len() / 2)
    }

    /// Sorted targets of strictly backward normal-flow edges.
    #[must_use]
    pub fn loop_headers(&self) -> &[u32] {
        self.loops().0
    }

    /// Last logical backward edge targeting this header.
    #[must_use]
    pub fn loop_latch(&self, header: u32) -> Option<u32> {
        let (headers, latches) = self.loops();
        Some(latches[headers.binary_search(&header).ok()?])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ExceptionHandler, FunctionCodeBuilder, Op, Operand};
    #[test]
    fn distinct_headers_retain_their_own_latches() {
        let mut builder = FunctionCodeBuilder::new();
        for _ in 0..3 {
            builder.push(Op::LoadUndefined, &[Operand::Register(0)]);
        }
        // Both edges target distinct non-entry blocks in reverse order.
        builder.push(Op::Jump, &[Operand::Imm32(-2)]);
        builder.push(Op::Jump, &[Operand::Imm32(-4)]);
        let flow = builder.finish();
        assert_eq!(flow.block_starts(), &[0, 1, 2, 4]);
        assert_eq!(flow.loop_headers(), &[1, 2]);
        assert_eq!(flow.loop_latch(1), Some(4));
        assert_eq!(flow.loop_latch(2), Some(3));
    }

    #[test]
    fn repeated_and_nested_backedges_keep_their_last_latch() {
        let mut builder = FunctionCodeBuilder::new();
        builder.push(Op::LoadUndefined, &[Operand::Register(0)]);
        builder.push(Op::LoadUndefined, &[Operand::Register(0)]);
        for delta in [-3, -3, -5] {
            builder.push(
                Op::JumpIfFalse,
                &[Operand::Imm32(delta), Operand::Register(0)],
            );
        }
        builder.push(Op::ReturnUndefined, &[]);
        let flow = builder.finish();
        assert_eq!(flow.block_starts(), &[0, 1, 3, 4, 5]);
        assert_eq!(flow.loop_headers(), &[0, 1]);
        assert_eq!(flow.loop_latch(0), Some(4));
        assert_eq!(flow.loop_latch(1), Some(3));
        assert_eq!(flow.loop_latch(2), None);
    }

    #[test]
    fn derives_blocks_and_loop_headers_from_schema_successors() {
        let mut builder = FunctionCodeBuilder::new();
        builder.push(Op::JumpIfFalse, &[Operand::Imm32(2), Operand::Register(0)]);
        builder.push(Op::LoadUndefined, &[Operand::Register(0)]);
        builder.push(Op::Jump, &[Operand::Imm32(-3)]);
        builder.push(Op::ReturnUndefined, &[]);
        let cfg = builder.finish();

        assert_eq!(cfg.block_starts(), &[0, 1, 3]);
        assert_eq!(cfg.loop_headers(), &[0]);
        assert_eq!(cfg.loop_latch(0), Some(2));
    }

    #[test]
    fn sparse_byte_pcs_round_trip_only_exact_instruction_boundaries() {
        for len in [1, 16, 17, 32, 33, 67, 256, 257, 512] {
            let mut builder = FunctionCodeBuilder::new();
            for i in 0..len {
                if i % 3 == 0 {
                    builder.push(Op::LoadUndefined, &[Operand::Register(300)]);
                } else {
                    builder.push(Op::ReturnUndefined, &[]);
                }
            }
            let code = builder.finish();
            let mut offset = 0;
            for (index, instruction) in code.iter().enumerate() {
                assert_eq!(code.instruction_byte_pc(index), Some(offset));
                assert_eq!(code.instruction_at_byte_pc(offset), Some(index));
                let width = u32::from(wordcode_instruction_bytes(instruction));
                for byte in 1..width {
                    assert_eq!(code.instruction_at_byte_pc(offset + byte), None);
                }
                offset += width;
            }
            assert_eq!(code.byte_len(), Some(offset));
            assert_eq!(code.instruction_byte_pc(len), None);
            assert_eq!(code.instruction_at_byte_pc(offset), None);
            assert_eq!(code.instruction_at_byte_pc(u32::MAX), None);
        }
    }
    #[test]
    fn protected_loop_keeps_backedges_and_handler_register_disjoint() {
        let mut builder = FunctionCodeBuilder::new();
        builder.push(Op::LoadUndefined, &[Operand::Register(0)]);
        builder.push(Op::JumpIfFalse, &[Operand::Imm32(-2), Operand::Register(0)]);
        builder.push(Op::ReturnUndefined, &[]);
        let handler = ExceptionHandler {
            start: 0,
            end: 2,
            target: 2,
            exception: u16::MAX,
        };
        builder.handlers.push(handler);
        let view = builder.finish();
        assert!(view.has_handlers());
        assert_eq!(view.handlers().as_slice(), &[handler]);
        assert_eq!(view.block_starts(), &[0, 2]);
        assert_eq!(view.loop_headers(), &[0]);
        assert_eq!(view.loop_latch(0), Some(1));
        assert_eq!(view.handler_at(1), Some(handler));
        assert_eq!(view.handler_at(2), None);
    }

    #[test]
    fn innermost_covering_handler_wins_and_targets_start_blocks() {
        let mut builder = FunctionCodeBuilder::new();
        builder.push(Op::LoadUndefined, &[Operand::Register(0)]);
        builder.push(Op::LoadUndefined, &[Operand::Register(0)]);
        builder.push(Op::ReturnUndefined, &[]);
        builder.push(Op::ReturnUndefined, &[]);
        builder.push(Op::ReturnUndefined, &[]);
        let inner = ExceptionHandler {
            start: 1,
            end: 2,
            target: 3,
            exception: 0,
        };
        let outer = ExceptionHandler {
            start: 0,
            end: 3,
            target: 4,
            exception: 1,
        };
        builder.handlers.extend([inner, outer]);
        let cfg = builder.finish();
        assert_eq!(cfg.handlers().as_slice(), &[inner, outer]);
        assert_eq!(cfg.handler_at(0), Some(outer));
        assert_eq!(cfg.handler_at(1), Some(inner));
        assert_eq!(cfg.handler_at(2), Some(outer));
        assert_eq!(cfg.handler_at(3), None);
        assert_eq!(cfg.block_starts(), &[0, 3, 4]);
    }
}
