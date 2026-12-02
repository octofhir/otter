//! Shared wordcode with isolate-local instruction identity and IC numbering.
//!
//! # Contents
//! - [`ExecutableCode`] shares the admitted canonical wordcode owner.
//! - [`CodeBlockInstruction`] is a borrowed fetch view, never a stored copy.
//! - [`PropertySites`] maps named instructions to their stable isolate ids.
//!
//! # Invariants
//! - The physical wordcode owner also owns its lease; snapshots share both.
//! - Function identity belongs to this view; the logical PC comes from its index.
//! - Only IC numbering is isolate-local; opcode and operand words are never copied.
//! - A named site's id is its group's first id plus its rank in the group.
//! - Fetching/iterating allocates nothing and exposes no managed GC handles.
//!
//! # See also
//! - `super::CodeBlock` owns feedback, CFG and the metadata lease.
//! - `otter_bytecode::FunctionCode` owns canonical words and their physical lease.

use super::allocation;
use otter_bytecode::{FunctionCode, wordcode::Instruction};
use otter_resource::{ResourceError, ResourceLease};

const SITE_GROUP_SIZE: usize = u64::BITS as usize;

#[derive(Clone, Copy, Debug, Default)]
struct PropertySiteGroup {
    members: u64,
    first: u32,
}

/// Stable named-site numbering in logical-PC order. Short bodies keep the
/// entire directory inline. A body with no named operations owns no tail.
#[derive(Debug, Default)]
pub(super) struct PropertySites {
    first: PropertySiteGroup,
    rest: Box<[PropertySiteGroup]>,
}

impl PropertySites {
    fn tail_len(instructions: usize, has_sites: bool) -> usize {
        if has_sites {
            instructions.saturating_sub(1) / SITE_GROUP_SIZE
        } else {
            0
        }
    }

    pub(super) fn bytes(instructions: usize, has_sites: bool) -> u64 {
        allocation::array_bytes::<PropertySiteGroup>(Self::tail_len(instructions, has_sites))
    }

    pub(super) fn new(
        instructions: usize,
        has_sites: bool,
        lease: &mut ResourceLease,
    ) -> Result<Self, ResourceError> {
        let len = Self::tail_len(instructions, has_sites);
        let mut rest = allocation::try_vec(len, lease)?;
        rest.resize(len, PropertySiteGroup::default());
        Ok(Self {
            first: PropertySiteGroup::default(),
            rest: rest.into_boxed_slice(),
        })
    }

    pub(super) fn record(&mut self, pc: usize, site: u32) {
        let group = pc / SITE_GROUP_SIZE;
        let entry = if group == 0 {
            &mut self.first
        } else {
            &mut self.rest[group - 1]
        };
        if entry.members == 0 {
            entry.first = site;
        }
        let bit = 1u64 << (pc % SITE_GROUP_SIZE);
        debug_assert_eq!(entry.members & bit, 0);
        debug_assert_eq!(entry.first + entry.members.count_ones(), site);
        entry.members |= bit;
    }

    fn at(&self, pc: usize) -> Option<usize> {
        let group = pc / SITE_GROUP_SIZE;
        let entry = if group == 0 {
            &self.first
        } else {
            self.rest.get(group - 1)?
        };
        let bit = 1u64 << (pc % SITE_GROUP_SIZE);
        if entry.members & bit == 0 {
            return None;
        }
        Some((entry.first + (entry.members & (bit - 1)).count_ones()) as usize)
    }
}

#[cfg(test)]
mod property_site_tests {
    use super::*;
    use otter_resource::{ResourceAccount, ResourceClass};

    #[test]
    fn site_rank_keeps_global_ids_across_groups_and_empty_bodies() {
        const LEN: usize = 200;
        const FIRST: u32 = 10031;
        let positions = [0, 7, 63, 64, 72, 127, 193];
        let account = ResourceAccount::default();
        for has_sites in [false, true] {
            let bytes = PropertySites::bytes(LEN, has_sites);
            let mut lease = account
                .reserve_exact(ResourceClass::SourceModuleBytes, bytes)
                .unwrap();
            let mut sites = PropertySites::new(LEN, has_sites, &mut lease).unwrap();
            assert_eq!(std::mem::size_of_val(&*sites.rest) as u64, bytes);
            if has_sites {
                for (rank, pc) in positions.into_iter().enumerate() {
                    sites.record(pc, FIRST + rank as u32);
                }
            }
            for pc in 0..LEN {
                let expected = if has_sites {
                    positions
                        .iter()
                        .position(|&position| position == pc)
                        .map(|rank| FIRST as usize + rank)
                } else {
                    None
                };
                assert_eq!(sites.at(pc), expected, "pc {pc}");
            }
        }
    }
}

/// Isolate-local metadata over one shared immutable instruction body.
#[derive(Debug)]
pub struct ExecutableCode {
    pub(super) body: FunctionCode,
    function_id: u32,
    property_sites: PropertySites,
}

impl ExecutableCode {
    pub(super) fn with_sites(
        body: FunctionCode,
        function_id: u32,
        property_sites: PropertySites,
    ) -> Self {
        Self {
            body,
            function_id,
            property_sites,
        }
    }

    pub(super) fn fresh_copy(&self, lease: &mut ResourceLease) -> Result<Self, ResourceError> {
        Ok(Self {
            body: self.body.clone(),
            function_id: self.function_id,
            property_sites: PropertySites {
                first: self.property_sites.first,
                rest: allocation::try_copy(&self.property_sites.rest, lease)?,
            },
        })
    }

    pub(super) fn retained_bytes(&self) -> u64 {
        std::mem::size_of_val(&*self.property_sites.rest) as u64
    }

    /// Canonical wordcode, shared with the compiler/module and native snapshots.
    #[must_use]
    pub fn wordcode(&self) -> &FunctionCode {
        &self.body
    }

    /// Number of canonical instructions.
    #[must_use]
    pub fn len(&self) -> usize {
        self.body.len()
    }
    /// Whether the canonical body has no instructions.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.body.is_empty()
    }
    /// Fetch an instruction together with its canonical index and owner.
    #[must_use]
    pub fn get(&self, index: usize) -> Option<CodeBlockInstruction<'_>> {
        self.body.get(index).map(|source| CodeBlockInstruction {
            source,
            code: self,
            instruction_pc: index as u32,
        })
    }
    /// Traverse canonical instructions in logical-PC order without allocation.
    pub fn iter(&self) -> ExecutionIter<'_> {
        ExecutionIter {
            code: self,
            inner: self.body.iter().enumerate(),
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
    pub(crate) fn code_block_id(self) -> u32 {
        self.code.function_id
    }
    #[must_use]
    /// Isolate-local named-property IC directory index, when this opcode owns one.
    pub fn property_ic_site(self) -> Option<usize> {
        self.code.property_sites.at(self.instruction_pc as usize)
    }
    #[inline]
    pub(crate) fn reg(self, index: usize) -> u16 {
        self.source.inline_word(index) as u16
    }
    #[inline]
    pub(crate) fn reg3(self) -> (u16, u16, u16) {
        (self.reg(0), self.reg(1), self.reg(2))
    }
    #[inline]
    pub(crate) fn const_word(self, index: usize) -> u32 {
        self.source.inline_word(index)
    }
    #[inline]
    pub(crate) fn imm(self, index: usize) -> i32 {
        self.source.inline_word(index) as i32
    }
    pub(super) fn words(self) -> &'a [u32] {
        self.code.body.operand_words(self.source)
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
