//! Allocation and indexing of isolate-local feedback for frozen wordcode.
//!
//! # Contents
//! - [FeedbackVector::new] binds only the property sites selected at freeze.
//! - [FeedbackVector] owns the immutable body, cells and typed banks.
//!
//! # Invariants
//! Each family is built in logical instruction order. Every named access gets
//! the next linked id, even when a method and a plain access alternate.
//! A method's property and call payloads have one owner and one ordinal.
//! No published bank grows. Dynamic IC storage has its own resource leases.
//!
//! # See also
//! [otter_bytecode::wordcode] assigns ordinals when freezing a body.
//! [super] records observations and sweeps weak property entries.

#![forbid(unsafe_code)]

use super::{
    AtomicCallFeedback, FeedbackVector, InstructionFeedback, PropertyIcKind, PropertyIcSlot,
};
use crate::executable::allocation::{array_bytes, try_vec};
#[cfg(test)]
use otter_bytecode::Op;
use otter_bytecode::{
    FunctionCode,
    wordcode::{Instruction, PropertySite, SiteKind},
};
use otter_resource::{ResourceError, ResourceLease};
use std::sync::atomic::{AtomicU16, AtomicU32};

#[derive(Debug)]
pub(super) struct MethodSlot {
    property: PropertyIcSlot,
    call: AtomicCallFeedback,
}

impl FeedbackVector {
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
                methods.push(MethodSlot {
                    property,
                    call: AtomicCallFeedback::default(),
                });
            } else {
                properties.push(property);
            }
        }
        debug_assert_eq!(properties.len(), counts.properties as usize);
        debug_assert_eq!(methods.len(), counts.methods as usize);
        let has_properties = !body.property_sites().is_empty();
        let vector = FeedbackVector {
            body: body.clone(),
            cells: cold_bank(body.len(), lease)?,
            properties: properties.into_boxed_slice(),
            methods: methods.into_boxed_slice(),
            calls: cold_bank(counts.calls as usize, lease)?,
            allocations: cold_bank(counts.allocations as usize, lease)?,
            source_account: has_properties.then(|| lease.account()),
            epoch: AtomicU32::new(0),
        };
        debug_assert_eq!(
            (size_of_val(&*vector.cells)
                + size_of_val(&*vector.properties)
                + size_of_val(&*vector.methods)
                + size_of_val(&*vector.calls)
                + size_of_val(&*vector.allocations)) as u64,
            FeedbackVector::storage_bytes(body)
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

impl FeedbackVector {
    /// Fixed allocation under the CodeBlock lease. Later overflow arrays and
    /// proof tables are charged by their individual owners when installed.
    pub(crate) fn storage_bytes(body: &FunctionCode) -> u64 {
        let n = body.facts().sites;
        array_bytes::<InstructionFeedback>(body.len())
            .saturating_add(array_bytes::<PropertyIcSlot>(n.properties as usize))
            .saturating_add(array_bytes::<MethodSlot>(n.methods as usize))
            .saturating_add(array_bytes::<AtomicCallFeedback>(n.calls as usize))
            .saturating_add(array_bytes::<AtomicU16>(n.allocations as usize))
    }

    #[inline]
    pub(super) fn property(&self, pc: usize, word: &Instruction) -> Option<&PropertyIcSlot> {
        let (kind, index) = self.body.site(pc, word)?;
        match kind {
            SiteKind::Load | SiteKind::Store => self.properties.get(index),
            SiteKind::Method => Some(&self.methods.get(index)?.property),
            _ => None,
        }
    }

    #[inline]
    pub(super) fn call(&self, pc: usize) -> Option<&AtomicCallFeedback> {
        let (kind, index) = self.body.site(pc, self.body.get(pc)?)?;
        match kind {
            SiteKind::Call => self.calls.get(index),
            SiteKind::Method => Some(&self.methods.get(index)?.call),
            _ => None,
        }
    }

    pub(crate) fn allocation_site(&self, pc: usize) -> Option<&AtomicU16> {
        let (SiteKind::Allocation, index) = self.body.site(pc, self.body.get(pc)?)? else {
            return None;
        };
        self.allocations.get(index)
    }

    pub(super) fn property_ic_slots(&self) -> impl Iterator<Item = &PropertyIcSlot> {
        self.properties
            .iter()
            .chain(self.methods.iter().map(|m| &m.property))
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
            let feedback = FeedbackVector::for_fixture(&body, base);
            for pc in 0..ops.len() {
                let expected = positions
                    .iter()
                    .position(|&p| p == pc)
                    .map(|rank| base as usize + rank);
                assert_eq!(
                    feedback
                        .property(pc, &body[pc])
                        .and_then(PropertyIcSlot::named_site),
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
        let banks = FeedbackVector::for_fixture(&body, 0);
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
                    expected.0 = Some(&banks.methods[methods].property);
                    expected.1 = Some(&banks.methods[methods].call);
                    methods += 1;
                }
                Op::Call | Op::New => {
                    expected.1 = Some(&banks.calls[calls]);
                    calls += 1;
                }
                Op::NewArray => {
                    expected.2 = Some(&banks.allocations[allocations]);
                    allocations += 1;
                }
                _ => {}
            }
            assert_eq!(
                banks.property(pc, &body[pc]).map(std::ptr::from_ref),
                expected.0.map(std::ptr::from_ref)
            );
            assert_eq!(
                banks.call(pc).map(std::ptr::from_ref),
                expected.1.map(std::ptr::from_ref)
            );
            assert_eq!(
                banks.allocation_site(pc).map(std::ptr::from_ref),
                expected.2.map(std::ptr::from_ref)
            );
        }
    }
}
