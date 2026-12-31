//! Method-call inline-cache and fast-dispatch feedback types.
//!
//! # Contents
//! Cohesive data carried by the `CallMethodValue` dispatch in the parent
//! module. [`CollectionFastOp`] selects the entries for Map/Set operations.
//! Each site caches only a holder shape, slot and operation
//! in a single [`MethodCallIc`].
//!
//! # Invariants
//! Ordinary data methods use their property load handler. Builtins hold only non-GC
//! metadata validated by native function identity, so none of them are traced.
//!
//! # See also
//! - [`super`] — the dispatch that builds and replays these.

use crate::native_abi::RuntimeStubId;

/// Which Map/Set builtin the direct dispatch resolved to.
#[derive(Clone, Copy, Debug)]
pub(crate) enum CollectionFastOp {
    MapGet,
    MapSet,
    MapHas,
    MapDelete,
    SetAdd,
    SetHas,
    SetDelete,
}

impl CollectionFastOp {
    pub(crate) fn from_map_name(name: &str) -> Option<Self> {
        match name {
            "get" => Some(Self::MapGet),
            "set" => Some(Self::MapSet),
            "has" => Some(Self::MapHas),
            "delete" => Some(Self::MapDelete),
            _ => None,
        }
    }

    pub(crate) fn from_set_name(name: &str) -> Option<Self> {
        match name {
            "add" => Some(Self::SetAdd),
            "has" => Some(Self::SetHas),
            "delete" => Some(Self::SetDelete),
            _ => None,
        }
    }

    pub(crate) fn is_map(self) -> bool {
        matches!(
            self,
            Self::MapGet | Self::MapSet | Self::MapHas | Self::MapDelete
        )
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::MapGet => "get",
            Self::MapSet => "set",
            Self::MapHas => "has",
            Self::MapDelete => "delete",
            Self::SetAdd => "add",
            Self::SetHas => "has",
            Self::SetDelete => "delete",
        }
    }

    /// Exact JavaScript argument count the typed entries implement. A site
    /// with any other arity keeps the general method-call path.
    pub(crate) const fn argument_count(self) -> u8 {
        match self {
            Self::MapSet => 2,
            Self::MapGet
            | Self::MapHas
            | Self::MapDelete
            | Self::SetAdd
            | Self::SetHas
            | Self::SetDelete => 1,
        }
    }

    pub(crate) fn leaf_stub_id(self) -> Option<RuntimeStubId> {
        match self {
            Self::MapGet => Some(crate::native_abi::STUB_COLLECTION_MAP_GET_LEAF.id),
            Self::MapHas => Some(crate::native_abi::STUB_COLLECTION_MAP_HAS_LEAF.id),
            Self::SetHas => Some(crate::native_abi::STUB_COLLECTION_SET_HAS_LEAF.id),
            Self::MapSet | Self::MapDelete | Self::SetAdd | Self::SetDelete => None,
        }
    }

    /// Entry for the in-place case of a write, which cannot allocate and so
    /// needs no safepoint. `None` for an op whose every case may grow the
    /// table.
    pub(crate) fn mutating_stub_id(self) -> Option<RuntimeStubId> {
        match self {
            Self::MapSet => Some(crate::native_abi::STUB_COLLECTION_MAP_SET_MUTATING.id),
            Self::MapGet
            | Self::MapHas
            | Self::MapDelete
            | Self::SetAdd
            | Self::SetHas
            | Self::SetDelete => None,
        }
    }

    pub(crate) fn alloc_stub_id(self) -> Option<RuntimeStubId> {
        match self {
            Self::MapGet => Some(crate::native_abi::STUB_COLLECTION_MAP_GET_ALLOC.id),
            Self::MapHas => Some(crate::native_abi::STUB_COLLECTION_MAP_HAS_ALLOC.id),
            Self::MapSet => Some(crate::native_abi::STUB_COLLECTION_MAP_SET_ALLOC.id),
            Self::SetAdd => Some(crate::native_abi::STUB_COLLECTION_SET_ADD_ALLOC.id),
            Self::SetHas => Some(crate::native_abi::STUB_COLLECTION_SET_HAS_ALLOC.id),
            Self::MapDelete => Some(crate::native_abi::STUB_COLLECTION_MAP_DELETE_ALLOC.id),
            Self::SetDelete => Some(crate::native_abi::STUB_COLLECTION_SET_DELETE_ALLOC.id),
        }
    }
}

/// Monomorphic method-call inline cache entry.
///
/// Entries keep only non-GC metadata: prototype shape, prototype slot, and a
/// stable builtin tag/op. The hot guard re-reads the slot from the realm
/// prototype and validates the builtin by native function identity.
#[derive(Clone, Copy)]
pub(crate) struct MethodCallIc {
    pub(crate) proto_shape: crate::object::ShapeId,
    pub(crate) proto_slot: u16,
    pub(crate) target: super::Builtin,
}
