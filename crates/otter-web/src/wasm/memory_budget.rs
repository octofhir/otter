//! Charge Wasmtime memory to the owning realm's resource account.
//!
//! # Contents
//! A store-wide lease and synchronous allocation and growth callbacks.
//!
//! # Invariants
//! Only newly accessible bytes count. Imports and wrapper clones alias the
//! original allocation. A failed allocation batch before the last defined
//! memory rolls back together. Once the instance exists, a trapping start
//! can leave live memories in the store, so its charge survives the trap.
//!
//! # See also
//! `super::realm` installs the limiter before the first Wasm operation.

use super::{JsError, NativeError};
use otter_runtime::{ResourceAccount, ResourceClass, ResourceLease};

pub(super) struct LinearMemoryBudget {
    lease: ResourceLease,
    before_growth: u64,
    before_instance: u64,
    pending_definitions: u32,
}

impl LinearMemoryBudget {
    pub(super) fn new(account: &ResourceAccount) -> Result<Self, JsError> {
        let lease = account
            .reserve_exact(ResourceClass::ExternalBytes, 0)
            .map_err(|error| {
                JsError::Native(NativeError::BudgetExceeded {
                    reason: error.to_string(),
                })
            })?;
        Ok(Self {
            lease,
            before_growth: 0,
            before_instance: 0,
            pending_definitions: 0,
        })
    }

    pub(super) fn bytes(&self) -> u64 {
        self.lease.amount()
    }

    pub(super) fn release_to(&mut self, bytes: u64) {
        debug_assert!(bytes <= self.bytes());
        self.lease
            .resize(bytes)
            .expect("shrinking a live memory lease");
    }

    pub(super) fn begin_instance(&mut self, definitions: u32) {
        self.before_instance = self.bytes();
        self.pending_definitions = definitions;
    }

    pub(super) fn end_instance(&mut self) {
        if self.pending_definitions != 0 {
            self.release_to(self.before_instance);
            self.pending_definitions = 0;
        }
    }
}

impl wasmtime::ResourceLimiter for LinearMemoryBudget {
    fn memory_growing(
        &mut self,
        current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        self.before_growth = self.bytes();
        if maximum.is_some_and(|max| desired > max) {
            return Ok(false);
        }
        let Some(total) = desired
            .checked_sub(current)
            .and_then(|delta| self.bytes().checked_add(delta as u64))
        else {
            return Ok(false);
        };
        if self.lease.resize(total).is_err() {
            return Ok(false);
        }
        self.pending_definitions = self.pending_definitions.saturating_sub(1);
        Ok(true)
    }

    fn memory_grow_failed(&mut self, _: wasmtime::Error) -> wasmtime::Result<()> {
        self.release_to(self.before_growth);
        Ok(())
    }

    fn table_growing(&mut self, _: usize, _: usize, _: Option<usize>) -> wasmtime::Result<bool> {
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wasmtime::ResourceLimiter;

    #[test]
    fn growth_failure_releases_only_the_last_delta() {
        let account = ResourceAccount::new(otter_runtime::ResourceLimits::default());
        let mut budget = LinearMemoryBudget::new(&account).unwrap();
        assert!(budget.memory_growing(0, 65536, None).unwrap());
        assert!(budget.memory_growing(65536, 196608, None).unwrap());
        budget
            .memory_grow_failed(wasmtime::Error::msg("allocation failed"))
            .unwrap();
        assert_eq!(budget.bytes(), 65536);
        assert!(!budget.memory_growing(65536, 131072, Some(65536)).unwrap());
        assert_eq!(budget.bytes(), 65536);
    }
}
