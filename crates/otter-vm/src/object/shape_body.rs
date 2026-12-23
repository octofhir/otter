//! GC-managed hidden-class layout nodes.
//!
//! Shape layouts are immutable after allocation (except that finishing a
//! constructor lineage's slack tracking shrinks its capacity and clears its
//! provisional state once, in place). A monotone stability byte records
//! whether an object has left the shape, and an atomic field summary records
//! the values stored in its own data slot. Each node records the transition from
//! their parent — parent shape, added property key, property count, and the
//! slot offset assigned to that key — together with what every object of the
//! lineage shares: its `[[Prototype]]` and its dictionary shape. Transition
//! tables and flattened lookup caches live outside this GC body so mutation
//! never requires `Cell`/`RefCell` inside traced payloads.
//!
//! # Contents
//! - [`ShapeBody`] — immutable hidden-class layout node.
//! - [`ShapePrototype`] — the lineage's `[[Prototype]]` as a shape stores it.
//! - [`alloc_root_shape_body_with_roots`] — allocate a prototype's empty root
//!   shape together with its dictionary shape.
//! - [`alloc_child_shape_body_with_roots`] — allocate one append transition.
//! - [`null_root`] selects the initial ordinary allocation root.
//! - [`null_root_head`] / [`set_null_root`] own the cached capacity/state root
//!   chain in one heap embedder slot, independent of allocation semantics.
//! - [`shape_offset_of_atom`] / [`shape_slot_of_atom`]
//!   / [`shape_key_at_offset`] / [`shape_slot_attrs`] — slot lookups: the
//!   lineage's flat key table ([`super::shape_keys`]) once a shape has
//!   [`super::shape_keys::SHAPE_KEYS_MIN`] keys, the parent chain below.
//! - [`shape_keys_ordered`] — parent-chain reader.
//! - [`note_left`] / [`is_stable`] — monotone membership-stability tracking.
//! - [`add_watcher`] / [`set_watchers`] / [`watchers`] — code subscriptions a writer of
//!   either monotone fact fires (see [`crate::code_dependencies`]).
//! - `field_owner` / `field_type_snapshot` — defining-slot summary ownership.
//!
//! # Invariants
//! - `parent == Gc::null()` and `transition_key == Gc::null()` only for a
//!   root or a dictionary shape, the only nodes whose `transition_atom` is
//!   [`AtomId::NONE`].
//! - Every node shares its root's inline capacity, prototype and dictionary
//!   shape. Capacity changes only when slack tracking finishes a provisional
//!   lineage: the whole transition tree shrinks together to a capacity every
//!   node's fields fit, and objects allocated before keep wider cells. Normal/dictionary roots partition capacity identities: a
//!   shape fixes its objects' `[[Prototype]]`, so a prototype change is a
//!   change of shape. A dictionary shape describes no keys (a dictionary
//!   object keeps them in its sidecar) and is its own dictionary shape.
//! - A node's `transition_atom` is the isolate-global atom of its
//!   `transition_key`; the two never disagree.
//! - A non-root `own_field` has the parent's `property_count` as its logical slot.
//! - `property_count` is the number of string-keyed own slots represented by
//!   the full parent chain.
//! - Every change of an existing object's shape clears its former shape's
//!   stability byte before publication. The byte never returns to one.
//! - A writer that clears a watched stability byte or widens a watched field
//!   summary fires the shape's subscribers of that kind before returning.
//! - Append descendants share each ancestor's data-field summary. Its scalar
//!   shape identities are historical and require stable targets for a proof.
//! - Transition/cache mutation belongs to the heap-owned shape interner.
//!   A shape names its key table at
//!   allocation and never changes it; the table grows in place only past
//!   every naming shape's key count (see [`super::shape_keys`]).
//! - New null-prototype capacity/state roots prepend to one immutable chain.
//!   Ordinary allocation always selects its initial ordinary root, so prototype,
//!   non-extensible or provisional state never leaks from a cache head.
//! - The C layout exposes layout fields and monotone scalar summaries to generated
//!   probes; shapes live in non-moving old space, so a handle
//!   never relocates. Shapes are collectable (see
//!   [`super::shape_interner`]); an id is never reused, a handle may be once
//!   its shape is collected.
//!
//! # See also
//! - <https://tc39.es/ecma262/#sec-ordinary-object-internal-methods-and-internal-slots>
//! - <https://tc39.es/ecma262/#sec-ordinary-object-internal-methods-and-internal-slots-ownpropertykeys>
//! - Architecture plan §4.1 (hidden classes).

use std::sync::atomic::{AtomicPtr, AtomicU8, AtomicU64, Ordering};

use otter_gc::BodyTracer;
use otter_gc::GcHeap;
use otter_gc::heap::RootSlotVisitor;
use otter_gc::raw::RawGc;

use crate::code_dependencies::{ShapeFact, ShapeWatchers};
use crate::property_atom::AtomId;
use crate::string::JsStringHandle;

use super::descriptor::PropertyFlags;
use super::{LookupFact, ShapeId, ShapeState, next_shape_id};

/// Reserved [`otter_gc::SafeTraceable::TYPE_TAG`] for [`ShapeBody`].
///
/// `0x12` is already used by `ArrayBody` in this branch, so shapes use a fresh
/// tag in the active VM payload range.
pub const SHAPE_BODY_TYPE_TAG: u8 = 0x22;

/// GC handle to a hidden-class layout node.
pub type ShapeHandle = otter_gc::Gc<ShapeBody>;

/// A lineage's `[[Prototype]]`: `null`, an ordinary object (the compressed
/// handle generated code reads), or a non-ordinary value — a function, an
/// array, a Proxy — that ordinary chain walks cannot follow.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum ShapePrototype {
    /// `null`.
    Null,
    /// An ordinary object.
    Object(super::JsObject),
    /// A non-ordinary object value.
    Value(crate::Value),
}

/// Immutable hidden-class layout node.
#[derive(Debug)]
#[repr(C)]
pub struct ShapeBody {
    /// VM-local identity used by property inline-cache guards.
    id: ShapeId,
    /// Values stored in this node's data field, shared by its descendants.
    field_type: AtomicU64,
    /// Parent shape, or `Gc::null()` for root.
    parent: ShapeHandle,
    /// Key added by this transition, or [`ShapeKey::NULL`] for root.
    transition_key: ShapeKey,
    /// Isolate-global atom of [`Self::transition_key`], or [`AtomId::NONE`]
    /// for the root. This is the identity every chain walk compares: one
    /// `u32` per link instead of a string content compare per link.
    transition_atom: AtomId,
    /// Number of string-keyed slots represented by this shape.
    property_count: u32,
    /// Slot assigned to [`Self::transition_key`]. Zero for root.
    own_field: super::FieldLocation,
    /// Attribute bits (`writable`/`enumerable`/`configurable`) of the slot
    /// added by this transition. Default-data for ordinary appends; carries
    /// non-default attributes when the transition was created by a
    /// descriptor/define path. The source of truth for a shaped object's
    /// per-slot attributes. Dictionary descriptors live only in their sidecar.
    /// Meaningless for the root.
    own_flags: PropertyFlags,
    /// `true` when the slot added by this transition is an accessor rather
    /// than a data property. Meaningless for the root.
    own_is_accessor: bool,
    /// Number of persistent in-object words; fixed except when slack tracking
    /// finishes a provisional lineage.
    inline_capacity: u8,
    /// Whether this shape or an ancestor keys a slot by a symbol.
    symbol_keys: bool,
    /// Previous root for this prototype, capacity and state cache; roots only.
    previous_layout_root: ShapeHandle,
    /// Immutable storage, lookup, extensibility, prototype-role and sampling facts.
    state: ShapeState,
    /// The lineage's ordinary-object `[[Prototype]]`; null for a `null` or a
    /// non-ordinary prototype.
    prototype: super::JsObject,
    /// The lineage's non-ordinary `[[Prototype]]`, or `undefined`.
    prototype_value: crate::Value,
    /// The lineage's dictionary shape; in the dictionary shape itself, which
    /// is its own, the lineage's root.
    dictionary: ShapeHandle,
    /// The keys `for-in` visits on this shape's objects (the enum cache):
    /// an array of the enumerable string keys in own-key order, filled on
    /// first need and never changed; `undefined` until then.
    enum_cache: crate::Value,
    /// The lineage's flat key table this shape reads its first
    /// `property_count` entries of; null below
    /// [`super::shape_keys::SHAPE_KEYS_MIN`] keys, where lookups walk the
    /// chain.
    keys: super::shape_keys::ShapeKeysHandle,
    /// One while no object has ever left this shape; zero forever after.
    /// An object proven to have a still-stable shape before an operation
    /// that may run code still has it afterwards, which generated code
    /// confirms by reading this byte instead of the object.
    stable: AtomicU8,
    /// [`ShapeFact`] bits some installed generation subscribed to: a writer
    /// that changes a watched fact fires its subscribers.
    watched: AtomicU8,
    /// The registry-owned subscription list behind `watched`, or null.
    watchers: AtomicPtr<ShapeWatchers>,
}

/// Byte generated code reads to confirm a shape still has every object it
/// had (see [`ShapeBody`]'s `stable`).
pub(crate) const SHAPE_BODY_STABLE_OFFSET: usize = std::mem::offset_of!(ShapeBody, stable);

/// Watch bits generated writers read before clearing the stable byte or
/// widening the field summary (see [`ShapeBody`]'s `watched`).
pub(crate) const SHAPE_BODY_WATCHED_OFFSET: usize = std::mem::offset_of!(ShapeBody, watched);

/// Atomic summary word for the data field introduced by this shape.
pub(crate) const SHAPE_BODY_FIELD_TYPE_OFFSET: usize = std::mem::offset_of!(ShapeBody, field_type);

/// Identity word read by generated probes of the shared property lookup table.
pub(crate) const SHAPE_BODY_ID_OFFSET: usize = std::mem::offset_of!(ShapeBody, id);

/// `u32` property count, read by generated code that needs a shaped object's
/// slot count without a compile-time shape.
pub(crate) const SHAPE_BODY_PROPERTY_COUNT_OFFSET: usize =
    std::mem::offset_of!(ShapeBody, property_count);
pub(crate) const SHAPE_BODY_INLINE_CAPACITY_OFFSET: usize =
    std::mem::offset_of!(ShapeBody, inline_capacity);

/// Sole state byte read by generated dynamic guards.
pub(crate) const SHAPE_BODY_STATE_OFFSET: usize = std::mem::offset_of!(ShapeBody, state);

/// Compressed ordinary-object prototype generated chain walks read.
pub(crate) const SHAPE_BODY_PROTOTYPE_OFFSET: usize = std::mem::offset_of!(ShapeBody, prototype);

pub(crate) const SHAPE_BODY_KEYS_OFFSET: usize = std::mem::offset_of!(ShapeBody, keys);
/// Cell byte of a shape's symbol-keys flag (nonzero when the shape or an
/// ancestor keys a slot by a symbol), for generated code.
pub const SHAPE_SYMBOL_KEYS_BYTE: u32 =
    (otter_gc::header::HEADER_SIZE + std::mem::offset_of!(ShapeBody, symbol_keys)) as u32;
pub(crate) const SHAPE_BODY_PARENT_OFFSET: usize = std::mem::offset_of!(ShapeBody, parent);
pub(crate) const SHAPE_BODY_ATOM_OFFSET: usize = std::mem::offset_of!(ShapeBody, transition_atom);
pub(crate) const SHAPE_BODY_FIELD_OFFSET: usize = std::mem::offset_of!(ShapeBody, own_field);

pub(crate) const SHAPE_BODY_ACCESSOR_OFFSET: usize =
    std::mem::offset_of!(ShapeBody, own_is_accessor);

impl ShapeBody {
    /// An empty node of `prototype`'s lineage: a root when `dictionary` names
    /// the lineage's dictionary shape, or that dictionary shape itself.
    #[must_use]
    fn empty(
        id: ShapeId,
        prototype: ShapePrototype,
        state: ShapeState,
        dictionary: ShapeHandle,
        inline_capacity: usize,
        previous_layout_root: ShapeHandle,
    ) -> Self {
        assert!(inline_capacity <= super::MAX_INLINE_CAPACITY);
        let (prototype, prototype_value) = match prototype {
            ShapePrototype::Null => (super::JsObject::null(), crate::Value::undefined()),
            ShapePrototype::Object(object) => (object, crate::Value::undefined()),
            ShapePrototype::Value(value) => (super::JsObject::null(), value),
        };
        Self {
            id,
            field_type: AtomicU64::new(0),
            parent: ShapeHandle::null(),
            transition_key: ShapeKey::NULL,
            transition_atom: AtomId::NONE,
            property_count: 0,
            own_field: super::FieldLocation::for_slot(0, inline_capacity),
            own_flags: PropertyFlags::data_default(),
            own_is_accessor: false,
            inline_capacity: inline_capacity as u8,
            symbol_keys: false,

            previous_layout_root,
            state,
            prototype,
            prototype_value,
            dictionary,
            enum_cache: crate::Value::undefined(),
            keys: super::shape_keys::ShapeKeysHandle::null(),
            stable: AtomicU8::new(1),
            watched: AtomicU8::new(0),
            watchers: AtomicPtr::new(std::ptr::null_mut()),
        }
    }

    #[must_use]
    fn child(
        parent_handle: ShapeHandle,
        parent: &ShapeBody,
        key: ShapeKey,
        atom: AtomId,
        own_flags: PropertyFlags,
        own_is_accessor: bool,
        keys: super::shape_keys::ShapeKeysHandle,
    ) -> Self {
        debug_assert!(
            parent_handle.offset().is_multiple_of(8),
            "misaligned shape parent at child creation: parent={:?}",
            parent_handle
        );
        debug_assert!(
            key.is_null() || key.0.offset().is_multiple_of(8),
            "misaligned shape key at child creation: key={:?}",
            key
        );
        debug_assert_ne!(
            atom,
            AtomId::NONE,
            "a non-root shape node names the key it adds",
        );
        debug_assert!(
            !parent.state.is_dictionary(),
            "a dictionary shape has no children"
        );
        Self {
            id: next_shape_id(),
            field_type: AtomicU64::new(0),
            parent: parent_handle,
            transition_key: key,
            transition_atom: atom,
            property_count: parent.property_count + 1,
            own_field: super::FieldLocation::for_slot(
                parent.property_count,
                usize::from(parent.inline_capacity),
            ),
            own_flags,
            own_is_accessor,
            inline_capacity: parent.inline_capacity,
            symbol_keys: parent.symbol_keys || key.as_symbol().is_some(),
            previous_layout_root: ShapeHandle::null(),
            state: parent.state,
            prototype: parent.prototype,
            prototype_value: parent.prototype_value,
            dictionary: parent.dictionary,
            enum_cache: crate::Value::undefined(),
            keys,
            stable: AtomicU8::new(1),
            watched: AtomicU8::new(0),
            watchers: AtomicPtr::new(std::ptr::null_mut()),
        }
    }

    /// VM-local identity used by IC guards.
    #[must_use]
    pub(crate) const fn id(&self) -> ShapeId {
        self.id
    }

    /// Parent shape, or `Gc::null()` for root.
    #[must_use]
    pub(crate) const fn parent(&self) -> ShapeHandle {
        self.parent
    }

    /// Property key added by this transition, or [`ShapeKey::NULL`] for root.
    #[must_use]
    pub(crate) const fn transition_key(&self) -> ShapeKey {
        self.transition_key
    }

    /// Isolate-global atom added by this transition, [`AtomId::NONE`] for root.
    #[must_use]
    pub(crate) const fn transition_atom(&self) -> AtomId {
        self.transition_atom
    }

    /// Number of string-keyed own slots represented by this shape.
    #[must_use]
    pub(crate) const fn property_count(&self) -> u32 {
        self.property_count
    }

    /// Slot offset assigned by this transition. Meaningful only for non-root.
    #[must_use]
    pub(crate) const fn own_offset(&self) -> u32 {
        self.own_field.logical_slot(self.inline_capacity as usize)
    }

    /// Verify the immutable logical field numbering without selecting an
    /// object's physical storage. Parent shapes are pinned while this node
    /// keeps them alive.
    #[cfg(debug_assertions)]
    fn debug_verify_field_locations(&self) {
        if self.is_root() {
            assert_eq!(self.property_count, 0);
            assert_eq!(
                self.own_field.logical_slot(self.inline_capacity as usize),
                0
            );
        } else {
            let parent = body_of(self.parent);
            assert_eq!(self.inline_capacity, parent.inline_capacity);
            assert_eq!(self.state, parent.state);
            assert_eq!(
                self.own_field.logical_slot(self.inline_capacity as usize),
                parent.property_count
            );
            assert_eq!(self.property_count, parent.property_count + 1);
            assert!(!self.is_dictionary());
        }
    }

    /// Attribute bits of the slot added by this transition.
    #[must_use]
    pub(crate) const fn own_flags(&self) -> PropertyFlags {
        self.own_flags
    }

    /// `true` when the slot added by this transition is an accessor.
    #[must_use]
    pub(crate) const fn own_is_accessor(&self) -> bool {
        self.own_is_accessor
    }

    /// `true` for a root or a dictionary shape: a node that adds no key.
    #[must_use]
    pub(crate) const fn is_root(&self) -> bool {
        self.parent.is_null()
    }

    /// `true` for a dictionary shape.
    #[must_use]
    pub(crate) const fn is_dictionary(&self) -> bool {
        self.state.is_dictionary()
    }

    /// Immutable semantic and allocation-preparation facts.
    #[must_use]
    pub(crate) const fn state(&self) -> ShapeState {
        self.state
    }

    /// The `[[Prototype]]` of every object with this shape.
    #[must_use]
    pub(crate) fn prototype(&self) -> ShapePrototype {
        if !self.prototype.is_null() {
            ShapePrototype::Object(self.prototype)
        } else if self.prototype_value.is_undefined() {
            ShapePrototype::Null
        } else {
            ShapePrototype::Value(self.prototype_value)
        }
    }

    /// Report the function id a non-ordinary prototype value carries.
    pub(crate) fn visit_function_ids(&self, visitor: &mut dyn FnMut(u32)) {
        crate::code_liveness::visit_value(&self.prototype_value, visitor);
    }

    /// The lineage's dictionary shape, given this node's own handle.
    #[must_use]
    pub(crate) fn dictionary(&self, own: ShapeHandle) -> ShapeHandle {
        if self.is_dictionary() {
            own
        } else {
            self.dictionary
        }
    }
}

impl otter_gc::SafeTraceable for ShapeBody {
    const IMAGE_TRACE_ONCE: bool = true;
    const TYPE_TAG: u8 = SHAPE_BODY_TYPE_TAG;

    #[inline]
    fn trace_slots_safe(&mut self, visitor: &mut BodyTracer<'_>) {
        use crate::pelt::PeltField as _;
        if !self.parent.is_null() {
            visitor.handle(&mut self.parent);
        }
        if !self.transition_key.is_null() {
            self.transition_key.trace(visitor);
        }
        if !self.prototype.is_null() {
            visitor.handle(&mut self.prototype);
        }
        self.prototype_value.pelt_trace(visitor);
        if !self.previous_layout_root.is_null() {
            visitor.handle(&mut self.previous_layout_root);
        }
        if !self.dictionary.is_null() {
            visitor.handle(&mut self.dictionary);
        }
        self.enum_cache.pelt_trace(visitor);
        if !self.keys.is_null() {
            visitor.handle(&mut self.keys);
        }
    }
}

/// Allocate `prototype`'s empty root shape and its dictionary shape, and
/// return the root.
///
/// Shapes are allocated directly in non-moving old space: the JIT bakes a
/// shape's handle offset into emitted guards and publications, so the offset
/// must stay stable while anything names the shape (compiled code keeps the
/// shapes it bakes alive). Old-space placement guarantees that without a
/// separate stability mechanism. A young prototype is remembered from both.
pub(crate) fn alloc_root_shape_body_with_roots(
    heap: &mut GcHeap,
    prototype: ShapePrototype,
    inline_capacity: usize,
    previous_layout_root: ShapeHandle,
    state: ShapeState,
    external_visit: &mut RootSlotVisitor<'_>,
) -> Result<ShapeHandle, otter_gc::OutOfMemory> {
    assert!(
        !state.is_dictionary(),
        "root allocation receives normal state"
    );
    let state = state.with_lookup(
        LookupFact::NonOrdinaryPrototype,
        matches!(prototype, ShapePrototype::Value(_)),
    );
    // A pending body is traced across its own allocation.
    let root = heap.alloc_old_with_roots(
        ShapeBody::empty(
            next_shape_id(),
            prototype,
            state,
            ShapeHandle::null(),
            inline_capacity,
            previous_layout_root,
        ),
        external_visit,
    )?;
    // The root holds the collector-rewritten prototype; shapes never move.
    let prototype = heap.read_payload(root, ShapeBody::prototype);
    remember_prototype(heap, root, prototype);
    let dictionary = heap.alloc_old_with_roots(
        ShapeBody::empty(
            next_shape_id(),
            prototype,
            state.with_dictionary(true),
            root,
            inline_capacity,
            ShapeHandle::null(),
        ),
        external_visit,
    )?;
    let prototype = heap.read_payload(dictionary, ShapeBody::prototype);
    remember_prototype(heap, dictionary, prototype);
    // Completes the pair before either shape is published.
    heap.with_payload(root, |body| body.dictionary = dictionary);
    heap.record_write(root, &dictionary);
    Ok(root)
}

/// Allocate a dictionary shape for `root`'s lineage at `inline_capacity`,
/// with the root's current state. Slack tracking gives a finished lineage a
/// fresh one: dictionary objects store values in their in-object slots, so
/// objects already in dictionary mode keep the wider shape their cells match.
pub(crate) fn alloc_dictionary_shape_body_with_roots(
    heap: &mut GcHeap,
    root: ShapeHandle,
    inline_capacity: usize,
    external_visit: &mut RootSlotVisitor<'_>,
) -> Result<ShapeHandle, otter_gc::OutOfMemory> {
    let (prototype, prototype_value, state) = heap.read_payload(root, |body| {
        (body.prototype, body.prototype_value, body.state)
    });
    let prototype = if !prototype.is_null() {
        ShapePrototype::Object(prototype)
    } else if prototype_value.is_undefined() {
        ShapePrototype::Null
    } else {
        ShapePrototype::Value(prototype_value)
    };
    // Old-space shapes never move: the visit only keeps the root alive.
    let mut rooted = root;
    let mut visit = |visitor: &mut dyn FnMut(*mut RawGc)| {
        visitor(std::ptr::from_mut(&mut rooted).cast::<RawGc>());
        external_visit(visitor);
    };
    let dictionary = heap.alloc_old_with_roots(
        ShapeBody::empty(
            next_shape_id(),
            prototype,
            state.with_dictionary(true),
            root,
            inline_capacity,
            ShapeHandle::null(),
        ),
        &mut visit,
    )?;
    let prototype = heap.read_payload(dictionary, ShapeBody::prototype);
    remember_prototype(heap, dictionary, prototype);
    Ok(dictionary)
}

/// Complete in-object slack tracking on one node of a provisional lineage:
/// its in-object capacity shrinks to `inline_capacity`, which every node of
/// the lineage's tree fits unless the capacity stays as it was, it becomes
/// ordinary, and its lineage's
/// dictionary shape becomes `dictionary`. No existing field moves; later
/// transitions place fields against the new capacity, and objects allocated
/// before keep their wider cells.
pub(crate) fn finish_slack_tracking(
    heap: &mut GcHeap,
    shape: ShapeHandle,
    inline_capacity: usize,
    dictionary: ShapeHandle,
) {
    heap.with_payload(shape, |body| {
        debug_assert!(body.state.is_provisional() && !body.is_dictionary());
        // A node whose keys already spill past the lineage's capacity keeps
        // that capacity; only a lineage every node fits shrinks.
        debug_assert!(
            body.property_count as usize <= inline_capacity
                || inline_capacity == usize::from(body.inline_capacity)
        );
        debug_assert!(inline_capacity <= usize::from(body.inline_capacity));
        body.inline_capacity = inline_capacity as u8;
        if body.parent.is_null() {
            body.own_field = super::FieldLocation::for_slot(0, inline_capacity);
        }
        body.state = body.state.with_provisional(false);
        body.dictionary = dictionary;
    });
    heap.record_write(shape, &dictionary);
}

/// One heap root slot owns the complete null-prototype layout cache chain.
const NULL_ROOT_SLOT: usize = 0;

/// Head of the cached null-prototype capacity/state root chain.
/// Allocation readers use [`null_root`] instead: the latest cached semantic
/// variant need not describe an ordinary newly allocated object.
#[must_use]
pub(crate) fn null_root_head(heap: &GcHeap) -> ShapeHandle {
    // SAFETY: only set_null_root fills this slot, and only with a shape.
    unsafe { heap.embedder_root(NULL_ROOT_SLOT).cast() }
}

/// Initial ordinary allocation root of the null-prototype lineage.
///
/// Every immutable cache prepend traces its previous root. The last node is
/// the initial ordinary geometry: default capacity in a runtime, or the exact
/// explicitly selected capacity in raw fixtures. Before bootstrap installs
/// that initial root, this reader returns null.
#[must_use]
pub(crate) fn null_root(heap: &GcHeap) -> ShapeHandle {
    let mut root = null_root_head(heap);
    while !root.is_null() {
        let body = body_of(root);
        let previous = body.previous_layout_root;
        if previous.is_null() {
            assert_eq!(
                body.state(),
                super::ShapeState::ORDINARY,
                "the initial null allocation root is ordinary"
            );
            return root;
        }
        root = previous;
    }
    root
}

/// Publish the cache head; the sole heap slot traces the complete root chain.
pub(crate) fn set_null_root(heap: &GcHeap, root: ShapeHandle) {
    heap.set_embedder_root(NULL_ROOT_SLOT, root.raw());
}

/// Inline capacity of this exact shape and its lineage.
#[must_use]
pub(crate) fn inline_capacity_of(shape: ShapeHandle) -> usize {
    body_of(shape).inline_capacity as usize
}

/// Immutable state of one live shape.
#[must_use]
pub(crate) fn state_of(shape: ShapeHandle) -> ShapeState {
    body_of(shape).state()
}

/// Parent of a live shape, retained by this node's strong GC edge.
pub(crate) fn parent_of(shape: ShapeHandle) -> ShapeHandle {
    body_of(shape).parent
}

pub(super) fn field_owner(shape: ShapeHandle, logical_slot: u32) -> Option<ShapeHandle> {
    if shape.is_null() {
        return None;
    }
    let first = body_of(shape);
    if first.is_dictionary() || logical_slot >= first.property_count {
        return None;
    }
    // A key table names each slot's owner: one read instead of a walk past
    // every later key.
    if !first.keys.is_null() {
        let (owner, is_accessor) = super::shape_keys::owner_of(first.keys, logical_slot);
        if !owner.is_null() {
            debug_assert_eq!(
                Some(owner),
                walk_field_owner(shape, logical_slot).map(|(owner, _)| owner),
                "a key table names the slot's defining shape"
            );
            return (!is_accessor).then_some(owner);
        }
    }
    walk_field_owner(shape, logical_slot)
        .and_then(|(owner, is_accessor)| (!is_accessor).then_some(owner))
}

/// The ancestor of `shape` whose transition added `logical_slot`, and
/// whether that slot is an accessor, found by walking the chain.
fn walk_field_owner(mut shape: ShapeHandle, logical_slot: u32) -> Option<(ShapeHandle, bool)> {
    loop {
        let body = body_of(shape);
        if body.own_offset() == logical_slot {
            return Some((shape, body.own_is_accessor));
        }
        shape = body.parent;
        if shape.is_null() {
            return None;
        }
    }
}

/// Actual storage location of any ordinary slot, including accessor words.
pub(crate) fn field_location(
    shape: ShapeHandle,
    logical_slot: u32,
) -> Option<super::FieldLocation> {
    if shape.is_null() || is_dictionary_of(shape) || logical_slot >= property_count_of(shape) {
        return None;
    }
    Some(super::FieldLocation::for_slot(
        logical_slot,
        inline_capacity_of(shape),
    ))
}

/// Current summary of the data field introduced by this shape.
pub(super) fn field_type_snapshot(shape: ShapeHandle) -> u64 {
    let body = body_of(shape);
    debug_assert!(!body.is_root() && !body.own_is_accessor && !body.is_dictionary());
    body.field_type.load(Ordering::Relaxed)
}

/// Publish a widening through the defining field's existing watch owner.
pub(super) fn set_field_type_snapshot(shape: ShapeHandle, value: u64) {
    let body = body_of(shape);
    debug_assert!(!body.is_root() && !body.own_is_accessor && !body.is_dictionary());
    body.field_type.store(value, Ordering::Relaxed);
    if body.watched.load(Ordering::Relaxed) & ShapeFact::FieldType as u8 != 0 {
        crate::code_dependencies::fire(shape, ShapeFact::FieldType);
    }
}

/// An object is leaving `shape` for another: `shape` is stable no more.
pub(crate) fn note_left(shape: ShapeHandle) {
    if !shape.is_null() {
        // Only the mutator clears the byte, so a plain load decides whether
        // this is the shape's first departure.
        let body = body_of(shape);
        if body.stable.load(Ordering::Relaxed) != 0 {
            body.stable.store(0, Ordering::Relaxed);
            if body.watched.load(Ordering::Relaxed) & ShapeFact::Stable as u8 != 0 {
                crate::code_dependencies::fire(shape, ShapeFact::Stable);
            }
        }
    }
}

/// Only the mutator changes subscriptions. Extending a list needs just the
/// incoming fact's bit, even when thousands of generations share a shape.
pub(crate) fn add_watcher(shape: ShapeHandle, fact: ShapeFact, list: *const ShapeWatchers) {
    let body = body_of(shape);
    body.watchers.store(list.cast_mut(), Ordering::Relaxed);
    let bits = body.watched.load(Ordering::Relaxed);
    body.watched.store(bits | fact as u8, Ordering::Relaxed);
}

/// Publish `shape`'s subscriptions: their kinds and their list.
pub(crate) fn set_watchers(shape: ShapeHandle, bits: u8, list: *const ShapeWatchers) {
    let body = body_of(shape);
    body.watchers.store(list.cast_mut(), Ordering::Relaxed);
    body.watched.store(bits, Ordering::Relaxed);
}

/// The kinds `shape`'s remaining subscriptions name, after a fire.
pub(crate) fn set_watch_bits(shape: ShapeHandle, bits: u8) {
    body_of(shape).watched.store(bits, Ordering::Relaxed);
}

/// `shape`'s subscription list, or null.
pub(crate) fn watchers(shape: ShapeHandle) -> *const ShapeWatchers {
    body_of(shape).watchers.load(Ordering::Relaxed)
}

/// Whether `shape`'s defining field summary still has the low byte a
/// generation captured.
pub(crate) fn field_type_low_byte_is(shape: ShapeHandle, expected: u8) -> bool {
    !shape.is_null() && body_of(shape).field_type.load(Ordering::Relaxed) as u8 == expected
}

/// Whether no object has ever left `shape`.
pub(crate) fn is_stable(shape: ShapeHandle) -> bool {
    !shape.is_null() && body_of(shape).stable.load(Ordering::Relaxed) != 0
}

/// Find the exact prototype/capacity/state root in an immutable root chain.
#[must_use]
pub(crate) fn root_for_layout(
    mut root: ShapeHandle,
    capacity: usize,
    state: ShapeState,
) -> Option<ShapeHandle> {
    while !root.is_null() {
        let body = body_of(root);
        if body.inline_capacity as usize == capacity && body.state == state {
            return Some(root);
        }
        root = body.previous_layout_root;
    }
    None
}

/// Whether `shape` keys any slot by a symbol.
#[must_use]
pub(crate) fn has_symbol_keys(shape: ShapeHandle) -> bool {
    body_of(shape).symbol_keys
}

/// The root of a live, non-null `shape`'s lineage.
#[must_use]
pub(crate) fn lineage_root_of(heap: &GcHeap, shape: ShapeHandle) -> ShapeHandle {
    let body = body_of(shape);
    if body.is_dictionary() {
        return body.dictionary;
    }
    let mut current = shape;
    loop {
        let parent = heap.read_payload(current, ShapeBody::parent);
        if parent.is_null() {
            return current;
        }
        current = parent;
    }
}

/// Record the old-to-young edge from a new old-space shape to its prototype.
fn remember_prototype(heap: &mut GcHeap, shape: ShapeHandle, prototype: ShapePrototype) {
    let value = match prototype {
        ShapePrototype::Null => return,
        ShapePrototype::Object(object) => crate::Value::object(object),
        ShapePrototype::Value(value) => value,
    };
    heap.record_write(shape, &value);
}

/// Allocate a child shape for adding `key` to `parent`.
///
/// Old-space pinned for the same reason as [`alloc_root_shape_body_with_roots`];
/// it shares its parent's prototype, whose edge the parent already records.
pub(crate) fn alloc_child_shape_body_with_roots(
    heap: &mut GcHeap,
    parent: ShapeHandle,
    key: ShapeKey,
    atom: AtomId,
    own_flags: PropertyFlags,
    own_is_accessor: bool,
    external_visit: &mut RootSlotVisitor<'_>,
) -> Result<ShapeHandle, otter_gc::OutOfMemory> {
    let mut key = key;
    let keys = child_keys(
        heap,
        parent,
        &mut key,
        atom,
        own_flags,
        own_is_accessor,
        external_visit,
    )?;
    let body = heap.read_payload(parent, |parent_body| {
        ShapeBody::child(
            parent,
            parent_body,
            key,
            atom,
            own_flags,
            own_is_accessor,
            keys,
        )
    });
    let child = heap.alloc_old_with_roots(body, external_visit)?;
    let key = heap.read_payload(child, ShapeBody::transition_key);
    heap.write_barrier(child, key.0);
    // The table's last entry is the slot this child adds.
    let keys = heap.read_payload(child, |body| body.keys);
    if !keys.is_null() {
        super::shape_keys::set_last_owner(heap, keys, child);
    }
    // The pending body was collector-rewritten during allocation. A local
    // prototype copied beforehand would still carry the pre-move handle.
    let prototype = heap.read_payload(child, ShapeBody::prototype);
    remember_prototype(heap, child, prototype);
    Ok(child)
}

/// The key table a child of `parent` adding `key` names (see
/// [`super::shape_keys::keys_for_child`]). `key` is rewritten in place when
/// a new table's allocation collects. The prefix is read only when the
/// child cannot append to its parent's shared directory.
fn child_keys(
    heap: &mut GcHeap,
    parent: ShapeHandle,
    key: &mut ShapeKey,
    atom: AtomId,
    flags: PropertyFlags,
    is_accessor: bool,
    external_visit: &mut RootSlotVisitor<'_>,
) -> Result<super::shape_keys::ShapeKeysHandle, otter_gc::OutOfMemory> {
    use super::shape_keys::{KeyEntry, SHAPE_KEYS_MIN, ShapeKeysHandle, keys_for_child};
    let (parent_keys, parent_count) =
        heap.read_payload(parent, |body| (body.keys, body.property_count));
    if parent_count + 1 < SHAPE_KEYS_MIN {
        return Ok(ShapeKeysHandle::null());
    }
    let mut entry = KeyEntry {
        key: *key,
        atom,
        flags,
        is_accessor,
        owner: ShapeHandle::null(),
    };
    let keys = keys_for_child(
        heap,
        parent,
        parent_keys,
        parent_count,
        first_key_prefix,
        &mut entry,
        external_visit,
    )?;
    *key = entry.key;
    Ok(keys)
}

/// At the first table allocation the chain has exactly this many keys.
/// Read it after any collection, before the new table is published.
fn first_key_prefix(
    mut shape: ShapeHandle,
) -> [super::shape_keys::KeyEntry; super::shape_keys::SHAPE_KEYS_MIN as usize - 1] {
    let mut entries = std::array::from_fn(|_| {
        otter_gc::heap::read_payload(shape, |body| {
            debug_assert!(!body.is_root());
            let owner = shape;
            shape = body.parent;
            super::shape_keys::KeyEntry {
                key: body.transition_key,
                atom: body.transition_atom,
                flags: body.own_flags,
                is_accessor: body.own_is_accessor,
                owner,
            }
        })
    });
    entries.reverse();
    entries
}

/// Walk `shape`'s parent chain and return the slot for `key`.
#[must_use]
#[cfg(test)]
pub(crate) fn shape_offset_of_key(
    heap: &GcHeap,
    mut shape: ShapeHandle,
    key: JsStringHandle,
) -> Option<u32> {
    let key = ShapeKey::string(key);
    while !shape.is_null() {
        debug_assert_eq!(
            unsafe { (*shape.as_header_ptr()).type_tag() },
            SHAPE_BODY_TYPE_TAG,
            "shape handle does not point at ShapeBody: shape={:?} swept={}",
            shape,
            unsafe { (*shape.as_header_ptr()).is_swept() }
        );
        debug_assert_eq!(
            unsafe { (*shape.as_header_ptr()).size_bytes() },
            (std::mem::size_of::<otter_gc::GcHeader>() + std::mem::size_of::<ShapeBody>()) as u32,
            "shape handle points at wrong-sized cell: shape={:?} swept={}",
            shape,
            unsafe { (*shape.as_header_ptr()).is_swept() }
        );
        let (parent, transition_key, own_offset) = heap.read_payload(shape, |body| {
            (body.parent(), body.transition_key(), body.own_offset())
        });
        if transition_key == key {
            return Some(own_offset);
        }
        shape = parent;
    }
    None
}

/// Walk `shape`'s parent chain and return the slot for an interned atom.
///
/// This is the lookup the whole named-property path runs: one `u32` compare
/// per link, no heap string touched, no per-link `eq_str`. The root's
/// [`AtomId::NONE`] matches no interned name, so the walk needs no root test.
#[must_use]
pub(crate) fn shape_offset_of_atom(
    heap: &impl crate::heap_read::HeapRead,
    mut shape: ShapeHandle,
    atom: AtomId,
) -> Option<u32> {
    if atom == AtomId::NONE {
        return None;
    }
    if let Some((keys, count)) = keys_of(shape) {
        return heap.read_payload(keys, |table| table.slot_of_atom(atom, count));
    }
    while !shape.is_null() {
        let (parent, transition_atom, own_offset) = heap.read_payload(shape, |body| {
            (body.parent(), body.transition_atom(), body.own_offset())
        });
        if transition_atom == atom {
            return Some(own_offset);
        }
        shape = parent;
    }
    None
}

/// Return the number of string-keyed slots represented by `shape`.
#[must_use]
pub(crate) fn shape_property_count(
    heap: &impl crate::heap_read::HeapRead,
    shape: ShapeHandle,
) -> u32 {
    heap.read_payload(shape, ShapeBody::property_count)
}

/// The id of a live, non-null `shape`, read without the heap.
#[inline]
#[must_use]
pub(crate) fn id_of(shape: ShapeHandle) -> ShapeId {
    debug_assert!(!shape.is_null());
    // SAFETY: a non-null shape handle decompresses to a live ShapeBody cell;
    // its payload follows the header.
    unsafe {
        (*(shape
            .as_header_ptr()
            .cast::<u8>()
            .add(otter_gc::header::HEADER_SIZE)
            .cast::<ShapeBody>()))
        .id
    }
}

/// Check a resident shape while the mutator owns its stable handles.
#[cfg(debug_assertions)]
pub(crate) fn debug_verify_field_locations(shape: ShapeHandle) {
    body_of(shape).debug_verify_field_locations();
}

/// The live, non-null `shape`'s body, read without the heap.
fn body_of<'a>(shape: ShapeHandle) -> &'a ShapeBody {
    debug_assert!(!shape.is_null());
    // SAFETY: a non-null shape handle decompresses to a live ShapeBody cell
    // in non-moving old space; its immutable payload follows the header.
    unsafe {
        &*(shape
            .as_header_ptr()
            .cast::<u8>()
            .add(otter_gc::header::HEADER_SIZE)
            .cast::<ShapeBody>())
    }
}

/// The `[[Prototype]]` a live, non-null `shape` fixes, read without the heap.
#[must_use]
pub(crate) fn prototype_of(shape: ShapeHandle) -> ShapePrototype {
    body_of(shape).prototype()
}

/// `true` when a live, non-null `shape` is a dictionary shape.
#[must_use]
pub(crate) fn is_dictionary_of(shape: ShapeHandle) -> bool {
    body_of(shape).is_dictionary()
}

/// The dictionary shape of a live, non-null `shape`'s lineage.
#[must_use]
pub(crate) fn dictionary_of(shape: ShapeHandle) -> ShapeHandle {
    body_of(shape).dictionary(shape)
}

/// The property count of a live, non-null `shape`, read without the heap.
///
/// An object's slot count is its shape's, and the collector's trace of the
/// object reads it here. Shapes live in non-moving old space and are
/// immutable, so the read is valid at any point where the object's shape
/// handle is.
#[inline]
#[must_use]
pub(crate) fn property_count_of(shape: ShapeHandle) -> u32 {
    debug_assert!(!shape.is_null());
    // SAFETY: a non-null shape handle decompresses to a live ShapeBody cell;
    // its payload follows the header.
    unsafe {
        (*(shape
            .as_header_ptr()
            .cast::<u8>()
            .add(otter_gc::header::HEADER_SIZE)
            .cast::<ShapeBody>()))
        .property_count
    }
}

/// Validate the immutable ordinary append geometry accepted by generated stores.
/// The storage location of the property a non-root `shape` appended.
#[must_use]
pub(crate) fn own_field_of(shape: ShapeHandle) -> super::FieldLocation {
    body_of(shape).own_field
}

pub(crate) fn append_geometry_matches(
    parent: ShapeHandle,
    target: ShapeHandle,
    field: super::FieldLocation,
) -> bool {
    if parent.is_null() || target.is_null() {
        return false;
    }
    let source = body_of(parent);
    let child = body_of(target);
    source.state == ShapeState::ORDINARY
        && child.state == ShapeState::ORDINARY
        && child.parent == parent
        && child.inline_capacity == source.inline_capacity
        && child.property_count == source.property_count + 1
        && child.own_field == field
        && !child.own_is_accessor
        && child.own_flags == PropertyFlags::data_default()
}

/// Return the transition key installed at `offset`, if the shape contains one.
#[must_use]
pub(crate) fn shape_key_at_offset(
    heap: &GcHeap,
    mut shape: ShapeHandle,
    offset: u32,
) -> Option<ShapeKey> {
    if let Some((keys, count)) = keys_of(shape) {
        return (offset < count).then(|| heap.read_payload(keys, |table| table.entry(offset).key));
    }
    while !shape.is_null() {
        let (parent, transition_key, own_offset, is_root) = heap.read_payload(shape, |body| {
            (
                body.parent(),
                body.transition_key(),
                body.own_offset(),
                body.is_root(),
            )
        });
        if !is_root && own_offset == offset {
            return Some(transition_key);
        }
        shape = parent;
    }
    None
}

/// Walk `shape`'s parent chain and return the attributes of the slot at
/// `offset`: its `(flags, is_accessor)` pair. `None` when no transition in
/// the chain owns that offset (e.g. the root, or an out-of-range offset).
///
/// Mirror of [`shape_key_at_offset`] for the per-slot attribute payload. Reads
/// are O(chain depth); hot paths should prefer a flattened cache once the shape
/// becomes the authoritative attribute source.
#[must_use]
pub(crate) fn shape_slot_attrs(
    heap: &impl crate::heap_read::HeapRead,
    mut shape: ShapeHandle,
    offset: u32,
) -> Option<(PropertyFlags, bool)> {
    if let Some((keys, count)) = keys_of(shape) {
        return (offset < count).then(|| {
            heap.read_payload(keys, |table| {
                let entry = table.entry(offset);
                (entry.flags, entry.is_accessor)
            })
        });
    }
    while !shape.is_null() {
        let (parent, own_offset, own_flags, own_is_accessor, is_root) =
            heap.read_payload(shape, |body| {
                (
                    body.parent(),
                    body.own_offset(),
                    body.own_flags(),
                    body.own_is_accessor(),
                    body.is_root(),
                )
            });
        if !is_root && own_offset == offset {
            return Some((own_flags, own_is_accessor));
        }
        shape = parent;
    }
    None
}

/// The slot a shape gives `atom`, with that slot's attributes: what
/// [`shape_offset_of_atom`] then [`shape_slot_attrs`] answer, in one walk of
/// the chain.
#[must_use]
pub(crate) fn shape_slot_of_atom(
    heap: &impl crate::heap_read::HeapRead,
    mut shape: ShapeHandle,
    atom: AtomId,
) -> Option<ShapeSlot> {
    debug_assert_ne!(atom, AtomId::NONE, "the root atom names no property");
    if let Some((keys, count)) = keys_of(shape) {
        return heap.read_payload(keys, |table| {
            let (offset, flags, is_accessor) = table.lookup_atom(atom, count)?;
            Some(ShapeSlot {
                offset,
                flags,
                is_accessor,
            })
        });
    }
    while !shape.is_null() {
        let (parent, slot) = heap.read_payload(shape, |body| {
            let slot = (body.transition_atom == atom).then(|| ShapeSlot {
                offset: body.own_offset(),
                flags: body.own_flags,
                is_accessor: body.own_is_accessor,
            });
            (body.parent, slot)
        });
        if slot.is_some() {
            return slot;
        }
        shape = parent;
    }
    None
}

/// The key a transition adds: a string or a symbol cell. Both are
/// identity-traced through the same slot; readers that need a spelling ask
/// for the string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(transparent)]
pub(crate) struct ShapeKey(pub(super) otter_gc::Gc<()>);

impl ShapeKey {
    pub(super) fn trace(&mut self, visitor: &mut BodyTracer<'_>) {
        visitor.handle(&mut self.0);
    }

    /// The root's key.
    pub(crate) const NULL: Self = Self(otter_gc::Gc::null());

    /// A string key.
    #[must_use]
    pub(crate) fn string(key: JsStringHandle) -> Self {
        Self(key.erase())
    }

    /// A symbol key.
    #[must_use]
    pub(crate) fn symbol(key: crate::symbol::SymbolHandle) -> Self {
        Self(key.erase())
    }

    /// Whether this is the root's key.
    #[must_use]
    pub(crate) const fn is_null(self) -> bool {
        self.0.is_null()
    }

    /// The key cell, for barriers.
    #[must_use]
    pub(crate) const fn raw(self) -> RawGc {
        self.0.raw()
    }

    /// The key as a string, when it is one.
    #[must_use]
    pub(crate) fn as_string(self) -> Option<JsStringHandle> {
        self.raw()
            .checked_cast::<crate::string::gc_body::JsStringBody>()
    }

    /// The key as a symbol, when it is one.
    #[must_use]
    pub(crate) fn as_symbol(self) -> Option<crate::symbol::SymbolHandle> {
        self.raw().checked_cast::<crate::symbol::SymbolBody>()
    }
}

/// One keyed slot of a shape: its offset and attributes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ShapeSlot {
    pub(crate) offset: u32,
    pub(crate) flags: PropertyFlags,
    pub(crate) is_accessor: bool,
}

/// Return transition keys in ordinary insertion order with their slot offsets.
#[must_use]
pub(crate) fn shape_keys_ordered(heap: &GcHeap, mut shape: ShapeHandle) -> Vec<(ShapeKey, u32)> {
    let mut reversed = Vec::new();
    while !shape.is_null() {
        let (parent, transition_key, own_offset, is_root) = heap.read_payload(shape, |body| {
            (
                body.parent(),
                body.transition_key(),
                body.own_offset(),
                body.is_root(),
            )
        });
        if !is_root {
            reversed.push((transition_key, own_offset));
        }
        shape = parent;
    }
    reversed.reverse();
    reversed
}

/// Visit string atoms and their flat field indices in insertion order.
pub(super) fn visit_string_atoms(
    heap: &GcHeap,
    mut shape: ShapeHandle,
    mut visit: impl FnMut(AtomId, u32),
) {
    if let Some((keys, count)) = keys_of(shape) {
        return heap.read_payload(keys, |table| {
            for slot in 0..count {
                let atom = table.entry(slot).atom;
                if atom.is_string() {
                    visit(atom, slot);
                }
            }
        });
    }
    let mut reversed = smallvec::SmallVec::<[(AtomId, u32); 8]>::new();
    while !shape.is_null() {
        let body = body_of(shape);
        if body.transition_atom.is_string() {
            reversed.push((body.transition_atom, body.own_offset()));
        }
        shape = body.parent;
    }
    for (atom, slot) in reversed.into_iter().rev() {
        visit(atom, slot);
    }
}

/// Collect existing string atoms in slot order without visiting key payloads.
pub(super) fn string_atoms_ordered(heap: &GcHeap, shape: ShapeHandle) -> Vec<AtomId> {
    let mut atoms = Vec::with_capacity(shape_property_count(heap, shape) as usize);
    visit_string_atoms(heap, shape, |atom, _| atoms.push(atom));
    atoms
}

/// A live, non-null `shape`'s key table and key count, or `None` when its
/// lookups walk the chain.
fn keys_of(shape: ShapeHandle) -> Option<(super::shape_keys::ShapeKeysHandle, u32)> {
    if shape.is_null() {
        return None;
    }
    let body = body_of(shape);
    (!body.keys.is_null()).then_some((body.keys, body.property_count))
}

/// A live, non-null `shape`'s cached `for-in` keys, or `undefined`.
#[must_use]
pub(crate) fn enum_cache_of(shape: ShapeHandle) -> crate::Value {
    body_of(shape).enum_cache
}

/// Fill a live `shape`'s `for-in` key cache, once.
pub(crate) fn set_enum_cache(heap: &mut GcHeap, shape: ShapeHandle, keys: crate::Value) {
    heap.with_payload(shape, |body| {
        debug_assert!(
            body.enum_cache.is_undefined(),
            "an enum cache is filled once"
        );
        body.enum_cache = keys;
    });
    heap.record_write(shape, &keys);
}

/// The enumerable string keys of `shape`'s objects in own-key order: array
/// indices ascending, then the other keys in insertion order. Reads the
/// shape's own key strings in place; nothing is allocated on the heap.
pub(crate) fn shape_enumerable_keys(heap: &GcHeap, mut shape: ShapeHandle) -> Vec<JsStringHandle> {
    let mut reversed = Vec::new();
    while !shape.is_null() {
        let body = body_of(shape);
        if let Some(key) = body.transition_key.as_string()
            && body.own_flags.enumerable()
        {
            reversed.push(key);
        }
        shape = body.parent;
    }
    let mut indices = Vec::new();
    let mut names = Vec::with_capacity(reversed.len());
    for key in reversed.into_iter().rev() {
        let index = crate::string::gc_body::with_latin1(
            heap,
            key,
            super::key_order::array_index_property_bytes,
        )
        .unwrap_or_else(|| {
            let units = crate::string::to_utf16_vec(heap, key);
            let bytes: Option<Vec<u8>> =
                units.iter().map(|&unit| u8::try_from(unit).ok()).collect();
            bytes.and_then(|bytes| super::key_order::array_index_property_bytes(&bytes))
        });
        match index {
            Some(index) => indices.push((index, key)),
            None => names.push(key),
        }
    }
    indices.sort_by_key(|&(index, _)| index);
    indices
        .into_iter()
        .map(|(_, key)| key)
        .chain(names)
        .collect()
}

#[cfg(test)]
mod tests {
    #![forbid(unsafe_code)]

    use super::*;
    use crate::string::{alloc_flat_string_body_with_roots, to_utf16_vec};

    fn alloc_key(heap: &mut GcHeap, key: &str) -> JsStringHandle {
        let mut roots = |_visitor: &mut dyn FnMut(*mut RawGc)| {};
        let units: Vec<u16> = key.encode_utf16().collect();
        alloc_flat_string_body_with_roots(heap, &units, &mut roots).expect("key")
    }

    #[test]
    fn root_shape_has_no_parent_or_key() {
        let mut heap = GcHeap::new().expect("heap");
        let mut roots = |_visitor: &mut dyn FnMut(*mut RawGc)| {};
        let root = alloc_root_shape_body_with_roots(
            &mut heap,
            ShapePrototype::Null,
            crate::object::DEFAULT_INLINE_CAPACITY,
            ShapeHandle::null(),
            ShapeState::ORDINARY,
            &mut roots,
        )
        .expect("root");

        heap.read_payload(root, |body| {
            assert!(body.is_root());
            assert!(body.parent().is_null());
            assert!(body.transition_key().is_null());
            assert_eq!(body.property_count(), 0);
        });
    }

    #[test]
    fn first_and_grown_tables_read_keys_after_cap_collection() {
        use super::super::shape_keys::SHAPE_KEYS_MIN;
        use otter_gc::test_support::OpaqueVector;

        const CAP: u64 = 32 * 1024;
        let mut heap = GcHeap::with_max_heap_bytes(CAP).unwrap();
        let scope = otter_gc::HandleScope::new(heap.handle_stack());
        let mut parent = scope.local(
            alloc_root_shape_body_with_roots(
                &mut heap,
                ShapePrototype::Null,
                crate::object::DEFAULT_INLINE_CAPACITY,
                ShapeHandle::null(),
                ShapeState::ORDINARY,
                &mut |_| {},
            )
            .unwrap(),
        );
        let last = (2 * SHAPE_KEYS_MIN).next_power_of_two() + 1;
        for count in 1..=last {
            let grows = count == SHAPE_KEYS_MIN || count == last;
            if grows {
                // Leave less than a table's footprint. The dead vector pays
                // for the retry, and only the allocator roots the added key.
                let bytes = CAP - heap.tracked_bytes() - 128;
                OpaqueVector::allocate_old(&mut heap, bytes as usize / 4).unwrap();
            }
            let key = alloc_key(&mut heap, &format!("key{count}"));
            let before = heap.collection_counters().0;
            let child = alloc_child_shape_body_with_roots(
                &mut heap,
                parent.get(),
                ShapeKey::string(key),
                AtomId::from_global(count),
                PropertyFlags::data_default(),
                false,
                &mut |_| {},
            )
            .unwrap();
            parent = scope.local(child);
            if grows {
                assert!(heap.collection_counters().0 > before);
                for slot in 0..count {
                    let actual = shape_key_at_offset(&heap, child, slot)
                        .unwrap()
                        .as_string()
                        .unwrap();
                    assert_eq!(
                        to_utf16_vec(&heap, actual),
                        format!("key{}", slot + 1)
                            .encode_utf16()
                            .collect::<Vec<_>>()
                    );
                }
            }
        }
    }

    #[test]
    fn child_shapes_keep_gc_string_keys_in_order() {
        let mut heap = GcHeap::new().expect("heap");
        let mut roots = |_visitor: &mut dyn FnMut(*mut RawGc)| {};
        let scope = otter_gc::HandleScope::new(heap.handle_stack());
        let root = scope.local(
            alloc_root_shape_body_with_roots(
                &mut heap,
                ShapePrototype::Null,
                crate::object::DEFAULT_INLINE_CAPACITY,
                ShapeHandle::null(),
                ShapeState::ORDINARY,
                &mut roots,
            )
            .expect("root"),
        );
        let x = scope.local(alloc_key(&mut heap, "x"));
        let y = scope.local(alloc_key(&mut heap, "y"));

        let flags = PropertyFlags::data_default();
        let atom_x = AtomId::from_global(1);
        let atom_y = AtomId::from_global(2);
        let sx = scope.local(
            alloc_child_shape_body_with_roots(
                &mut heap,
                root.get(),
                ShapeKey::string(x.get()),
                atom_x,
                flags,
                false,
                &mut roots,
            )
            .expect("sx"),
        );
        let sxy = alloc_child_shape_body_with_roots(
            &mut heap,
            sx.get(),
            ShapeKey::string(y.get()),
            atom_y,
            flags,
            false,
            &mut roots,
        )
        .expect("sxy");
        let sxy = scope.local(sxy);
        heap.collect_minor_with_roots(&mut roots)
            .expect("move string keys");
        let (sxy, x, y) = (sxy.get(), x.get(), y.get());

        assert_eq!(shape_offset_of_key(&heap, sxy, x), Some(0));
        assert_eq!(shape_offset_of_key(&heap, sxy, y), Some(1));
        assert_eq!(shape_offset_of_atom(&heap, sxy, atom_x), Some(0));
        assert_eq!(shape_offset_of_atom(&heap, sxy, atom_y), Some(1));
        assert_eq!(
            shape_offset_of_atom(&heap, sxy, AtomId::from_global(3)),
            None
        );

        let keys = shape_keys_ordered(&heap, sxy);
        assert_eq!(keys.len(), 2);
        assert_eq!(
            to_utf16_vec(&heap, keys[0].0.as_string().unwrap()),
            vec![b'x' as u16]
        );
        assert_eq!(
            to_utf16_vec(&heap, keys[1].0.as_string().unwrap()),
            vec![b'y' as u16]
        );
        assert_eq!(keys[0].1, 0);
        assert_eq!(keys[1].1, 1);
    }
}
