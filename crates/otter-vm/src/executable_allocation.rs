//! Fallible preparation of admitted executable metadata buffers.
//!
//! # Contents
//! - Exact array/string allocation over the caller's physical resource lease.
//! - A common charge for scope owner pointers, records, indexes and slot storage.
//!
//! # Invariants
//! - Callers admit the requested final metadata before preparing buffers.
//! - Actual Vec/String allocator failures retain their original TryReserveError.
//! - Capacity above the requested amount is admitted before any publication;
//!   the caller settles the final boxed/retained geometry before returning it.
//! - These helpers create no resource account, parallel ledger or owner carrier.
//! - Standard Arc/Box owner headers use stable infallible std constructors;
//!   their physical bytes are admitted before publication, without a custom
//!   allocator abstraction or a claim of complete system-OOM recoverability.
//!
//! # See also
//! - `crate::executable` owns body/table leases and final retained geometry.
//! - `crate::code_space` owns linked compiler and directory allocations.

use otter_resource::{ResourceClass, ResourceError, ResourceLease};

pub(crate) fn array_bytes<T>(capacity: usize) -> u64 {
    (capacity as u64).saturating_mul(std::mem::size_of::<T>() as u64)
}

pub(crate) fn try_vec<T>(
    capacity: usize,
    lease: &mut ResourceLease,
) -> Result<Vec<T>, ResourceError> {
    let mut buffer = Vec::new();
    buffer
        .try_reserve_exact(capacity)
        .map_err(|cause| ResourceError::Allocation {
            class: ResourceClass::SourceModuleBytes,
            capacity,
            requested: array_bytes::<T>(capacity),
            cause,
        })?;
    let extra = array_bytes::<T>(buffer.capacity().saturating_sub(capacity));
    if extra != 0 {
        lease.resize(lease.amount().saturating_add(extra))?;
    }
    Ok(buffer)
}

pub(super) fn text_bytes(source: &str) -> u64 {
    if source.len() <= size_of::<otter_bytecode::CompactString>() {
        0
    } else {
        source.len() as u64
    }
}

pub(super) fn try_text(
    source: &str,
    lease: &mut ResourceLease,
) -> Result<otter_bytecode::CompactString, ResourceError> {
    if text_bytes(source) == 0 {
        return Ok(source.into());
    }
    Ok(otter_bytecode::CompactString::from_string_buffer(
        try_string(source, lease)?,
    ))
}

pub(crate) fn try_string(source: &str, lease: &mut ResourceLease) -> Result<String, ResourceError> {
    let mut buffer = try_string_buffer(source.len(), lease)?;
    buffer.push_str(source);
    Ok(buffer)
}

pub(crate) fn try_string_buffer(
    capacity: usize,
    lease: &mut ResourceLease,
) -> Result<String, ResourceError> {
    let mut buffer = String::new();
    buffer
        .try_reserve_exact(capacity)
        .map_err(|cause| ResourceError::Allocation {
            class: ResourceClass::SourceModuleBytes,
            capacity,
            requested: capacity as u64,
            cause,
        })?;
    let extra = buffer.capacity().saturating_sub(capacity) as u64;
    if extra != 0 {
        lease.resize(lease.amount().saturating_add(extra))?;
    }
    Ok(buffer)
}

/// Both reservation and settlement include each shared record. Only slot
/// storage differs: input vectors and strings may have spare capacity which
/// the executable copy is not required to retain.
pub(super) fn scopes_bytes<'a>(
    scopes: impl ExactSizeIterator<Item = &'a otter_bytecode::ScopeDescriptor>,
    slots: impl Fn(&otter_bytecode::ScopeDescriptor) -> u64,
) -> u64 {
    let table = array_bytes::<std::sync::Arc<otter_bytecode::SharedScope>>(scopes.len());
    scopes.fold(table, |bytes, scope| {
        bytes
            .saturating_add(otter_bytecode::SharedScope::shared_bytes(scope.slots.len()))
            .saturating_add(slots(scope))
    })
}

pub(super) fn scope_copy_bytes(scope: &otter_bytecode::ScopeDescriptor) -> u64 {
    scope.slots.iter().fold(
        array_bytes::<otter_bytecode::SlotDescriptor>(scope.slots.len()),
        |bytes, slot| bytes.saturating_add(text_bytes(&slot.name)),
    )
}

pub(crate) fn try_scopes<'a>(
    source: impl ExactSizeIterator<Item = &'a otter_bytecode::ScopeDescriptor>,
    lease: &mut ResourceLease,
) -> Result<Box<[std::sync::Arc<otter_bytecode::SharedScope>]>, ResourceError> {
    let mut scopes = try_vec(source.len(), lease)?;
    for scope in source {
        let mut slots = try_vec(scope.slots.len(), lease)?;
        for slot in &scope.slots {
            slots.push(otter_bytecode::SlotDescriptor {
                name: try_text(&slot.name, lease)?,
                kind: slot.kind,
                exported: slot.exported,
            });
        }
        let shared = otter_bytecode::SharedScope::try_new(otter_bytecode::ScopeDescriptor {
            kind: scope.kind,
            flags: scope.flags,
            slots,
        })
        .map_err(|cause| {
            let capacity = otter_bytecode::SharedScope::index_len(scope.slots.len());
            ResourceError::Allocation {
                class: ResourceClass::SourceModuleBytes,
                capacity,
                requested: array_bytes::<u16>(capacity),
                cause,
            }
        })?;
        scopes.push(std::sync::Arc::new(shared));
    }
    Ok(scopes.into_boxed_slice())
}

#[cfg(test)]
mod tests {
    use super::*;
    use otter_resource::ResourceAccount;
    use std::error::Error;

    #[test]
    fn admitted_scope_includes_shared_record_and_ordinal_index_without_source_slack() {
        use otter_bytecode::{ScopeDescriptor, ScopeKind, SharedScope, SlotDescriptor, SlotKind};
        let mut slots = Vec::with_capacity(90);
        for i in (0..12).rev() {
            slots.push(SlotDescriptor {
                name: format!("v{i}").into(),
                kind: SlotKind::Var,
                exported: false,
            });
        }
        let scopes = [ScopeDescriptor {
            kind: ScopeKind::Body,
            flags: Default::default(),
            slots,
        }];
        let expected = size_of::<std::sync::Arc<SharedScope>>()
            + size_of::<SharedScope>()
            + 2 * size_of::<usize>()
            + 12 * (size_of::<SlotDescriptor>() + size_of::<u16>());
        let requested = scopes_bytes(scopes.iter(), scope_copy_bytes);
        assert_eq!(requested, expected as u64);
        let account = ResourceAccount::default();
        let mut lease = account
            .reserve_exact(ResourceClass::SourceModuleBytes, requested)
            .unwrap();
        let copied = try_scopes(scopes.iter(), &mut lease).unwrap();
        assert_eq!(copied[0].slot_index("v11"), Some(0));
        assert_eq!(copied[0].slot_index("v2"), Some(9));
        let retained = scopes_bytes(
            copied.iter().map(|s| s.descriptor()),
            ScopeDescriptor::retained_bytes,
        );
        assert_eq!(retained, lease.amount());
        assert!(retained < scopes_bytes(scopes.iter(), ScopeDescriptor::retained_bytes));
    }

    #[test]
    fn actual_capacity_overflow_preserves_allocator_cause_and_unpublished_lease_rolls_back() {
        let account = ResourceAccount::default();
        let requested = array_bytes::<u64>(usize::MAX);
        let mut lease = account
            .reserve_exact(ResourceClass::SourceModuleBytes, requested)
            .unwrap();
        let error = try_vec::<u64>(usize::MAX, &mut lease).unwrap_err();
        let ResourceError::Allocation {
            class,
            capacity,
            requested: actual_bytes,
            cause,
        } = &error
        else {
            panic!("actual Vec capacity overflow")
        };
        assert_eq!(*class, ResourceClass::SourceModuleBytes);
        assert_eq!(*capacity, usize::MAX);
        assert_eq!(*actual_bytes, requested);
        assert_eq!(
            error
                .source()
                .unwrap()
                .downcast_ref::<std::collections::TryReserveError>(),
            Some(cause)
        );
        assert_eq!(
            account
                .snapshot()
                .get(ResourceClass::SourceModuleBytes)
                .current(),
            requested
        );
        drop(lease);
        assert_eq!(
            account
                .snapshot()
                .get(ResourceClass::SourceModuleBytes)
                .current(),
            0
        );
    }
}
