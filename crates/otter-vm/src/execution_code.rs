//! Shared wordcode with isolate-local instruction identity and IC numbering.
//!
//! # Contents
//! - [`ExecutableCode`] fetches the exact frozen body bound to its feedback banks.
//! - [`CodeBlockInstruction`] resolves property feedback from the borrowed word and its owner.
//! - [`FeedbackVector`] owns instruction feedback and named site ids.
//!
//! # Invariants
//! - The physical wordcode owner also owns its lease; snapshots share both.
//! - The enclosing CodeBlock owns function identity. Its index supplies the PC.
//! - Frozen instructions supply page-local ordinals. Linked site ids and
//!   observations remain in the isolate-local banks.
//! - Fetching/iterating allocates nothing and exposes no managed GC handles.
//!
//! # See also
//! - `super::CodeBlock` owns feedback, CFG and the metadata lease.
//! - `otter_bytecode::FunctionCode` owns canonical words and their physical lease.

use crate::feedback::FeedbackVector;
use otter_bytecode::{FunctionCode, wordcode::Instruction};

/// Isolate-local metadata over one shared immutable instruction body.
#[derive(Debug)]
pub struct ExecutableCode {
    pub(super) feedback: FeedbackVector,
}

impl ExecutableCode {
    pub(super) fn new(feedback: FeedbackVector) -> Self {
        Self { feedback }
    }

    pub(super) fn retained_bytes(&self) -> u64 {
        FeedbackVector::storage_bytes(self.wordcode())
    }

    /// Canonical wordcode, shared with the compiler/module and native snapshots.
    #[must_use]
    pub fn wordcode(&self) -> &FunctionCode {
        self.feedback.wordcode()
    }

    /// Number of canonical instructions.
    #[must_use]
    pub fn len(&self) -> usize {
        self.wordcode().len()
    }
    /// Whether the canonical body has no instructions.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.wordcode().is_empty()
    }
    /// Fetch an instruction together with its canonical index and owner.
    #[must_use]
    pub fn get(&self, index: usize) -> Option<CodeBlockInstruction<'_>> {
        self.wordcode()
            .get(index)
            .map(|source| CodeBlockInstruction {
                source,
                code: self,
                instruction_pc: index as u32,
            })
    }
    /// Traverse canonical instructions in logical-PC order without allocation.
    pub fn iter(&self) -> ExecutionIter<'_> {
        ExecutionIter {
            code: self,
            inner: self.wordcode().iter().enumerate(),
        }
    }
}

/// Allocation-free instruction fetch view carrying its exact source owner.
#[derive(Debug, Clone, Copy)]
pub struct CodeBlockInstruction<'a> {
    /// Canonical index of this instruction in its immutable body.
    pub instruction_pc: u32,
    pub(super) source: &'a Instruction,
    pub(super) code: &'a ExecutableCode,
}

impl std::ops::Deref for CodeBlockInstruction<'_> {
    type Target = Instruction;
    fn deref(&self) -> &Instruction {
        self.source
    }
}

impl<'a> CodeBlockInstruction<'a> {
    pub(crate) fn record_construct_family(self, observe: impl FnOnce() -> u64) {
        self.code
            .feedback
            .record_construct_family(self.instruction_pc as usize, observe);
    }

    /// Resolve the page and ordinal without fetching this instruction again.
    #[inline]
    pub(crate) fn property_slot(self) -> Option<crate::feedback::PropertyFeedbackSlot<'a>> {
        self.code
            .feedback
            .property_word(self.instruction_pc as usize, self.source)
    }

    #[must_use]
    /// Isolate-local named-property IC directory index, when this opcode owns one.
    pub fn property_ic_site(self) -> Option<usize> {
        self.property_slot()?.native().named_site()
    }
    #[inline]
    pub(crate) fn word(self, index: usize) -> Option<u32> {
        self.code.wordcode().operand_word(self.source, index)
    }

    #[inline]
    pub(crate) fn fixed(self) -> otter_bytecode::wordcode::FixedOperands<'a> {
        self.code.wordcode().operands(self.source).fixed()
    }

    #[inline]
    pub(crate) fn wide<const N: usize>(self) -> Option<&'a [u32; N]> {
        self.code.wordcode().wide_operands(self.source)
    }

    #[inline]
    pub(crate) fn call_operands(self) -> otter_bytecode::wordcode::CallOperands<'a> {
        self.code.wordcode().call_operands(self.source)
    }

    #[inline]
    pub(crate) fn method_operands(self) -> otter_bytecode::wordcode::MethodOperands<'a> {
        self.code.wordcode().method_operands(self.source)
    }

    #[inline]
    pub(crate) fn array_registers(self) -> otter_bytecode::wordcode::RegisterList<'a> {
        self.code.wordcode().array_registers(self.source)
    }

    #[inline]
    pub(crate) fn object_registers(self) -> (u32, otter_bytecode::wordcode::RegisterList<'a>) {
        self.code.wordcode().object_registers(self.source)
    }

    #[inline]
    pub(crate) fn reg(self, index: usize) -> u16 {
        self.const_word(index) as u16
    }
    #[inline]
    pub(crate) fn reg3(self) -> (u16, u16, u16) {
        let (a, b) = self.register_pair();
        (a, b, self.reg(2))
    }
    #[inline]
    pub(crate) fn const_word(self, index: usize) -> u32 {
        self.word(index).expect("verified operand")
    }
    #[inline]
    pub(crate) fn imm(self, index: usize) -> i32 {
        self.const_word(index) as i32
    }
}

/// Borrowed logical-PC traversal; each fetch view is built in registers.
#[derive(Clone)]
pub struct ExecutionIter<'a> {
    code: &'a ExecutableCode,
    inner: std::iter::Enumerate<std::slice::Iter<'a, Instruction>>,
}
impl<'a> ExecutionIter<'a> {
    fn view(&self, (index, source): (usize, &'a Instruction)) -> CodeBlockInstruction<'a> {
        CodeBlockInstruction {
            source,
            code: self.code,
            instruction_pc: index as u32,
        }
    }
}
impl<'a> Iterator for ExecutionIter<'a> {
    type Item = CodeBlockInstruction<'a>;
    fn next(&mut self) -> Option<Self::Item> {
        let next = self.inner.next()?;
        Some(self.view(next))
    }
    fn nth(&mut self, n: usize) -> Option<Self::Item> {
        let next = self.inner.nth(n)?;
        Some(self.view(next))
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.inner.size_hint()
    }
}
impl DoubleEndedIterator for ExecutionIter<'_> {
    fn next_back(&mut self) -> Option<Self::Item> {
        let next = self.inner.next_back()?;
        Some(self.view(next))
    }
}
impl ExactSizeIterator for ExecutionIter<'_> {}
impl<'a> IntoIterator for &'a ExecutableCode {
    type Item = CodeBlockInstruction<'a>;
    type IntoIter = ExecutionIter<'a>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}
