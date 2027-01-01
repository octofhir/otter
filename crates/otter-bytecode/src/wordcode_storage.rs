//! Physical ownership of immutable compiler and executable wordcode arrays.
//!
//! # Contents
//! - One shared allocation owns wordcode, handlers, parameter aliases, coordinates, property sites and their lease.
//! - Admission preserves all instruction/operand bytes and existing verifier proofs.
//!
//! # Invariants
//! - Relocation writes only uniquely owned, unadmitted arrays.
//! - Admitted clones share both bytes and charge; the final drop releases both.
//! - Aliases detach fallibly before relocation or executable admission.
//! - Requested arrays and any extra Vec capacity are admitted before publication.
//! - No isolate identity, feedback, GC handle or runtime cache belongs here.
//!
//! # See also
//! - `super::FunctionCode` exposes the immutable body and independent builders.
//! - `otter_resource::ResourceLease` owns exact physical admission.

use super::{BodyFacts, Instruction, PropertySite, SiteCounts, sites};
use crate::{ExceptionHandler, MappedArgumentBinding};
use otter_resource::{ResourceAccount, ResourceClass, ResourceError, ResourceLease};
use std::sync::Arc;

#[derive(Debug, Default)]
pub(super) struct Storage {
    pub(super) handlers: Box<[ExceptionHandler]>,
    pub(super) instructions: Box<[Instruction]>,
    pub(super) overflow_operand_words: Box<[u32]>,
    pub(super) mapped_argument_bindings: Box<[MappedArgumentBinding]>,
    pub(super) facts: BodyFacts,
    pub(super) prefixes: Box<[SiteCounts]>,
    pub(super) coordinates: Box<[u32]>,
    pub(super) properties: Box<[PropertySite]>,
    lease: Option<ResourceLease>,
}

impl Storage {
    pub(super) fn new(
        instructions: Box<[Instruction]>,
        overflow_operand_words: Box<[u32]>,
        handlers: Box<[ExceptionHandler]>,
        mapped_argument_bindings: Box<[MappedArgumentBinding]>,
    ) -> Self {
        let mut body = Self {
            instructions,
            overflow_operand_words,
            handlers,
            mapped_argument_bindings,
            ..Self::default()
        };
        sites::prepare(&mut body);
        body
    }

    pub(super) fn retained_bytes(&self) -> u64 {
        (std::mem::size_of::<Self>() as u64)
            .saturating_add((2 * std::mem::size_of::<usize>()) as u64)
            .saturating_add(std::mem::size_of_val(&*self.prefixes) as u64)
            .saturating_add(std::mem::size_of_val(&*self.coordinates) as u64)
            .saturating_add(std::mem::size_of_val(&*self.properties) as u64)
            .saturating_add(size_of_val(&*self.handlers) as u64)
            .saturating_add(size_of_val(&*self.mapped_argument_bindings) as u64)
            .saturating_add(std::mem::size_of_val(&*self.instructions) as u64)
            .saturating_add(std::mem::size_of_val(&*self.overflow_operand_words) as u64)
    }

    pub(super) fn admit(
        owner: &mut Arc<Self>,
        account: &ResourceAccount,
    ) -> Result<(), ResourceError> {
        if owner.lease.is_some() {
            return Ok(());
        }
        let mut lease =
            account.reserve_exact(ResourceClass::SourceModuleBytes, owner.retained_bytes())?;
        let storage = Self::exclusive(owner, Some(&mut lease))?;
        storage.lease = Some(lease);
        Ok(())
    }

    // Link-time copies enter admission with their own lease later. At VM
    // admission the caller has already reserved the size of the source arrays.
    pub(super) fn exclusive<'a>(
        owner: &'a mut Arc<Self>,
        mut lease: Option<&mut ResourceLease>,
    ) -> Result<&'a mut Self, ResourceError> {
        if owner.lease.is_some() || Arc::get_mut(owner).is_none() {
            let detached = Arc::new(Self {
                handlers: copy_words(&owner.handlers, lease.as_deref_mut())?,
                instructions: copy_words(&owner.instructions, lease.as_deref_mut())?,
                overflow_operand_words: copy_words(
                    &owner.overflow_operand_words,
                    lease.as_deref_mut(),
                )?,
                mapped_argument_bindings: copy_words(
                    &owner.mapped_argument_bindings,
                    lease.as_deref_mut(),
                )?,
                facts: owner.facts,
                coordinates: copy_words(&owner.coordinates, lease.as_deref_mut())?,
                properties: copy_words(&owner.properties, lease.as_deref_mut())?,
                prefixes: copy_words(&owner.prefixes, lease.as_deref_mut())?,
                lease: None,
            });
            if let Some(lease) = lease {
                lease.resize(detached.retained_bytes())?;
            }
            *owner = detached;
        }
        Ok(Arc::get_mut(owner).expect("exclusive wordcode owner"))
    }
}

fn copy_words<T: Copy>(
    source: &[T],
    lease: Option<&mut ResourceLease>,
) -> Result<Box<[T]>, ResourceError> {
    let mut words = reserve_words(source.len(), lease)?;
    words.extend_from_slice(source);
    Ok(words.into_boxed_slice())
}

pub(super) fn reserve_words<T>(
    capacity: usize,
    lease: Option<&mut ResourceLease>,
) -> Result<Vec<T>, ResourceError> {
    let bytes = (capacity as u64).saturating_mul(std::mem::size_of::<T>() as u64);
    let mut words = Vec::new();
    words
        .try_reserve_exact(capacity)
        .map_err(|cause| ResourceError::Allocation {
            class: ResourceClass::SourceModuleBytes,
            capacity,
            requested: bytes,
            cause,
        })?;
    let extra = (words.capacity().saturating_sub(capacity) as u64)
        .saturating_mul(std::mem::size_of::<T>() as u64);
    if extra != 0
        && let Some(lease) = lease
    {
        lease.resize(lease.amount().saturating_add(extra))?;
    }
    Ok(words)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FunctionCodeBuilder, Op, Operand};

    #[test]
    fn shared_wordcode_keeps_one_physical_charge_until_the_last_owner() {
        let mut builder = FunctionCodeBuilder::new();
        builder.push(Op::LoadInt32, &[Operand::Register(0), Operand::Imm32(7)]);
        builder.push(Op::Return, &[Operand::Register(0)]);
        let account = ResourceAccount::default();
        let mut code = builder.finish();
        code.admit_storage(&account).unwrap();
        let bytes = code.retained_bytes();
        let mut shared = code.clone();
        assert!(code.shares_storage(&shared));
        assert!(std::ptr::eq(code.get(0).unwrap(), shared.get(0).unwrap()));
        let other_account = ResourceAccount::default();
        shared.admit_storage(&other_account).unwrap();
        assert_eq!(
            other_account
                .snapshot()
                .get(ResourceClass::SourceModuleBytes)
                .current(),
            0
        );
        assert_eq!(
            account
                .snapshot()
                .get(ResourceClass::SourceModuleBytes)
                .current(),
            bytes
        );
        let mut edited = shared.to_builder();
        assert!(edited.set_operand(0, 1, Operand::Imm32(9)));
        let mut edited = edited.finish();
        let raw_compiler_alias = edited.clone();
        let denied = ResourceAccount::new(
            otter_resource::ResourceLimits::builder()
                .limit(ResourceClass::SourceModuleBytes, 0)
                .build(),
        );
        assert!(edited.admit_storage(&denied).is_err());
        assert!(edited.shares_storage(&raw_compiler_alias));
        assert_eq!(
            denied
                .snapshot()
                .get(ResourceClass::SourceModuleBytes)
                .current(),
            0
        );
        edited.admit_storage(&other_account).unwrap();
        assert!(!edited.shares_storage(&raw_compiler_alias));
        assert_eq!(
            other_account
                .snapshot()
                .get(ResourceClass::SourceModuleBytes)
                .current(),
            edited.retained_bytes()
        );
        assert!(!edited.shares_storage(&shared));
        assert_eq!(
            shared.operand(shared.get(0).unwrap(), 1),
            Some(Operand::Imm32(7))
        );
        drop(edited);
        assert_eq!(
            other_account
                .snapshot()
                .get(ResourceClass::SourceModuleBytes)
                .current(),
            0
        );
        assert_eq!(
            raw_compiler_alias.operand(raw_compiler_alias.get(0).unwrap(), 1),
            Some(Operand::Imm32(9))
        );
        drop(code);
        assert_eq!(
            account
                .snapshot()
                .get(ResourceClass::SourceModuleBytes)
                .current(),
            bytes
        );
        drop(shared);
        assert_eq!(
            account
                .snapshot()
                .get(ResourceClass::SourceModuleBytes)
                .current(),
            0
        );
    }
}
