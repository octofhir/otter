//! Admission and preparation of an executable function's instruction tables.
//!
//! # Contents
//! - `CodeBlockLayout` counts table storage in one read-only walk.
//! - `PreparedTables` fills byte PCs, named sites, control flow and feedback
//!   from the same instruction stream.
//!
//! # Invariants
//! - Only admitted wordcode reaches this path. Allocation is charged before
//!   any of its tables are populated, and a failure publishes no CodeBlock.
//! - Byte PCs and feedback cells use canonical logical instruction indices.
//!   The named site interval is assigned during module linking.
//!
//! # See also
//! - `super::code_block_cfg` owns logical flow and exception tables.
//! - `crate::feedback` owns isolate-local feedback storage.

use otter_bytecode::{ExceptionHandler, FunctionCode, Op, encoding::wordcode_instruction_bytes};
use otter_resource::{ResourceError, ResourceLease};

use super::allocation::{array_bytes, try_vec};
use super::code_block_cfg::{CodeBlockControlFlow, ControlFlowBuilder, ControlFlowLayout};
use super::execution_code::PropertySites;
use super::{ExecutableCode, has_property_ic_site};
use crate::feedback::{FeedbackLayout, FeedbackVector};

pub(super) struct CodeBlockLayout {
    flow: ControlFlowLayout,
    feedback: FeedbackLayout,
    makes_function: bool,
    has_named_sites: bool,
}

/// A cold random lookup decodes at most one group. Offset zero is implicit.
/// Backend fixtures can prescribe offsets unrelated to the wire encoding.
#[derive(Debug)]
pub(super) enum BytePcs {
    Checkpoints(Box<[u32]>),
    Fixture(Box<[u32]>),
}

impl BytePcs {
    const STRIDE: usize = 16;

    fn count(len: usize) -> usize {
        len.saturating_sub(1) / Self::STRIDE
    }

    pub(super) fn bytes(&self) -> u64 {
        match self {
            Self::Checkpoints(v) | Self::Fixture(v) => array_bytes::<u32>(v.len()),
        }
    }

    fn base(points: &[u32], group: usize) -> u32 {
        if group == 0 { 0 } else { points[group - 1] }
    }

    pub(super) fn at(&self, code: &FunctionCode, index: usize) -> Option<u32> {
        if index >= code.len() {
            return None;
        }
        match self {
            Self::Fixture(pcs) => pcs.get(index).copied(),
            Self::Checkpoints(points) => {
                let group = index / Self::STRIDE;
                let mut pc = Self::base(points, group);
                for i in group * Self::STRIDE..index {
                    pc += u32::from(wordcode_instruction_bytes(code.get(i)?));
                }
                Some(pc)
            }
        }
    }

    pub(super) fn index(&self, code: &FunctionCode, target: u32) -> Option<usize> {
        match self {
            Self::Fixture(pcs) => pcs.binary_search(&target).ok(),
            Self::Checkpoints(points) => {
                let group = points.partition_point(|&pc| pc <= target);
                let mut pc = Self::base(points, group);
                let mut index = group * Self::STRIDE;
                while pc < target {
                    pc += u32::from(wordcode_instruction_bytes(code.get(index)?));
                    index += 1;
                }
                (pc == target && index < code.len()).then_some(index)
            }
        }
    }
}

pub(super) struct PreparedTables {
    pub(super) byte_pcs: BytePcs,
    pub(super) byte_len: u32,
    pub(super) code: ExecutableCode,
    pub(super) control_flow: CodeBlockControlFlow,
    pub(super) feedback: FeedbackVector,
    pub(super) makes_function: bool,
}

impl CodeBlockLayout {
    pub(super) fn measure(code: &FunctionCode, handlers: &[ExceptionHandler]) -> Self {
        let mut flow = ControlFlowLayout::new(code.len(), handlers.len());
        let mut feedback = FeedbackLayout::default();
        let mut makes_function = false;
        let mut has_named_sites = false;
        for (index, instruction) in code.iter().enumerate() {
            let op = instruction.op;
            flow.count(code, index, op);
            feedback.count(op);
            makes_function |= matches!(op, Op::MakeFunction | Op::MakeClosure);
            has_named_sites |= has_property_ic_site(op);
        }
        Self {
            flow,
            feedback,
            makes_function,
            has_named_sites,
        }
    }

    pub(super) fn bytes(&self, count: usize) -> u64 {
        self.flow
            .bytes()
            .saturating_add(self.feedback.bytes())
            .saturating_add(array_bytes::<u32>(BytePcs::count(count)))
            .saturating_add(PropertySites::bytes(count, self.has_named_sites))
    }

    pub(super) fn prepare(
        self,
        code: &FunctionCode,
        id: u32,
        mut named_site: u32,
        handlers: &[ExceptionHandler],
        lease: &mut ResourceLease,
    ) -> Result<PreparedTables, ResourceError> {
        let mut byte_pcs = try_vec(BytePcs::count(code.len()), lease)?;
        let mut named_sites = PropertySites::new(code.len(), self.has_named_sites, lease)?;
        let mut flow = ControlFlowBuilder::new(self.flow, lease)?;
        let mut byte_len = 0;
        let ops = code.iter().enumerate().map(|(index, instruction)| {
            let op = instruction.op;
            if index != 0 && index.is_multiple_of(BytePcs::STRIDE) {
                byte_pcs.push(byte_len);
            }
            byte_len += u32::from(wordcode_instruction_bytes(instruction));
            flow.record(code, index, op);
            if has_property_ic_site(op) {
                named_sites.record(index, named_site);
                named_site = named_site
                    .checked_add(1)
                    .expect("linked named site interval");
            }
            op
        });
        let feedback = FeedbackVector::for_instruction_ops(ops, self.feedback, lease)?;
        let control_flow = flow.finish(handlers, lease)?;
        Ok(PreparedTables {
            code: ExecutableCode::with_sites(code.clone(), id, named_sites),
            byte_pcs: BytePcs::Checkpoints(byte_pcs.into_boxed_slice()),
            byte_len,
            control_flow,
            feedback,
            makes_function: self.makes_function,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use otter_bytecode::{FunctionCodeBuilder, Operand};
    use otter_resource::{ResourceAccount, ResourceClass};

    #[test]
    fn sparse_byte_pcs_round_trip_only_exact_instruction_boundaries() {
        for len in [1, 16, 17, 32, 33, 67] {
            let mut builder = FunctionCodeBuilder::new();
            for i in 0..len {
                if i % 3 == 0 {
                    builder.push(Op::LoadUndefined, &[Operand::Register(300)]);
                } else {
                    builder.push(Op::ReturnUndefined, &[]);
                }
            }
            let code = builder.finish();
            let layout = CodeBlockLayout::measure(&code, &[]);
            let account = ResourceAccount::default();
            let mut lease = account
                .reserve_exact(ResourceClass::SourceModuleBytes, layout.bytes(len))
                .unwrap();
            let tables = layout.prepare(&code, 0, 0, &[], &mut lease).unwrap();
            let pcs = tables.byte_pcs;
            assert_eq!(pcs.bytes(), (4 * ((len - 1) / 16)) as u64);
            let mut offset = 0;
            for (index, instruction) in code.iter().enumerate() {
                assert_eq!(pcs.at(&code, index), Some(offset));
                assert_eq!(pcs.index(&code, offset), Some(index));
                let width = u32::from(wordcode_instruction_bytes(instruction));
                for byte in 1..width {
                    assert_eq!(pcs.index(&code, offset + byte), None);
                }
                offset += width;
            }
            assert_eq!(pcs.at(&code, len), None);
            assert_eq!(pcs.index(&code, offset), None);
            assert_eq!(pcs.index(&code, u32::MAX), None);
        }
    }
}
