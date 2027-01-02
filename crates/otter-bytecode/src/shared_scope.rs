//! Immutable lexical metadata shared by evaluation, closures and native code.
//!
//! # Contents
//! - [ScopeTable] freezes the descriptors and owns their physical admission.
//! - [EvalCallerChain] describes static environments for eval and lazy bodies.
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
//! [crate::verifier] reports the first structural defect at the owning function.

#![forbid(unsafe_code)]

use crate::{
    ContextCoord, ScopeDescriptor, ScopeDescriptorDefect, SlotDescriptor, SlotKind, text_heap_bytes,
};
use otter_resource::{ResourceAccount, ResourceClass, ResourceError, ResourceLease};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// Static scopes of a direct eval or lazy closure, in context-hop order.
/// The descriptors already encode which scopes allow extension probes.
/// Mutable extension contents belong to runtime lookup alone.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EvalCallerChain {
    /// Static imports are the outermost lexical bindings, independent of
    /// whether an enclosing function needs a heap context.
    pub imports: Option<Arc<[crate::ImportBinding]>>,
    scopes: Vec<Arc<SharedScope>>,
    var_depth: Option<usize>,
    has_with: bool,
}

impl EvalCallerChain {
    /// Append the next outer scope while walking live contexts.
    pub fn push(&mut self, scope: Arc<SharedScope>) {
        if self.var_depth.is_none() && scope.flags.var_scope {
            self.var_depth = Some(self.scopes.len());
        }
        self.has_with |= scope.kind == crate::ScopeKind::With;
        self.scopes.push(scope);
    }

    /// Each index is the hop count from the innermost live context.
    #[must_use]
    pub fn scopes(&self) -> &[Arc<SharedScope>] {
        &self.scopes
    }

    /// Nearest variable environment for sloppy eval declarations.
    /// An absent context denotes the global environment.
    #[must_use]
    pub fn var_depth(&self) -> Option<usize> {
        self.var_depth
    }

    /// Whether name lookup can cross an object environment.
    #[must_use]
    pub fn has_with(&self) -> bool {
        self.has_with
    }

    /// The ordered descriptors determine all compilation inputs on the chain.
    #[must_use]
    pub fn fingerprint(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = rustc_hash::FxHasher::default();
        // Generated operands depend on local names and their order alone.
        if let Some(imports) = &self.imports {
            imports.len().hash(&mut hasher);
            for binding in imports.iter() {
                binding.local.hash(&mut hasher);
            }
        }
        self.scopes.len().hash(&mut hasher);
        for scope in &self.scopes {
            scope.fingerprint().hash(&mut hasher);
        }
        hasher.finish()
    }
}

impl FromIterator<Arc<SharedScope>> for EvalCallerChain {
    fn from_iter<T: IntoIterator<Item = Arc<SharedScope>>>(iter: T) -> Self {
        let mut chain = Self::default();
        for scope in iter {
            chain.push(scope);
        }
        chain
    }
}

/// Indexed lexical metadata. An empty function needs no allocation.
/// Bytecode, its execution block and retained snapshots share this table.
#[derive(Clone, Debug, Default)]
pub struct ScopeTable(Option<Arc<ScopeData>>);

#[derive(Debug)]
struct ScopeData {
    entries: Box<[Arc<SharedScope>]>,
    bytes: u64,
    defect: Option<(usize, ScopeDescriptorDefect)>,
    lease: Option<ResourceLease>,
}

impl ScopeTable {
    pub(crate) fn table_bytes(count: usize) -> u64 {
        if count == 0 {
            return 0;
        }
        (size_of::<ScopeData>() + 2 * size_of::<usize>() + count * size_of::<Arc<SharedScope>>())
            as u64
    }

    pub(crate) fn retained_bytes(&self) -> u64 {
        self.0.as_ref().map_or(0, |data| data.bytes)
    }

    pub(crate) fn defect(&self) -> Option<(usize, ScopeDescriptorDefect)> {
        self.0.as_ref()?.defect
    }

    pub(crate) fn identity(&self) -> Option<usize> {
        self.0.as_ref().map(|data| Arc::as_ptr(data) as usize)
    }

    /// A caller retaining a pre-link DTO must not pin the isolate's lease.
    /// Only the pointer table detaches. Indexes and names are immutable.
    pub(crate) fn admit(&mut self, account: &ResourceAccount) -> Result<(), ResourceError> {
        if self.0.as_ref().is_none_or(|data| data.lease.is_some()) {
            return Ok(());
        }
        let lease =
            account.reserve_exact(ResourceClass::SourceModuleBytes, self.retained_bytes())?;
        let data = self.0.as_mut().unwrap();
        if let Some(unique) = Arc::get_mut(data) {
            unique.lease = Some(lease);
        } else {
            let mut entries = Vec::new();
            entries
                .try_reserve_exact(data.entries.len())
                .map_err(|cause| ResourceError::Allocation {
                    class: ResourceClass::SourceModuleBytes,
                    capacity: data.entries.len(),
                    requested: size_of_val(&*data.entries) as u64,
                    cause,
                })?;
            entries.extend_from_slice(&data.entries);
            *data = Arc::new(ScopeData {
                entries: entries.into_boxed_slice(),
                bytes: data.bytes,
                defect: data.defect,
                lease: Some(lease),
            });
        }
        Ok(())
    }
}

impl From<Vec<ScopeDescriptor>> for ScopeTable {
    fn from(scopes: Vec<ScopeDescriptor>) -> Self {
        if scopes.is_empty() {
            return Self::default();
        }
        let count = scopes.len();
        let mut bytes = Self::table_bytes(count);
        let mut defect = (count > usize::from(CONTEXT_EXTENSION_BIT)).then_some((
            count,
            ScopeDescriptorDefect::TooManyScopes { scope_count: count },
        ));
        let entries = scopes
            .into_iter()
            .enumerate()
            .map(|(ordinal, descriptor)| {
                let (scope, retained, error) = SharedScope::freeze(descriptor);
                bytes = bytes.saturating_add(retained);
                if defect.is_none() {
                    defect = error.map(|error| (ordinal, error));
                }
                Arc::new(scope)
            })
            .collect();
        Self(Some(Arc::new(ScopeData {
            entries,
            bytes,
            defect,
            lease: None,
        })))
    }
}

impl std::ops::Deref for ScopeTable {
    type Target = [Arc<SharedScope>];
    fn deref(&self) -> &Self::Target {
        self.0.as_ref().map_or(&[], |data| &data.entries)
    }
}

impl PartialEq for ScopeTable {
    fn eq(&self, other: &Self) -> bool {
        **self == **other
    }
}
impl Eq for ScopeTable {}

impl Serialize for ScopeTable {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.iter().map(Arc::as_ref))
    }
}
impl<'de> Deserialize<'de> for ScopeTable {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Vec::<ScopeDescriptor>::deserialize(deserializer).map(Self::from)
    }
}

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

    /// Share `descriptor`.
    #[must_use]
    pub fn new(descriptor: ScopeDescriptor) -> Self {
        Self::freeze(descriptor).0
    }

    /// The sorted permutation orders equal spellings by physical slot.
    /// Walk it once for name uniqueness, cell initialization and byte accounting.
    /// Small scopes keep physical order and need at most 28 comparisons.
    fn freeze(descriptor: ScopeDescriptor) -> (Self, u64, Option<ScopeDescriptorDefect>) {
        use ScopeDescriptorDefect::*;
        let slots = &descriptor.slots;
        let mut index: Vec<_> = (0..Self::index_len(slots.len()) as u16).collect();
        index.sort_unstable_by(|&a, &b| {
            slots[a as usize]
                .name
                .as_str()
                .cmp(slots[b as usize].name.as_str())
                .then(a.cmp(&b))
        });
        let mut bytes = Self::shared_bytes(slots.len())
            .saturating_add((slots.capacity() * size_of::<SlotDescriptor>()) as u64);
        let mut initial_holes = 0;
        let mut derived_this = None;
        let mut duplicate = None;
        let mut second_this = None;
        for (i, slot) in slots.iter().enumerate() {
            bytes = bytes.saturating_add(text_heap_bytes(&slot.name));
            if i < u32::BITS as usize && slot.kind.initial_hole() {
                initial_holes |= 1 << i;
            }
            if slot.kind == SlotKind::DerivedThis && derived_this.replace(i).is_some() {
                second_this.get_or_insert(i);
            }
            // At physical slot i also check pair i of the sorted names. Report
            // the earliest duplicate in declaration order, regardless of sort.
            if slots.len() <= Self::LINEAR_SLOTS {
                if slots[..i].iter().any(|other| other.name == slot.name) {
                    duplicate.get_or_insert(i);
                }
            } else if i > 0 && !index.is_empty() {
                let a = usize::from(index[i - 1]);
                let b = usize::from(index[i]);
                if slots[a].name == slots[b].name {
                    duplicate = Some(duplicate.map_or(b, |old| old.min(b)));
                }
            }
        }
        let defect = if slots.len() > usize::from(ContextCoord::MAX_SLOT) + 1 {
            Some(TooManySlots {
                slot_count: slots.len(),
            })
        } else if descriptor.flags.strict && descriptor.flags.has_extension {
            Some(StrictExtension)
        } else if second_this.is_some_and(|i| duplicate.is_none_or(|j| i <= j)) {
            Some(DuplicateDerivedThis)
        } else {
            duplicate.map(|slot_index| DuplicateSlotName { slot_index })
        };
        (
            Self {
                descriptor,
                initial_holes,
                derived_this: derived_this.and_then(|i| u16::try_from(i).ok()),
                index: index.into_boxed_slice(),
                fingerprint: std::sync::OnceLock::new(),
            },
            bytes,
            defect,
        )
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
