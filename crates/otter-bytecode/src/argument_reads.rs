//! Storage contract of a non-escaping arguments binding.
//!
//! # Contents
//! - [ArgumentReadSource] selects the indexed operation and its register reads.
//!
//! # Invariants
//! - A scalar mapped read has one live context operand. All sorted entries
//!   refer to that context and only the last of duplicate names is indexed.
//! - A mapping that needs independent registers keeps the physical object.
//!
//! # See also
//! - [crate::verifier] checks the instruction against this contract.
//! - [crate::MappedArgumentBinding] is the shared formal binding table.

use crate::{ArgumentBindingStorage, Op};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// Backing storage before any property access publishes the object.
pub enum ArgumentReadSource {
    /// No formal can override the incoming actual.
    Actuals,
    /// Aliased indices read slots of this parameter context.
    Context(u16),
}

impl ArgumentReadSource {
    /// Include the next alias during parameter emission or bytecode admission.
    /// Independent registers cannot share an indexed context read.
    #[must_use]
    pub fn include(self, storage: ArgumentBindingStorage) -> Option<Self> {
        let ArgumentBindingStorage::Context { reg, .. } = storage else {
            return None;
        };
        match self {
            Self::Context(owner) if owner != reg => None,
            _ => Some(Self::Context(reg)),
        }
    }

    /// Length observes the actual count in either mode. An indexed access
    /// must carry the context register exactly when one is required.
    #[must_use]
    pub fn admits(self, op: Op) -> bool {
        matches!(
            (self, op),
            (_, Op::LoadArgumentsLength)
                | (Self::Actuals, Op::LoadArgumentsElement)
                | (Self::Context(_), Op::LoadMappedArgument)
        )
    }
}
