//! Allocation and indexing of isolate-local feedback for frozen wordcode.
//!
//! # Contents
//! - [ExecutableCode::new] binds only the property sites selected at freeze.
//! - [CodeBlockInstruction] binds each PC to its word and bank owner. Dispatched
//!   operations already know the family. Inspection checks arbitrary PCs.
//! - [TierFeedback] attaches instruction and call observations on first use.
//!
//! # Invariants
//! Each family is built in logical instruction order. Every named access gets
//! the next linked id, even when a method and a plain access alternate.
//! A method uses one ordinal for its property cache and optional call counter.
//! No published bank grows. Dynamic IC storage has its own resource leases.
//!
//! # See also
//! [otter_bytecode::wordcode] assigns ordinals when freezing a body.
//! [super] records observations and sweeps weak property entries.

#![forbid(unsafe_code)]

use super::{
    AtomicCallFeedback, CallFeedbackSlot, ExecutableCode, InstructionFeedback,
    PropertyFeedbackSlot, PropertyIcKind, PropertyIcSlot,
};
use crate::CodeBlockInstruction;
use crate::executable::allocation::{array_bytes, try_vec};
#[cfg(test)]
use otter_bytecode::Op;
use otter_bytecode::{
    FunctionCode,
    wordcode::{PropertySite, SiteKind},
};
use otter_resource::{ResourceError, ResourceLease};
use std::sync::atomic::{AtomicU16, AtomicU32};

/// These cells are read by tiering and native code only. Publication is
/// all-or-nothing, including the lease. A refused allocation is retryable.
#[derive(Debug)]
pub(super) struct TierFeedback {
    pub(super) cells: Box<[InstructionFeedback]>,
    calls: Box<[AtomicCallFeedback]>,
    lease: ResourceLease,
}

impl ExecutableCode {
    /// Only admission and snapshot preparation can allocate. Reading a cell,
    /// including from a native leaf, is always an allocation-free operation.
    pub(crate) fn prepare_tier_feedback(&self) -> Result<(), ResourceError> {
        if self.tier.get().is_some() {
            return Ok(());
        }
        self.admit_tier()
    }

    #[cold]
    fn admit_tier(&self) -> Result<(), ResourceError> {
        let counts = self.body.facts().sites;
        let calls = counts.calls as usize + counts.methods as usize;
        let requested = array_bytes::<InstructionFeedback>(self.body.len())
            .saturating_add(array_bytes::<AtomicCallFeedback>(calls));
        let mut lease = self
            .source_account
            .reserve_exact(otter_resource::ResourceClass::SourceModuleBytes, requested)?;
        let cells = cold_bank(self.body.len(), &mut lease)?;
        let calls = cold_bank(calls, &mut lease)?;
        lease.resize(requested)?;
        self.tier.get_or_init(|| TierFeedback {
            cells,
            calls,
            lease,
        });
        Ok(())
    }

    pub(crate) fn tier_bytes(&self) -> u64 {
        self.tier.get().map_or(0, |bank| bank.lease.amount())
    }

    /// Allocate the isolate banks and assign named ids in their common
    /// property/method order. No instruction stream is consulted here.
    pub(crate) fn new(
        body: &FunctionCode,
        named_base: u32,
        lease: &mut ResourceLease,
    ) -> Result<Self, ResourceError> {
        let counts = body.facts().sites;
        let mut properties = try_vec(counts.properties as usize, lease)?;
        let mut methods = try_vec(counts.methods as usize, lease)?;
        let mut next_name = named_base;
        for &site in body.property_sites() {
            let access = match site {
                PropertySite::Load | PropertySite::LoadElement | PropertySite::Method => {
                    PropertyIcKind::Load
                }
                PropertySite::Store | PropertySite::StoreElement => PropertyIcKind::Store,
            };
            let name = if site.is_named() {
                next_name = next_name
                    .checked_add(1)
                    .expect("admitted named site interval");
                std::num::NonZeroU32::new(next_name)
            } else {
                None
            };
            let property = PropertyIcSlot::new(access, name);
            if site == PropertySite::Method {
                methods.push(property);
            } else {
                properties.push(property);
            }
        }
        debug_assert_eq!(properties.len(), counts.properties as usize);
        debug_assert_eq!(methods.len(), counts.methods as usize);
        let vector = ExecutableCode {
            body: body.clone(),
            tier: Default::default(),
            properties: properties.into_boxed_slice(),
            methods: methods.into_boxed_slice(),
            allocations: cold_bank(counts.allocations as usize, lease)?,
            source_account: lease.account(),
            epoch: AtomicU32::new(0),
        };
        debug_assert_eq!(
            (size_of_val(&*vector.properties)
                + size_of_val(&*vector.methods)
                + size_of_val(&*vector.allocations)) as u64,
            ExecutableCode::storage_bytes(body)
        );
        Ok(vector)
    }

    #[cfg(test)]
    pub(crate) fn for_fixture(body: &FunctionCode, named_base: u32) -> Self {
        let mut lease = otter_resource::ResourceAccount::default()
            .reserve_exact(
                otter_resource::ResourceClass::SourceModuleBytes,
                Self::storage_bytes(body),
            )
            .unwrap();
        Self::new(body, named_base, &mut lease).unwrap()
    }
}

fn cold_bank<T: Default>(len: usize, lease: &mut ResourceLease) -> Result<Box<[T]>, ResourceError> {
    let mut bank = try_vec(len, lease)?;
    bank.resize_with(len, T::default);
    Ok(bank.into_boxed_slice())
}

impl ExecutableCode {
    /// Fixed allocation under the CodeBlock lease. Later overflow arrays and
    /// proof tables are charged by their individual owners when installed.
    pub(crate) fn storage_bytes(body: &FunctionCode) -> u64 {
        let n = body.facts().sites;
        array_bytes::<PropertyIcSlot>(n.properties as usize + n.methods as usize)
            .saturating_add(array_bytes::<AtomicU16>(n.allocations as usize))
    }

    pub(crate) fn allocation_site(&self, pc: usize) -> Option<&AtomicU16> {
        let inst = self.get(pc)?;
        (SiteKind::of(inst.op) == SiteKind::Allocation).then(|| inst.allocation_site())
    }

    /// Introspection preserves source order across ordinary sites and methods.
    /// Traverse the frozen site list directly, including gaps for computed keys.
    pub(crate) fn ordered_property_slots(
        &self,
    ) -> impl Iterator<Item = super::PropertyFeedbackSlot<'_>> {
        let mut plain = self.properties.iter();
        let mut methods = self.methods.iter();
        self.body.property_sites().iter().map(move |site| {
            let slot = if *site == PropertySite::Method {
                methods.next()
            } else {
                plain.next()
            };
            self.property_view(slot.expect("frozen property bank"))
        })
    }

    pub(super) fn property_ic_slots(&self) -> impl Iterator<Item = &PropertyIcSlot> {
        self.properties.iter().chain(self.methods.iter())
    }
}

impl<'a> CodeBlockInstruction<'a> {
    /// A dispatched load, store or named presence test always has a cache.
    #[inline]
    pub(crate) fn data_property(self) -> PropertyFeedbackSlot<'a> {
        let index = self
            .owner()
            .body
            .property_index(self.instruction_pc as usize, &self);
        self.owner().property_view(&self.owner().properties[index])
    }

    fn method_index(self) -> usize {
        self.owner()
            .body
            .method_index(self.instruction_pc as usize, &self)
    }

    /// Resolve the load half without consulting any tier state.
    pub(crate) fn method_property(self) -> PropertyFeedbackSlot<'a> {
        self.owner()
            .property_view(&self.owner().methods[self.method_index()])
    }

    /// Inspect a word whose family has not been checked by dispatch.
    pub(crate) fn property_slot(self) -> Option<PropertyFeedbackSlot<'a>> {
        match SiteKind::of(self.op) {
            SiteKind::Load | SiteKind::Store => Some(self.data_property()),
            SiteKind::Method => Some(self.method_property()),
            _ => None,
        }
    }

    pub(crate) fn allocation_site(self) -> &'a AtomicU16 {
        let index = self
            .owner()
            .body
            .allocation_index(self.instruction_pc as usize, &self);
        &self.owner().allocations[index]
    }

    fn call_at(self, index: usize) -> Option<CallFeedbackSlot<'a>> {
        Some(CallFeedbackSlot {
            vector: self.owner(),
            feedback: &self.owner().tier.get()?.calls[index],
        })
    }

    fn method_call(self, index: usize) -> Option<CallFeedbackSlot<'a>> {
        self.call_at(self.owner().body.facts().sites.calls as usize + index)
    }

    /// Published callers can supply arbitrary PCs, including a method.
    pub(crate) fn call_slot(self) -> Option<CallFeedbackSlot<'a>> {
        match SiteKind::of(self.op) {
            SiteKind::Call => self.call_at(
                self.owner()
                    .body
                    .call_index(self.instruction_pc as usize, &self),
            ),
            SiteKind::Method => self.method_call(self.method_index()),
            _ => None,
        }
    }

    pub(crate) fn begin_call(self) -> Option<CallFeedbackSlot<'a>> {
        let call = self.call_slot();
        self.note_call_attempt(call);
        call
    }

    /// Check the published source once. Both attempts precede a throwing getter.
    pub(crate) fn begin_method(
        self,
    ) -> Option<(PropertyFeedbackSlot<'a>, Option<CallFeedbackSlot<'a>>)> {
        if self.op != otter_bytecode::Op::CallMethodValue {
            return None;
        }
        let index = self.method_index();
        let slot = self.owner().property_view(&self.owner().methods[index]);
        let call = self.method_call(index);
        self.note_call_attempt(call);
        slot.record_attempt();
        Some((slot, call))
    }

    fn note_call_attempt(self, call: Option<CallFeedbackSlot<'a>>) {
        if let Some(slot) = call {
            slot.note_execution();
        }
        if let Some(cell) = self.owner().recorder(self.instruction_pc as usize) {
            cell.record_call_attempted();
        }
    }
}

#[cfg(test)]
pub(super) fn fixture_body(ops: impl IntoIterator<Item = Op>) -> FunctionCode {
    use otter_bytecode::{
        FunctionCodeBuilder,
        opcode_schema::{decode_operand_word, opcode_schema},
    };
    let mut builder = FunctionCodeBuilder::new();
    for op in ops {
        let prefix = opcode_schema(op).operand_shape.prefix();
        let operands: Vec<_> = prefix
            .iter()
            .map(|p| decode_operand_word(p.kind, 0).unwrap())
            .collect();
        builder.push(op, &operands);
    }
    builder.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn named_ids_follow_logical_order_across_property_and_method_banks() {
        let mut ops = [Op::LoadUndefined; 1000];
        ops[0] = Op::CallMethodValue;
        ops[7] = Op::LoadElement;
        ops[31] = Op::StoreProperty;
        ops[32] = Op::HasNamedProperty;
        ops[64] = Op::StoreElementStrict;
        ops[127] = Op::CallMethodValue;
        ops[128] = Op::StorePropertyStrict;
        ops[511] = Op::LoadProperty;
        let positions = [0, 31, 32, 127, 128, 511];
        let body = fixture_body(ops);
        for base in [0, 10031, u32::MAX - positions.len() as u32] {
            let feedback = ExecutableCode::for_fixture(&body, base);
            for pc in 0..ops.len() {
                let expected = positions
                    .iter()
                    .position(|&p| p == pc)
                    .map(|rank| base as usize + rank);
                assert_eq!(
                    feedback.get(pc).unwrap().property_ic_site(),
                    expected,
                    "pc {pc}"
                );
            }
            for pc in [31, 64, 128] {
                assert!(feedback.property_slot(pc, PropertyIcKind::Store).is_some());
            }
        }
    }

    #[test]
    fn page_bases_follow_each_family_across_empty_and_interleaved_pages() {
        let ops = (0..1536)
            .map(|pc| {
                if (512..768).contains(&pc) {
                    Op::LoadUndefined
                } else {
                    [
                        Op::LoadProperty,
                        Op::StoreElement,
                        Op::Call,
                        Op::CallMethodValue,
                        Op::NewArray,
                        Op::LoadUndefined,
                        Op::New,
                    ][pc % 7]
                }
            })
            .collect::<Vec<_>>();
        let body = fixture_body(ops.iter().copied());
        let banks = ExecutableCode::for_fixture(&body, 0);
        assert_eq!(banks.tier_bytes(), 0);
        assert!(banks.cell(0).is_none());
        assert!(banks.call_slot(2).is_none());
        banks.prepare_tier_feedback().unwrap();
        let tier = banks.tier.get().unwrap();
        let mut properties = 0;
        let mut calls = 0;
        let mut methods = 0;
        let mut allocations = 0;
        for (pc, op) in ops.into_iter().enumerate() {
            let mut expected = (None, None, None);
            match op {
                Op::LoadProperty | Op::StoreElement => {
                    expected.0 = Some(&banks.properties[properties]);
                    properties += 1;
                }
                Op::CallMethodValue => {
                    expected.0 = Some(&banks.methods[methods]);
                    expected.1 = Some(&tier.calls[body.facts().sites.calls as usize + methods]);
                    methods += 1;
                }
                Op::Call | Op::New => {
                    expected.1 = Some(&tier.calls[calls]);
                    calls += 1;
                }
                Op::NewArray => {
                    expected.2 = Some(&banks.allocations[allocations]);
                    allocations += 1;
                }
                _ => {}
            }
            assert_eq!(
                banks
                    .get(pc)
                    .unwrap()
                    .property_slot()
                    .map(|s| std::ptr::from_ref(s.slot)),
                expected.0.map(std::ptr::from_ref)
            );
            assert_eq!(
                banks.call_slot(pc).map(|s| std::ptr::from_ref(s.feedback)),
                expected.1.map(std::ptr::from_ref)
            );
            assert_eq!(
                banks.allocation_site(pc).map(std::ptr::from_ref),
                expected.2.map(std::ptr::from_ref)
            );
        }
    }
}
