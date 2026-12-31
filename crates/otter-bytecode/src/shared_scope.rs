//! Immutable lexical metadata shared by evaluation, closures and native code.
//!
//! # Contents
//! - [SharedScope] keeps one copy of slot names, physical initialization
//!   facts, a compact name permutation and a lazily computed fingerprint.
//! - [CONTEXT_EXTENSION_BIT] bounds the source index in a context header.
//!
//! # Invariants
//! Original descriptor order defines physical slot identity and serialization.
//! A lookup never allocates or mutates the descriptor. Large verified scopes
//! index existing names by 16-bit ordinals. A descriptor outside the context
//! range remains searchable before bytecode verification rejects it.
//!
//! # See also
//! [crate::verifier] checks slot count, unique names and receiver ownership.

#![forbid(unsafe_code)]

use crate::{ScopeDescriptor, SlotKind};
use serde::{Deserialize, Serialize};

/// Context headers reserve the high scope bit for the eval extension.
pub const CONTEXT_EXTENSION_BIT: u16 = 1 << 15;

/// A scope descriptor shared by everything that reads it by name: the
/// context chains direct eval and lazily compiled bodies resolve outer
/// bindings through. A large scope orders its slot ordinals once. The first
/// compile that keys a cache by this scope computes its fingerprint.
/// The context initializer and derived receiver index are computed once
/// from this same immutable descriptor for all execution tiers.
#[derive(Clone, Debug)]
pub struct SharedScope {
    descriptor: ScopeDescriptor,
    initial_holes: u32,
    derived_this: Option<u16>,
    index: Box<[u16]>,
    fingerprint: std::sync::OnceLock<u64>,
}

impl SharedScope {
    /// Scopes up to this size are searched linearly.
    const LINEAR_SLOTS: usize = 8;

    /// Number of 16-bit ordinals required before preparing a scope.
    #[must_use]
    pub fn index_len(slots: usize) -> usize {
        if slots > Self::LINEAR_SLOTS && u16::try_from(slots).is_ok() {
            slots
        } else {
            0
        }
    }

    /// Allocation of the shared record, its two reference counts and sorted
    /// index. The outer pointer table and slot storage are charged separately.
    #[must_use]
    pub fn shared_bytes(slots: usize) -> u64 {
        (size_of::<Self>() + 2 * size_of::<usize>() + Self::index_len(slots) * size_of::<u16>())
            as u64
    }

    /// Build from an admitted descriptor, preserving the allocator's cause.
    ///
    /// # Errors
    /// Returns a reservation failure for the slot index.
    pub fn try_new(descriptor: ScopeDescriptor) -> Result<Self, std::collections::TryReserveError> {
        let mut index = Vec::new();
        index.try_reserve_exact(Self::index_len(descriptor.slots.len()))?;
        Ok(Self::build(descriptor, index))
    }

    /// Share `descriptor`.
    #[must_use]
    pub fn new(descriptor: ScopeDescriptor) -> Self {
        let index = Vec::with_capacity(Self::index_len(descriptor.slots.len()));
        Self::build(descriptor, index)
    }

    fn build(descriptor: ScopeDescriptor, mut index: Vec<u16>) -> Self {
        let slots = &descriptor.slots;
        let count = Self::index_len(slots.len());
        index.extend(0..count as u16);
        index.sort_unstable_by(|&a, &b| {
            slots[a as usize]
                .name
                .as_str()
                .cmp(slots[b as usize].name.as_str())
        });
        let mut initial_holes = 0u32;
        let mut derived_this = None;
        for (index, slot) in descriptor.slots.iter().enumerate() {
            if index < u32::BITS as usize && slot.kind.initial_hole() {
                initial_holes |= 1 << index;
            }
            if slot.kind == SlotKind::DerivedThis {
                derived_this = u16::try_from(index).ok();
            }
        }
        Self {
            descriptor,
            initial_holes,
            derived_this,
            index: index.into_boxed_slice(),
            fingerprint: std::sync::OnceLock::new(),
        }
    }

    /// Initial TDZ bits of the first 32 slots. A possible extension word
    /// always starts undefined. Larger scopes read their remaining descriptors.
    #[must_use]
    pub fn initial_holes(&self) -> u32 {
        self.initial_holes
    }

    /// Initial TDZ state of an in-bounds context slot.
    #[must_use]
    pub fn initial_hole(&self, index: usize) -> bool {
        if index < u32::BITS as usize {
            self.initial_holes & (1 << index) != 0
        } else {
            self.descriptor.slots[index].kind.initial_hole()
        }
    }

    /// Verified scopes have at most one derived receiver.
    #[must_use]
    pub fn derived_this_slot(&self) -> Option<u16> {
        self.derived_this
    }

    /// A hash of everything a compile against this scope reads from it:
    /// kind, flags, and every slot's name, kind and export mark, in order.
    #[must_use]
    pub fn fingerprint(&self) -> u64 {
        *self.fingerprint.get_or_init(|| {
            use std::hash::{Hash, Hasher};
            let mut hasher = rustc_hash::FxHasher::default();
            self.descriptor.kind.hash(&mut hasher);
            self.descriptor.flags.hash(&mut hasher);
            self.descriptor.slots.len().hash(&mut hasher);
            for slot in &self.descriptor.slots {
                slot.name.hash(&mut hasher);
                slot.kind.hash(&mut hasher);
                slot.exported.hash(&mut hasher);
            }
            hasher.finish()
        })
    }

    /// The shared descriptor.
    #[must_use]
    pub fn descriptor(&self) -> &ScopeDescriptor {
        &self.descriptor
    }

    /// Index of the slot named `name`. Names are unique within a scope.
    #[must_use]
    pub fn slot_index(&self, name: &str) -> Option<usize> {
        let slots = &self.descriptor.slots;
        if self.index.is_empty() {
            return slots.iter().position(|slot| slot.name == name);
        }
        self.index
            .binary_search_by(|&index| slots[index as usize].name.as_str().cmp(name))
            .ok()
            .map(|position| usize::from(self.index[position]))
    }
}

impl From<ScopeDescriptor> for std::sync::Arc<SharedScope> {
    fn from(descriptor: ScopeDescriptor) -> Self {
        std::sync::Arc::new(SharedScope::new(descriptor))
    }
}

impl std::ops::Deref for SharedScope {
    type Target = ScopeDescriptor;
    fn deref(&self) -> &ScopeDescriptor {
        &self.descriptor
    }
}

impl PartialEq for SharedScope {
    fn eq(&self, other: &Self) -> bool {
        self.descriptor == other.descriptor
    }
}

impl Eq for SharedScope {}

impl Serialize for SharedScope {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.descriptor.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for SharedScope {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        ScopeDescriptor::deserialize(deserializer).map(Self::new)
    }
}
