//! Heap-owned canonical hidden-class interning and weak lifetime.
//!
//! # Contents
//! - `ShapeInterner` owns the isolate's one id, transition and state-variant table.
//! - Heap-only preparation probes the atom-keyed transition before preparing
//!   the canonical spelling or allocating the child.
//! - Root tracing, turn pins, weak pruning and restored-page rebuilding share that owner.
//! - A weak `[[Prototype]]`-change cache maps a shape and a lineage root to the
//!   shape its slots replay to there.
//!
//! # Invariants
//! - The heap's `IsolateNames` owns exactly one interner; no heap pointer is retained.
//! - Shape handles are non-moving old-space cells. Only current-turn pins are strong.
//! - No table or payload borrow crosses GC allocation, root publication or observation.
//! - Transition identity uses stable parent and atom ids, descriptors.
//! - Shapes encode immutable geometry and descriptors; numeric stores never
//!   create variants, rewrite prefixes or change transition identity.
//! - Captured child ids resolve only through this heap’s weak id map.
//! - Append children inherit the provisional state and capacity of their
//!   parent. Slack tracking completes the entire family in one operation,
//!   using the same child index as ordinary transition enumeration.
//! - Dictionary shapes never resolve through ordinary shape ids.
//!
//! # See also
//! - `super::shape_runtime` is the interpreter's observation facade.
//! - `crate::isolate_names` owns this value and dispatches its GC callbacks.

#![forbid(unsafe_code)]

use super::descriptor::PropertyFlags;
use super::shape_body::ShapeKey;
use super::shape_body::{self, ShapeBody, ShapeHandle};
use super::{ShapeId, ShapeState};
use crate::heap_read::CurrentPayload as _;
use crate::heap_read::RootCurrent as _;
use crate::isolate_names::IsolateNames;
use crate::property_atom::{AtomId, AtomizedPropertyKey};
use crate::string::{JsStringHandle, gc_body::alloc_old_string_body_with_roots};
use otter_gc::heap::PendingRoots;
use otter_gc::raw::RawGc;
use otter_gc::{GcHeap, HandleScope};
use rustc_hash::{FxHashMap, FxHashSet};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct TransitionKey {
    parent: ShapeId,
    atom: AtomId,
    /// Attribute bits of the appended slot. Keying transitions by attributes
    /// (not just the key) keeps a `define`-with-non-default-attributes append
    /// on a distinct shape from an ordinary default-data append of the same
    /// key, so shape-id IC guards invalidate correctly.
    flags: PropertyFlags,
    /// Data vs accessor for the appended slot — part of the transition
    /// identity for the same reason as [`Self::flags`].
    is_accessor: bool,
}

/// The weakly held tables: every shape by id and the transition cache.
#[derive(Default)]
pub(crate) struct WeakShapeTables {
    handles_by_id: FxHashMap<ShapeId, ShapeHandle>,
    transitions: FxHashMap<TransitionKey, ShapeHandle>,
    /// Captured edges have no handles. New transitions append locally.
    captured: Option<std::sync::Arc<crate::snapshot::ShapeChildren>>,
    children: FxHashMap<ShapeId, smallvec::SmallVec<[ShapeHandle; 2]>>,
    /// Rooted state variants are weak and keyed by stable source identity.
    state_variants: FxHashMap<(ShapeId, ShapeState), ShapeHandle>,
    /// A shape's slots replayed onto another lineage root (a `[[Prototype]]`
    /// change), keyed by the source and the root; weak like the variants.
    prototype_variants: FxHashMap<(ShapeId, ShapeId), ShapeHandle>,
    /// Distinct shapes pinned during the current outermost turn, in first-pin order.
    /// The stable id is only an index; the handle is the sole strong root slot.
    pinned: indexmap::IndexMap<
        ShapeId,
        ShapeHandle,
        std::hash::BuildHasherDefault<rustc_hash::FxHasher>,
    >,
}

impl WeakShapeTables {
    /// Captured edges precede local appends. Resolve captured identities in
    /// this heap so a collected shape is never visited through a stale offset.
    fn extend_children(&self, parent: ShapeId, output: &mut impl Extend<ShapeHandle>) {
        if let Some(captured) = &self.captured {
            output.extend(
                captured
                    .children(parent)
                    .filter_map(|id| self.handles_by_id.get(&id).copied()),
            );
        }
        if let Some(local) = self.children.get(&parent) {
            output.extend(local.iter().copied());
        }
    }

    /// Resolve a complete layout cache under one table borrow. Like turn pins,
    /// the non-moving shapes need marking only, never nursery fixup.
    pub(crate) fn mark_layouts(
        &self,
        ids: impl Iterator<Item = ShapeId>,
        visit: &mut dyn FnMut(otter_gc::GcEdge),
    ) {
        use otter_gc::RootStorage;
        for id in ids {
            if let Some(shape) = self.handles_by_id.get(&id) {
                shape.mark(visit);
            }
        }
    }

    /// Retain a shape once per turn. Shapes are non-moving and their ids are
    /// never reused; ending a turn clears this same strong-root authority.
    fn pin(&mut self, heap: &GcHeap, shape: ShapeHandle) {
        let id = heap.read_payload(shape, ShapeBody::id);
        self.pinned.entry(id).or_insert(shape);
    }
}

/// One isolate's canonical shape authority, owned by its heap.
#[derive(Default)]
pub(crate) struct ShapeInterner {
    /// Shared with the isolate's compilations, which read it while the
    /// mutator is not writing it.
    tables: std::sync::Arc<crate::mutator_owned::MutatorCell<WeakShapeTables>>,
}

impl ShapeInterner {
    fn of(heap: &GcHeap) -> &Self {
        IsolateNames::of(heap).shapes()
    }

    /// Run `f` over the tables, as the mutator reads them.
    pub(crate) fn with_tables<R>(
        heap: &GcHeap,
        f: impl FnOnce(&WeakShapeTables) -> R,
    ) -> Option<R> {
        Some(f(&Self::of(heap).tables.borrow()))
    }

    /// The tables, for an isolate's compilations.
    pub(crate) fn shared_tables(
        heap: &GcHeap,
    ) -> std::sync::Arc<crate::mutator_owned::MutatorCell<WeakShapeTables>> {
        std::sync::Arc::clone(&Self::of(heap).tables)
    }

    /// Register a rooted ordinary lineage, pinning each identity once this turn.
    ///
    /// An interned shape's whole lineage is interned with it (a live child
    /// keeps its ancestors), so registering it again only pins it for the
    /// current turn.
    pub(crate) fn register_shape(heap: &GcHeap, shape: ShapeHandle) {
        let (id, dictionary_shape) =
            heap.read_payload(shape, |body| (body.id(), body.is_dictionary()));
        if !dictionary_shape {
            let mut tables = Self::of(heap).tables.borrow_mut();
            if tables.handles_by_id.get(&id) == Some(&shape) {
                tables.pinned.entry(id).or_insert(shape);
                return;
            }
        }
        let root = shape_body::lineage_root_of(heap, shape);
        let (root_id, dictionary) =
            heap.read_payload(root, |body| (body.id(), body.dictionary(root)));
        let mut tables = Self::of(heap).tables.borrow_mut();
        tables.handles_by_id.insert(root_id, root);
        tables.pinned.entry(root_id).or_insert(root);
        tables.pin(heap, dictionary);
        if dictionary_shape {
            return;
        }
        let mut current = shape;
        while current != root {
            Self::register_child::<false>(heap, &mut tables, current);
            tables.pin(heap, current);
            current = heap.read_payload(current, ShapeBody::parent);
        }
    }

    fn register_child<const RESTORING: bool>(
        heap: &GcHeap,
        tables: &mut WeakShapeTables,
        child: ShapeHandle,
    ) {
        let (id, parent, atom, flags, is_accessor) = heap.read_payload(child, |body| {
            (
                body.id(),
                body.parent(),
                body.transition_atom(),
                body.own_flags(),
                body.own_is_accessor(),
            )
        });
        let parent = heap.read_payload(parent, ShapeBody::id);
        let key = TransitionKey {
            parent,
            atom,
            flags,
            is_accessor,
        };
        tables.handles_by_id.insert(id, child);
        use std::collections::hash_map::Entry;
        match tables.transitions.entry(key) {
            Entry::Occupied(existing) => {
                assert_eq!(*existing.get(), child, "one canonical child per transition")
            }
            Entry::Vacant(entry) => {
                entry.insert(child);
                if !RESTORING {
                    tables.children.entry(parent).or_default().push(child);
                }
            }
        }
    }

    /// Allocate a root/dictionary pair and register it before returning.
    pub(crate) fn new_root(
        heap: &mut GcHeap,
        prototype: shape_body::ShapePrototype,
        inline_capacity: usize,
        previous_layout_root: ShapeHandle,
        state: ShapeState,
        external_visit: &mut PendingRoots<'_>,
    ) -> Result<ShapeHandle, otter_gc::OutOfMemory> {
        let root = shape_body::alloc_root_shape_body_with_roots(
            heap,
            prototype,
            inline_capacity,
            previous_layout_root,
            state,
            external_visit,
        )?;
        Self::register_shape(heap, root);
        Ok(root)
    }

    /// Complete one provisional family's physical geometry without allocating under a borrow.
    pub(crate) fn finish_slack_tracking(
        heap: &mut GcHeap,
        root: ShapeHandle,
        required: usize,
        external_visit: &mut PendingRoots<'_>,
    ) -> Result<(), otter_gc::OutOfMemory> {
        let mut nodes = smallvec::SmallVec::<[ShapeHandle; 8]>::new();
        nodes.push(root);
        let capacity = shape_body::inline_capacity_of(root);
        let mut used = required;
        {
            let tables = Self::of(heap).tables.borrow();
            let mut index = 0;
            while index < nodes.len() {
                let (id, count) = heap.read_payload(nodes[index], |body| {
                    debug_assert!(body.state().is_provisional());
                    (body.id(), body.property_count())
                });
                used = used.max(count as usize);
                tables.extend_children(id, &mut nodes);
                index += 1;
            }
        }
        let finished = used.min(capacity);
        let mut visit = |visitor: &mut otter_gc::BodyTracer<'_>| {
            for node in &mut nodes {
                visitor.handle(node);
            }
            external_visit(visitor);
        };
        let dictionary =
            shape_body::alloc_dictionary_shape_body_with_roots(heap, root, finished, &mut visit)?;
        for &node in &nodes {
            shape_body::finish_slack_tracking(heap, node, finished, dictionary);
        }
        Self::of(heap).tables.borrow_mut().pin(heap, dictionary);
        Ok(())
    }

    /// Prepare an immutable same-geometry state variant through canonical children.
    pub(crate) fn state_with_roots(
        heap: &mut GcHeap,
        source: ShapeHandle,
        state: ShapeState,
        external_visit: &mut PendingRoots<'_>,
    ) -> Result<ShapeHandle, otter_gc::OutOfMemory> {
        // A hit needs only immutable scalars. On a miss the lineage builder
        // roots the source before its first collecting operation.
        let (current, source_id) = heap.read_payload(source, |body| (body.state(), body.id()));
        if current == state {
            return Ok(source);
        }
        let existing = Self::of(heap)
            .tables
            .borrow()
            .state_variants
            .get(&(source_id, state))
            .copied();
        if let Some(target) = existing {
            return Ok(target);
        }
        let result = super::state_transition::prepare_state_shape_uncached(
            heap,
            source,
            state,
            external_visit,
        )?;
        Self::register_shape(heap, result);
        Self::of(heap)
            .tables
            .borrow_mut()
            .state_variants
            .insert((source_id, state), result);
        Ok(result)
    }

    /// The shape `source`'s slots took when replayed onto `root`, if that
    /// replay was recorded and both are still the shapes it was keyed by.
    pub(crate) fn prototype_variant(
        heap: &GcHeap,
        source: ShapeHandle,
        root: ShapeHandle,
    ) -> Option<ShapeHandle> {
        let key = (
            heap.read_payload(source, ShapeBody::id),
            heap.read_payload(root, ShapeBody::id),
        );
        Self::of(heap)
            .tables
            .borrow()
            .prototype_variants
            .get(&key)
            .copied()
    }

    /// Record that `source`'s slots replayed onto `root` give `result`. The
    /// replay depends on nothing else: the source's ordered keys and
    /// attributes, and the root's prototype, capacity and state.
    pub(crate) fn record_prototype_variant(
        heap: &GcHeap,
        source: ShapeHandle,
        root: ShapeHandle,
        result: ShapeHandle,
    ) {
        let key = (
            heap.read_payload(source, ShapeBody::id),
            heap.read_payload(root, ShapeBody::id),
        );
        Self::of(heap)
            .tables
            .borrow_mut()
            .prototype_variants
            .insert(key, result);
    }

    pub(crate) fn handle_for_id(
        heap: &impl crate::heap_read::HeapRead,
        id: ShapeId,
    ) -> Option<ShapeHandle> {
        heap.with_shape_tables(|tables| tables.handles_by_id.get(&id).copied())
            .flatten()
    }

    pub(crate) fn transitions_for_snapshot(heap: &GcHeap) -> Vec<(ShapeId, ShapeHandle)> {
        Self::of(heap)
            .tables
            .borrow()
            .transitions
            .iter()
            .map(|(key, child)| (key.parent, *child))
            .collect()
    }

    /// Intern the canonical old-space key, releasing isolate borrows before allocation.
    pub(crate) fn intern_key_with_roots(
        heap: &mut GcHeap,
        key: AtomizedPropertyKey<'_>,
        external_visit: &mut PendingRoots<'_>,
    ) -> Result<(JsStringHandle, AtomId), otter_gc::OutOfMemory> {
        Self::key_string_with_roots(
            heap,
            key.name(),
            Self::string_atom(heap, key),
            external_visit,
        )
    }

    fn key_string_with_roots(
        heap: &mut GcHeap,
        name: &str,
        atom: AtomId,
        external_visit: &mut PendingRoots<'_>,
    ) -> Result<(JsStringHandle, AtomId), otter_gc::OutOfMemory> {
        if let Some(handle) = IsolateNames::of(heap).key_string(atom) {
            return Ok((handle, atom));
        }
        let units: smallvec::SmallVec<[u16; 32]> = otter_bytecode::wtf16::units(name).collect();
        let handle = alloc_old_string_body_with_roots(heap, &units, external_visit)?;
        let isolate = IsolateNames::of_mut(heap);
        let atom = if atom == AtomId::NONE {
            isolate.names_mut().intern(name)
        } else {
            atom
        };
        isolate.set_key_string(atom, handle);
        crate::string::gc_body::cache_atom(heap, handle, atom);
        Ok((handle, atom))
    }

    fn string_atom(heap: &GcHeap, key: AtomizedPropertyKey<'_>) -> AtomId {
        debug_assert!(key.symbol_handle().is_none());
        let atom = key.atom().id();
        if atom == AtomId::NONE {
            IsolateNames::of(heap).names().lookup(key.name())
        } else {
            atom
        }
    }

    /// Every interned child of `parent`: the shapes one own-property append
    /// to an object of that shape has produced, in registration order.
    pub(crate) fn children_of(
        heap: &impl crate::heap_read::HeapRead,
        parent: ShapeHandle,
    ) -> smallvec::SmallVec<[ShapeHandle; 2]> {
        let parent = heap.read_payload(parent, ShapeBody::id);
        heap.with_shape_tables(|tables| {
            let mut result = smallvec::SmallVec::new();
            tables.extend_children(parent, &mut result);
            result
        })
        .unwrap_or_default()
    }

    /// The interned default-data child of `parent` appending `atom`, if one
    /// exists. Never allocates.
    pub(crate) fn data_child(
        heap: &impl crate::heap_read::HeapRead,
        parent: ShapeHandle,
        atom: AtomId,
    ) -> Option<ShapeHandle> {
        Self::child_exact_if_cached(heap, parent, atom, PropertyFlags::data_default(), false)
    }

    pub(crate) fn child_if_cached(
        heap: &GcHeap,
        parent: ShapeHandle,
        key: &str,
        flags: PropertyFlags,
        is_accessor: bool,
    ) -> Option<ShapeHandle> {
        let atom = crate::isolate_names::names(heap).lookup(key);
        Self::child_exact_if_cached(heap, parent, atom, flags, is_accessor)
    }

    fn child_exact_if_cached(
        heap: &impl crate::heap_read::HeapRead,
        parent: ShapeHandle,
        atom: AtomId,
        flags: PropertyFlags,
        is_accessor: bool,
    ) -> Option<ShapeHandle> {
        let key = TransitionKey {
            parent: heap.read_payload(parent, ShapeBody::id),
            atom,
            flags,
            is_accessor,
        };
        heap.with_shape_tables(|tables| tables.transitions.get(&key).copied())
            .flatten()
    }

    /// Intern one immutable descriptor/key append on its exact parent.
    pub(crate) fn child_with_roots(
        heap: &mut GcHeap,
        parent: ShapeHandle,
        key: AtomizedPropertyKey<'_>,
        flags: PropertyFlags,
        is_accessor: bool,
        external_visit: &mut PendingRoots<'_>,
    ) -> Result<(ShapeHandle, bool), otter_gc::OutOfMemory> {
        let atom = Self::string_atom(heap, key);
        if atom != AtomId::NONE
            && let Some(child) = Self::child_exact_if_cached(heap, parent, atom, flags, is_accessor)
        {
            return Ok((child, true));
        }
        let scope = HandleScope::new(heap.handle_stack());
        let parent = scope.local(parent, heap);
        let (key, atom) = Self::key_string_with_roots(heap, key.name(), atom, external_visit)?;
        Self::allocate_child(
            heap,
            &parent,
            ShapeKey::string(key),
            atom,
            flags,
            is_accessor,
            external_visit,
        )
    }

    /// Intern one symbol-keyed append on its exact parent: the symbol keys
    /// the slot by its own atom.
    pub(crate) fn symbol_child_with_roots(
        heap: &mut GcHeap,
        parent: ShapeHandle,
        key: crate::symbol::JsSymbol,
        flags: PropertyFlags,
        is_accessor: bool,
        external_visit: &mut PendingRoots<'_>,
    ) -> Result<(ShapeHandle, bool), otter_gc::OutOfMemory> {
        let atom = key.property_atom(heap);
        Self::child_atom_with_roots(
            heap,
            parent,
            ShapeKey::symbol(key.handle()),
            atom,
            flags,
            is_accessor,
            external_visit,
        )
    }

    /// Intern one atomized append; stored values never change shape identity.
    pub(crate) fn child_atom_with_roots(
        heap: &mut GcHeap,
        parent: ShapeHandle,
        key: ShapeKey,
        atom: AtomId,
        flags: PropertyFlags,
        is_accessor: bool,
        external_visit: &mut PendingRoots<'_>,
    ) -> Result<(ShapeHandle, bool), otter_gc::OutOfMemory> {
        if let Some(child) = Self::child_exact_if_cached(heap, parent, atom, flags, is_accessor) {
            return Ok((child, true));
        }
        let scope = HandleScope::new(heap.handle_stack());
        Self::allocate_child(
            heap,
            &scope.local(parent, heap),
            key,
            atom,
            flags,
            is_accessor,
            external_visit,
        )
    }

    fn allocate_child(
        heap: &mut GcHeap,
        parent: &otter_gc::Local<'_, ShapeBody>,
        key: ShapeKey,
        atom: AtomId,
        flags: PropertyFlags,
        is_accessor: bool,
        external_visit: &mut PendingRoots<'_>,
    ) -> Result<(ShapeHandle, bool), otter_gc::OutOfMemory> {
        // The shape allocator roots the key while preparing its table;
        // the pending ShapeBody then traces its own transition key.
        let child = shape_body::alloc_child_shape_body_with_roots(
            heap,
            parent,
            key,
            atom,
            flags,
            is_accessor,
            external_visit,
        )?;
        let mut tables = Self::of(heap).tables.borrow_mut();
        Self::register_child::<false>(heap, &mut tables, child);
        tables.pin(heap, child);
        Ok((child, false))
    }

    /// Only the distinct current-turn pins are strong roots.
    pub(crate) fn trace_roots(&self, visitor: &mut dyn FnMut(RawGc)) {
        for shape in self.tables.borrow().pinned.values() {
            visitor(shape.raw());
        }
    }

    pub(crate) fn unpin_turn_shapes(heap: &GcHeap) {
        Self::of(heap).tables.borrow_mut().pinned.clear();
    }

    /// Forget white old-space handles immediately before physical sweep.
    pub(crate) fn sweep_dead(&self, heap: &GcHeap) {
        let mut dead = FxHashSet::default();
        let mut tables = self.tables.borrow_mut();
        let WeakShapeTables {
            handles_by_id,
            transitions,
            children,
            state_variants,
            prototype_variants,
            ..
        } = &mut *tables;
        handles_by_id.retain(|_, shape| {
            let live = heap.is_marked(shape.raw());
            if !live {
                dead.insert(shape.offset());
            }
            live
        });
        state_variants.retain(|(source, _), result| {
            handles_by_id.contains_key(source) && heap.is_marked(result.raw())
        });
        prototype_variants.retain(|(source, root), result| {
            handles_by_id.contains_key(source)
                && handles_by_id.contains_key(root)
                && heap.is_marked(result.raw())
        });
        if dead.is_empty() {
            return;
        }
        transitions.retain(|_, child| !dead.contains(&child.offset()));
        children.retain(|parent, shapes| {
            shapes.retain(|child| !dead.contains(&child.offset()));
            handles_by_id.contains_key(parent) && !shapes.is_empty()
        });
    }

    /// Reconstruct the one authority from admitted, relocated live pages without GC allocation.
    /// Derived source-to-state associations start empty; structural child identity does not.
    pub(crate) fn rebuild_restored(
        heap: &mut GcHeap,
        shapes: Vec<ShapeHandle>,
        captured: &std::sync::Arc<crate::snapshot::ShapeChildren>,
    ) {
        let children = captured.edges.len();
        let mut tables = WeakShapeTables {
            captured: Some(std::sync::Arc::clone(captured)),
            ..Default::default()
        };
        // Capture excludes dictionary partners and counts actual transitions.
        debug_assert!(children <= shapes.len());
        tables.handles_by_id.reserve(shapes.len());
        tables.transitions.reserve(children);
        let mut keys = Vec::with_capacity(children);
        for shape in shapes {
            debug_assert!(!shape_body::is_dictionary_of(shape));
            let (id, root, atom, key) = heap.read_payload(shape, |body| {
                (
                    body.id(),
                    body.is_root(),
                    body.transition_atom(),
                    body.transition_key(),
                )
            });
            if root {
                tables.handles_by_id.insert(id, shape);
            } else {
                Self::register_child::<true>(heap, &mut tables, shape);
                keys.push((atom, key));
            }
        }
        debug_assert_eq!(keys.len(), children);
        let isolate = IsolateNames::of_mut(heap);
        for (atom, key) in keys {
            if let Some(key) = key.as_string()
                && isolate.key_string(atom).is_none()
            {
                isolate.set_key_string(atom, key);
            }
        }
        *isolate.shapes().tables.borrow_mut() = tables;
    }

    #[cfg(test)]
    pub(crate) fn pinned_shapes(heap: &GcHeap) -> Vec<ShapeHandle> {
        Self::of(heap)
            .tables
            .borrow()
            .pinned
            .values()
            .copied()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slack_tracking_uses_all_live_branches_and_preserves_the_child_index() {
        let mut heap = GcHeap::new().unwrap();
        let mut shapes = super::super::ShapeRuntime::new(&mut heap).unwrap();
        let root = shapes
            .new_root(
                &mut heap,
                shape_body::ShapePrototype::Null,
                8,
                ShapeHandle::null(),
                ShapeState::ORDINARY.with_provisional(true),
                &mut |_| {},
            )
            .unwrap();
        let mut append = |parent, name: &str| {
            shapes
                .child_with_roots(
                    &mut heap,
                    parent,
                    name,
                    PropertyFlags::data_default(),
                    false,
                    &mut |_| {},
                )
                .unwrap()
        };
        let left = append(root, "x");
        let right = append(root, "y");
        let deepest = append(right, "z");

        shapes
            .finish_slack_tracking(&mut heap, root, 1, &mut |_| {})
            .unwrap();
        for node in [root, left, right, deepest] {
            assert_eq!(shape_body::inline_capacity_of(node), 2);
            assert!(!heap.read_payload(node, |body| body.state().is_provisional()));
        }
        assert_eq!(
            ShapeInterner::children_of(&heap, root).as_slice(),
            &[left, right]
        );
        assert_eq!(
            ShapeInterner::children_of(&heap, right).as_slice(),
            &[deepest]
        );
    }
}
