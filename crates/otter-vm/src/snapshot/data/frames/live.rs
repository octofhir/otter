//! Registers required to resume a portable await or yield.
//!
//! # Contents
//! Backward data flow over verified branches and exception handlers.
//!
//! # Invariants
//! Live sets only grow, bounded by the frame width. Changed loop headers
//! reschedule through their last latch. Handler edges see pre-write values
//! except for the exception register supplied by the unwinder.
//!
//! # See also
//! [`super::site`] bounds instruction and register counts before analysis.

use super::{MAX_SLOTS, Op, Operand, Site};
use crate::CodeBlock;
use otter_bytecode::opcode_schema::{RegisterSource, operand_spec_at};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Live([u64; MAX_SLOTS / 64]);

impl Live {
    pub(super) fn contains(self, reg: usize) -> bool {
        self.0[reg / 64] & (1 << (reg % 64)) != 0
    }

    pub(super) fn set(&mut self, reg: usize, keep: bool) -> Option<()> {
        let word = self.0.get_mut(reg / 64)?;
        let mask = 1 << (reg % 64);
        if keep {
            *word |= mask;
        } else {
            *word &= !mask;
        }
        Some(())
    }

    fn merge(&mut self, other: Self) {
        for (word, extra) in self.0.iter_mut().zip(other.0) {
            *word |= extra;
        }
    }
}

pub(super) fn on_resume(site: &Site, fulfilled: Option<bool>) -> Option<Live> {
    let code = site.context.exec_function(site.header.function_id)?;
    let start = site.header.pc as usize - 1;
    let end = code.instruction_count() as usize;
    let flow = code.control_flow();
    let first = flow
        .loop_headers()
        .first()
        .map_or(start + 1, |&pc| (pc as usize).min(start + 1));
    let mut live = vec![Live::default(); end + 1];
    let mut upper = end;
    loop {
        let mut revisit = first;
        for pc in (first..upper).rev() {
            let needed = before_instruction(code, &live, pc)?;
            if needed != live[pc] {
                live[pc] = needed;
                // Only backward edges have already consumed the old set.
                if let Some(latch) = flow.loop_latch(pc as u32) {
                    revisit = revisit.max(latch as usize + 1);
                }
            }
        }
        if revisit == first {
            break;
        }
        upper = revisit;
    }
    // Only this suspension has consumed the input and possibly knows its
    // outcome. A later trip through the same await must read its input again.
    let mut needed = Live::default();
    if fulfilled != Some(false) {
        needed = live[start + 1];
        needed.set(usize::from(site.dst), false)?;
        if let Some(kind) = site.kind_dst {
            // The generator driver writes both operands for next/throw/return.
            needed.set(usize::from(kind), false)?;
        }
    }
    if site.kind_dst.is_none() && fulfilled != Some(true) {
        merge_handler(code, &live, start, &mut needed)?;
    }
    Some(needed)
}

fn merge_handler(code: &CodeBlock, live: &[Live], pc: usize, needed: &mut Live) -> Option<()> {
    if let Some(handler) = code.control_flow().handler_at(pc as u32) {
        let mut landing = *live.get(handler.target as usize)?;
        landing.set(usize::from(handler.exception), false)?;
        needed.merge(landing);
    }
    Some(())
}

fn before_instruction(code: &CodeBlock, live: &[Live], pc: usize) -> Option<Live> {
    let ins = code.instr_at_index(pc)?;
    let mut needed = live[pc + 1];
    match ins.op {
        Op::Return | Op::ReturnValue | Op::ReturnUndefined | Op::Throw => needed = Live::default(),
        Op::Jump | Op::JumpIfFalse | Op::JumpIfTrue | Op::JumpIfNullish => {
            let Operand::Imm32(delta) = code.operand(ins, 0)? else {
                return None;
            };
            let target = live.get((pc + 1).checked_add_signed(delta as isize)?)?;
            if ins.op == Op::Jump {
                needed = *target;
            } else {
                needed.merge(*target);
            }
        }
        _ => {}
    }
    // Collect reads separately so an aliased output never kills an input.
    let mut reads = Live::default();
    for index in 0..code.operand_count(ins) {
        let spec = operand_spec_at(ins.op, index)?;
        let access = spec.register_access;
        let Some(source) = spec.register_source else {
            continue;
        };
        let base = match (source, code.operand(ins, index)?) {
            (RegisterSource::RegisterOperand, Operand::Register(r)) => usize::from(r),
            (RegisterSource::Imm32RegisterIndex, Operand::Imm32(r)) => usize::try_from(r).ok()?,
            _ => return None,
        };
        for reg in base..base + usize::from(access.width()) {
            if access.writes() {
                needed.set(reg, false)?;
            }
            if access.reads() {
                reads.set(reg, true)?;
            }
        }
    }
    needed.merge(reads);
    merge_handler(code, live, pc, &mut needed)?;
    Some(needed)
}
