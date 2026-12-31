//! `OutOfMemory` error type surfaced by allocation paths.
//!
//! # Contents
//!
//! - [`OutOfMemory`] — refusal returned by [`crate::heap::GcHeap::alloc`]
//!   and [`crate::heap::GcHeap::reserve_bytes`].
//!
//! # Invariants
//!
//! - Rejected allocations never publish a cell. A size that cannot
//!   fit the header fails before charging the heap or running GC.
//! - `HeapCapExceeded` carries `requested_bytes` and
//!   `heap_limit_bytes` so the host can map directly onto
//!   `OtterError::OutOfMemory` without re-deriving them.
//!
//! # See also
//!
//! - [`crate::heap::GcHeap::cell_bytes`] for aligned sizing.

/// Allocation refused because of layout, capacity or budget limits.
///
/// Returned by [`crate::heap::GcHeap::alloc`] and
/// [`crate::heap::GcHeap::reserve_bytes`] as a recoverable error;
/// surfaces through `otter-runtime` as `OtterError::OutOfMemory`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum OutOfMemory {
    /// The cage's page free-list is empty — no further pages can
    /// be carved.
    #[error("out of memory: cage exhausted")]
    CageExhausted,
    /// The configured per-heap cap was exceeded; an emergency
    /// full GC could not free enough room for the allocation.
    #[error(
        "out of memory: heap cap exceeded ({requested_bytes} requested, limit {heap_limit_bytes})"
    )]
    HeapCapExceeded {
        /// Bytes requested by the rejected allocation.
        requested_bytes: u64,
        /// Configured heap cap (`0` = disabled — never raised in
        /// that case).
        heap_limit_bytes: u64,
    },
    /// The cell header or the selected space cannot represent this request.
    #[error(
        "out of memory: allocation too large ({requested_bytes} requested, maximum {max_bytes})"
    )]
    AllocationTooLarge {
        /// Aligned bytes including the header, saturated at `u64::MAX`.
        requested_bytes: u64,
        /// Maximum bytes supported by the rejecting layout or space.
        max_bytes: u64,
    },
    /// The shared runtime ledger refused the external-bytes reservation
    /// before any heap state changed.
    #[error(
        "out of memory: external-bytes budget exceeded ({requested_bytes} requested, {in_use} in use, limit {limit})"
    )]
    ExternalBudgetExceeded {
        /// Bytes requested by the rejected reservation.
        requested_bytes: u64,
        /// External bytes already charged on the shared ledger.
        in_use: u64,
        /// Configured `ExternalBytes` limit (`u64::MAX` when the refusal
        /// was a counter overflow on an unlimited class).
        limit: u64,
    },
}

impl OutOfMemory {
    /// Bytes the rejected allocation requested. `0` for cage
    /// exhaustion (we cannot attribute a single requester).
    #[must_use]
    pub fn requested_bytes(&self) -> u64 {
        match self {
            Self::CageExhausted => 0,
            Self::HeapCapExceeded {
                requested_bytes, ..
            }
            | Self::AllocationTooLarge {
                requested_bytes, ..
            }
            | Self::ExternalBudgetExceeded {
                requested_bytes, ..
            } => *requested_bytes,
        }
    }

    /// Configured heap cap at the time of the refusal. `0` for
    /// cage exhaustion (the cage has its own size, not a cap).
    #[must_use]
    pub fn heap_limit_bytes(&self) -> u64 {
        match self {
            Self::CageExhausted
            | Self::AllocationTooLarge { .. }
            | Self::ExternalBudgetExceeded { .. } => 0,
            Self::HeapCapExceeded {
                heap_limit_bytes, ..
            } => *heap_limit_bytes,
        }
    }
}
