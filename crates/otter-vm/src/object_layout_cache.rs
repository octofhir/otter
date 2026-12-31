//! Isolate-owned layouts for fixed and atomized host records.
//!
//! Native parsers and marshallers often see the same record signature many
//! times: one record-kind atom followed by the same ordered property atoms.
//! This module retains complete [`ObjectLayout`] tokens. Fixed null-prototype
//! RegExp records use typed slots; dynamic signatures use the ordered host
//! atom identities and the selected prototype root shape.
//!
//! # Contents
//! - [`RegExpRecordLayout`] — the three fixed null-prototype signatures.
//! - [`ObjectLayoutCache`] — their slots and the dynamic signature table.
//!
//! # Invariants
//! - Every cached shape belongs to the owning isolate and enters its root walk.
//! - Property order is part of the signature; tag identity partitions records
//!   that happen to expose the same keys. The root partitions ordinary realm
//!   prototypes and null-prototype bags without a second cache.
//! - Cache keys contain no GC handles and need no root tracing.
//! - A dynamic hit borrows the caller's atom slice without allocation. A fixed
//!   hit copies its retained token without atoms, root preparation or hashing.
//! - Fixed slots contain no realm prototype or dynamic signature entry. Their
//!   immutable geometry enters the same root walk as dynamic layouts and is
//!   independent of the values instances hold.
//!
//! # See also
//! - [`crate::handles::ObjectLayout`] — stable hidden-class token.
//! - [`crate::host_strings::HostAtom`] — opaque host-side name identity.

use crate::handles::ObjectLayout;
use crate::host_strings::{HostAtom, HostAtomId};
use rustc_hash::FxHasher;
use std::hash::{Hash, Hasher};

/// Fixed null-prototype records owned by the isolate's RegExp result builder.
#[derive(Clone, Copy, Debug)]
#[repr(usize)]
pub(crate) enum RegExpRecordLayout {
    /// Match metadata without an indices array.
    Match,
    /// Match metadata with an indices array.
    MatchWithIndices,
    /// The named-group property of an indices array.
    Indices,
}

impl RegExpRecordLayout {
    /// Final property order, with default writable/enumerable/configurable data attributes.
    pub(crate) const fn keys(self) -> &'static [&'static str] {
        match self {
            Self::Match => &["index", "input", "groups"],
            Self::MatchWithIndices => &["index", "input", "groups", "indices"],
            Self::Indices => &["groups"],
        }
    }
}

#[derive(Debug)]
struct LayoutEntry {
    hash: u64,
    tag: HostAtomId,
    root: crate::object::ShapeId,
    keys: Box<[HostAtomId]>,
    layout: ObjectLayout,
}

/// A lookup borrows its ordered keys. A miss carries the same hash
/// through shape preparation without holding any cache borrow across GC.
pub(crate) struct Signature<'a> {
    hash: u64,
    root: crate::object::ShapeId,
    tag: HostAtomId,
    keys: &'a [&'a HostAtom],
}

impl<'a> Signature<'a> {
    pub(crate) fn new(
        root: crate::object::ShapeId,
        tag: &HostAtom,
        keys: &'a [&'a HostAtom],
    ) -> Self {
        let tag = tag.id();
        let mut hasher = FxHasher::default();
        root.hash(&mut hasher);
        tag.hash(&mut hasher);
        keys.len().hash(&mut hasher);
        for key in keys {
            key.id().hash(&mut hasher);
        }
        Self {
            hash: hasher.finish(),
            root,
            tag,
            keys,
        }
    }

    fn matches(&self, entry: &LayoutEntry) -> bool {
        self.root == entry.root
            && self.tag == entry.tag
            && entry
                .keys
                .iter()
                .copied()
                .eq(self.keys.iter().map(|key| key.id()))
    }
}

/// Derived, non-GC layout state owned by one interpreter.
#[derive(Debug, Default)]
pub(crate) struct ObjectLayoutCache {
    layouts: hashbrown::HashTable<LayoutEntry>,
    regexp: [Option<ObjectLayout>; 3],
    /// The empty null-prototype lineage of Array expando bags.
    array_expando: Option<ObjectLayout>,
}

impl ObjectLayoutCache {
    /// Shape ids of every cached layout, for the root walk: a layout handed
    /// to an embedder must keep resolving.
    pub(crate) fn shape_ids(&self) -> impl Iterator<Item = crate::object::ShapeId> + '_ {
        self.layouts
            .iter()
            .map(|entry| entry.layout.shape_id())
            .chain(self.regexp.iter().flatten().map(ObjectLayout::shape_id))
            .chain(self.array_expando.iter().map(ObjectLayout::shape_id))
    }

    /// Read the fixed slot's immutable geometry without preparation.
    #[must_use]
    pub(crate) fn regexp(&self, kind: RegExpRecordLayout) -> Option<ObjectLayout> {
        self.regexp[kind as usize]
    }

    /// Publish one completed null-prototype lineage solely in its typed slot.
    pub(crate) fn insert_regexp(&mut self, kind: RegExpRecordLayout, layout: ObjectLayout) {
        debug_assert!(self.regexp[kind as usize].is_none());
        debug_assert_eq!(layout.len(), kind.keys().len());
        self.regexp[kind as usize] = Some(layout);
    }

    /// The empty layout of Array expando bags, once learned.
    pub(crate) fn array_expando(&self) -> Option<ObjectLayout> {
        self.array_expando
    }

    /// Publish the Array expando bag layout in its typed slot.
    pub(crate) fn insert_array_expando(&mut self, layout: ObjectLayout) {
        self.array_expando = Some(layout);
    }

    /// Return the complete layout for `tag + keys`, if already learned.
    ///
    /// The caller's atom slice is compared in place, so a hit allocates no
    /// temporary signature and never enters the isolate name interner.
    #[must_use]
    pub(crate) fn get(&self, signature: &Signature<'_>) -> Option<ObjectLayout> {
        self.layouts
            .find(signature.hash, |entry| signature.matches(entry))
            .map(|entry| entry.layout)
    }

    /// Remember a completed signature, checking identity even on a hash collision.
    pub(crate) fn insert(&mut self, signature: Signature<'_>, layout: ObjectLayout) {
        debug_assert!(self.get(&signature).is_none());
        let Signature {
            hash,
            root,
            tag,
            keys,
        } = signature;
        let keys = keys.iter().map(|key| key.id()).collect();
        self.layouts.insert_unique(
            hash,
            LayoutEntry {
                hash,
                root,
                tag,
                keys,
                layout,
            },
            |entry| entry.hash,
        );
    }
}

#[cfg(test)]
mod tests;
