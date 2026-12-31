//! Per-site named-property inline caches: a feedback slot and handlers.
//!
//! Each `LoadProperty`, `StoreProperty` and the method lookup of
//! `CallMethodValue` owns one [`PropertyIcSlot`] in its CodeBlock's feedback
//! vector. The slot is mutable data that the VM and generated code both read:
//! the receiver's shape selects an [`IcEntry`] whose handler says how to finish
//! the access. Misses update the slot through the IC state machine;
//! generated code never changes when the feedback does.
//!
//! # Contents
//! - An inline overwrite checks the shape and stores under the same write pin.
//! - [`NamedStore`] commits resident fields and defers only growth or dictionary conversion.
//! - [`OwnFieldStore`] resolves a writable field for the first write and both caches.
//! - [`PropertyIcSlot`] — the native slot: an own-field shape and byte
//!   displacement for the Template fast path, the site state and key, and
//!   one resident entry. Only a site that learns a second shape allocates
//!   the rest of its [`PROFILED_PROPERTY_PIC_CAPACITY`] entries.
//! - [`IcHandler`] / [`IcHandlerKind`] — what to do once a shape matched:
//!   own field, prototype field, nonexistent, own-field store, transition,
//!   a dictionary-mode receiver's key-table read, or a typed view's
//!   intrinsic `length`.
//! - Element sites retain the canonical key independently of receiver shape overflow.
//! - [`PropertyIcSlot::keyed_guard`] publishes one key proof for native and local calls.
//! - [`PropertySite`] carries a function id and logical PC across a native miss.
//! - [`tables`] owns both address-stable native arrays.
//! - [`proofs`] retains chain proofs for native positions and compiler snapshots.
//! - [`activity`] owns inspection counters independently of training and cache proofs.
//! - Megamorphic load caches carry an exact shape and own slot. Store caches
//!   carry pointers into the fixed action table and revalidate its live key.
//!
//! # Invariants
//! - Linked named-site ids are fixed before publication. Element sites have
//!   no linked id, including those later bound to a string key.
//!   The linked id distinguishes named miss coordinates from a dynamic index.
//! - Entries name shapes by compressed handle, weakly. The full collector's
//!   weak pass removes every entry whose receiver shape, field owner, holder root or
//!   transition target died before those cells can be reused, so a handle
//!   compare is an exact layout proof for fast ordinary shapes. A dictionary
//!   shape is shared by every dictionary-mode object of one prototype and
//!   state, so it proves only that mode: its one handler kind finds the key in
//!   the receiver's own table and misses on an absent key or an accessor.
//!   Opaque objects never match an entry.
//! - One checked [`PropertyStorageProjection`] occupies the low two bits of
//!   an 8-aligned storage shape key. Empty keys are rejected before decoding;
//!   the reserved projection and unaligned or null shapes cannot be installed.
//!   Receiver handlers operate on the source object. Lookup-start handlers
//!   operate on a function bag or a proved clean exotic prototype. Array-expando
//!   handlers reload the array's live own storage and admit only own data loads
//!   and overwrites: its null prototype never proves absence, inheritance or an
//!   append on the original array. The projection never replaces the JS receiver.
//! - A matched receiver shape fixes the object's lookup state, own keys,
//!   attributes, prototype and storage banks. Own-field loads consume the
//!   cached bank and index under the shape check's resident borrow. Prototype-field and
//!   nonexistent handlers additionally require their chain proof; a
//!   transition requires its proof (or a `null` prototype, which the receiver
//!   shape fixes). An invalid proof only misses.
//! - Store handlers are never installed for prototype-role receivers: their
//!   mutations must reach the invalidation boundary.
//! - Shaped store owner words name the defining ancestor of the live logical
//!   slot. Zero skips observation only for an absorbing Top summary. An append
//!   with a null target has zero owner and flat field zero for VM dictionary
//!   replay; generated probes reject that target before any effect.
//! - Every data slot accepts any valid Value word. Reads preserve its encoded
//!   representation; stores observe its incoming physical category.
//! - An exact receiver-shape match authorizes an existing field store without
//!   a safepoint. Appends commit in reserved storage or publish before growth.
//!   Only a bound key can reach a probe, including at computed sites.
//! - Publishing the first handler also marks the site reached. Pruning the
//!   last handler cannot erase that fact. Uncached attempts publish before
//!   observable work. Cached hits need only record their inspection event.
//! - One VM thread writes a slot; generated code reads it on that thread.
//!   A compiler's bank observation only limits the emitted fast path. The
//!   site's live shape and displacement prove every access.
//! - A side allocation is admitted on the source account and published once.
//!   The two native table addresses are non-owning. Rust uses typed owners.
//!   It remains address-stable until the CodeBlock and its readers die.
//! - Megamorphic is terminal; its receivers use the isolate's shared action
//!   table, which every resolution already records.
//! - Only the site owns chain proofs. Native entries publish non-owning
//!   validity flag addresses. A compiler snapshot takes its own strong references.
//!
//! # See also
//! - [`crate::cache_ir`] — the resolutions handlers cache.
//! - [`crate::property_cache`] — the shared `(shape, atom)` table.
//! - `otter_jit` Template property sites — the generated readers.

use std::sync::Arc;
use std::sync::atomic::{AtomicPtr, AtomicU8, AtomicU16, AtomicU32, AtomicU64, Ordering};

use otter_resource::{ResourceAccount, ResourceClass, ResourceLease};

use crate::Value;
use crate::heap_read::CurrentPayload as _;
use crate::object::prototype_validity::PrototypeValidity;
use crate::object::{self, FieldLocation, JsObject, ShapeHandle, StorePropertyTransitionKind};
use crate::property_atom::{AtomId, AtomizedPropertyKey};
use crate::tier_policy::PROFILED_PROPERTY_PIC_CAPACITY;

mod activity;
mod proofs;
mod tables;
use activity::Activity;
pub use activity::PropertyIcStats;

/// Property opcode family for shared IC lifecycle accounting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PropertyIcKind {
    /// `LoadProperty` site, or the method lookup of `CallMethodValue`.
    Load,
    /// `StoreProperty` site.
    Store,
}

/// What a matched entry does: the load and store handler kinds for Otter's
/// ordinary objects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum IcHandlerKind {
    /// Unused entry.
    Empty = 0,
    /// Load the receiver's own data field.
    OwnField = 1,
    /// Load a data field of the holder `prototype(aux)`, authorized by the
    /// entry's chain proof.
    PrototypeField = 2,
    /// The key is absent from the receiver and its chain: `undefined`.
    NonExistent = 3,
    /// Store into the receiver's existing writable own data field.
    StoreField = 4,
    /// Append the field and publish the target shape `aux`.
    StoreTransition = 5,
    /// Call the getter of the accessor the holder `prototype(aux)` owns,
    /// authorized by the entry's chain proof.
    PrototypeAccessor = 6,
    /// Call the getter of the receiver's own accessor slot, which its shape
    /// guarantees holds an accessor.
    OwnAccessor = 7,
    /// Read the own property the site's atom names from a dictionary-mode
    /// receiver's key table. The shared dictionary shape names the
    /// receiver's mode and prototype, not its keys: the handler finds the
    /// slot by atom, answers own data (and, in the VM, an own getter), and
    /// misses on an absent key.
    DictionaryField = 8,
    /// A typed view's `length`: the intrinsic `%TypedArray.prototype%`
    /// getter the holder `prototype(aux)` owns, authorized by the entry's
    /// chain proof from the view's lookup start. Generated code reads the
    /// view's count; the VM calls the getter.
    TypedArrayLength = 9,
    /// [`Self::DictionaryField`], and a key the receiver's table lacks is
    /// absent along the chain the entry's proof covers (or the shape's
    /// `null` prototype fixes): `undefined`.
    DictionaryNonExistent = 10,
    /// [`Self::DictionaryField`], and a key the receiver's table lacks is
    /// the data field `field` of the holder `prototype(aux)`, authorized by
    /// the entry's chain proof.
    DictionaryPrototypeField = 11,
    /// [`Self::DictionaryField`], and a key the receiver's table lacks is
    /// the accessor in slot `slot` of the holder `prototype(aux)`, authorized
    /// by the entry's chain proof: its getter.
    DictionaryPrototypeAccessor = 12,
}

impl IcHandlerKind {
    const fn from_raw(raw: u8) -> Self {
        match raw {
            1 => Self::OwnField,
            2 => Self::PrototypeField,
            3 => Self::NonExistent,
            4 => Self::StoreField,
            5 => Self::StoreTransition,
            6 => Self::PrototypeAccessor,
            7 => Self::OwnAccessor,
            8 => Self::DictionaryField,
            9 => Self::TypedArrayLength,
            10 => Self::DictionaryNonExistent,
            11 => Self::DictionaryPrototypeField,
            12 => Self::DictionaryPrototypeAccessor,
            _ => Self::Empty,
        }
    }

    const fn is_store(self) -> bool {
        matches!(self, Self::StoreField | Self::StoreTransition)
    }

    /// Whether the handler first looks the site's atom up in a
    /// dictionary-mode receiver's own key table.
    pub(crate) const fn reads_receiver_table(self) -> bool {
        matches!(
            self,
            Self::DictionaryField
                | Self::DictionaryNonExistent
                | Self::DictionaryPrototypeField
                | Self::DictionaryPrototypeAccessor
        )
    }
}

/// The prototype guard of a [`IcHandlerKind::StoreTransition`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum TransitionGuard {
    /// The receiver shape fixes a `null` prototype.
    OwnAdd = 0,
    /// No link of the proved chain owns the key.
    ChainMissing = 1,
    /// The direct prototype owns writable data of the key.
    PrototypeWritable = 2,
}

/// The empty shape word. Shape handles are 8-aligned non-zero cage offsets,
/// so this never equals a receiver's shape and the inline compare needs no
/// separate emptiness test.
pub const EMPTY_SHAPE: u32 = u32::MAX;

/// Storage selected before a property handler runs. The source receiver remains
/// unchanged; projected objects own only the storage operation.
#[repr(u8)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PropertyStorageProjection {
    /// The source receiver owns the shape and storage operation.
    #[default]
    Receiver = 0,
    /// A separately proved lookup-start object owns the operation.
    LookupStart = 1,
    /// The array's live expando owns an existing non-index data slot.
    ArrayExpando = 2,
    /// A typed array's proven lookup start (its body's `lookup_start`) owns
    /// the operation: an own data slot of that prototype or one it inherits.
    TypedArrayStart = 3,
}

impl PropertyStorageProjection {
    /// Bits reserved in an aligned shape key for its storage projection.
    pub const KEY_MASK: u32 = 3;

    /// Encode one nonzero aligned shape with this projection.
    pub fn encode_key(self, shape: u32) -> u32 {
        debug_assert!(shape != 0 && shape.is_multiple_of(8));
        shape | self as u32
    }

    /// Decode the current key format, rejecting emptiness and reserved codes.
    pub fn decode_key(key: u32) -> Option<(Self, u32)> {
        if key == EMPTY_SHAPE {
            return None;
        }
        let projection = match key & Self::KEY_MASK {
            0 => Self::Receiver,
            1 => Self::LookupStart,
            2 => Self::ArrayExpando,
            _ => Self::TypedArrayStart,
        };
        let shape = key & !Self::KEY_MASK;
        (shape != 0 && shape.is_multiple_of(8)).then_some((projection, shape))
    }
}

const STATE_COUNT_MASK: u32 = 0xff;
const STATE_ATTEMPTED: u32 = 1 << 8;
const STATE_MEGAMORPHIC: u32 = 1 << 9;
/// A canonical element key was published, independently of shape count.
const STATE_KEYED_BOUND: u32 = 1 << 13;
const STATE_LENGTH_NON_ARRAY: u32 = 1 << 10;
const STATE_LENGTH_NON_TYPED_ARRAY: u32 = 1 << 11;
const STATE_LENGTH_NON_STRING: u32 = 1 << 12;
const STATE_NUMBER_RECEIVER: u32 = 1 << 14;
const STATE_SITE_CACHE_REFUSED: u32 = 1 << 15;
/// A reached site alone carries no evidence about the receiver of a length read.
const STATE_LENGTH_OBSERVED: u32 = 1 << 16;
/// At least two distinct atoms reached this site. Shape-only hits are forbidden.
const STATE_MULTIPLE_KEYS: u32 = 1 << 17;
/// A string spelling reached a stable atom, possibly also through an integer.
const STATE_STRING_KEY: u32 = 1 << 18;
/// The access family is set before the site escapes its builder.
const STATE_STORE: u32 = 1 << 19;

impl PropertyIcKind {
    const fn initial_state(self) -> u32 {
        match self {
            Self::Load => 0,
            Self::Store => STATE_STORE,
        }
    }
}

/// Local handlers prove receiver shape only. Shared probes also prove the key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct KeyObservation {
    pub local: bool,
    pub changed: bool,
}

/// One `(receiver shape, handler)` pair, read by generated code.
#[derive(Debug)]
#[repr(C)]
pub struct IcEntry {
    shape: AtomicU32,
    field: AtomicU32,
    kind: AtomicU8,
    transition: AtomicU8,
    slot: AtomicU16,
    aux: AtomicU32,
    owner: AtomicU32,
    atom: AtomicU32,
    validity: AtomicU64,
}

/// Only these words of a live entry carry weak shape references.
enum EntryShape {
    Receiver,
    Auxiliary,
    FieldOwner,
}

impl IcEntry {
    const fn new() -> Self {
        Self {
            shape: AtomicU32::new(EMPTY_SHAPE),
            field: AtomicU32::new(0),
            kind: AtomicU8::new(IcHandlerKind::Empty as u8),
            transition: AtomicU8::new(0),
            slot: AtomicU16::new(0),
            aux: AtomicU32::new(0),
            owner: AtomicU32::new(0),
            atom: AtomicU32::new(0),
            validity: AtomicU64::new(0),
        }
    }

    fn shape(&self) -> u32 {
        self.shape.load(Ordering::Relaxed)
    }

    fn kind(&self) -> IcHandlerKind {
        IcHandlerKind::from_raw(self.kind.load(Ordering::Relaxed))
    }

    fn field(&self) -> FieldLocation {
        FieldLocation::from_cache_key(self.field.load(Ordering::Relaxed))
    }

    fn slot(&self) -> u16 {
        self.slot.load(Ordering::Relaxed)
    }

    /// Captured transition name or dictionary lookup key.
    fn cached_atom(&self) -> AtomId {
        AtomId::from_global(self.atom.load(Ordering::Relaxed))
    }

    fn live_shape(&self, role: EntryShape) -> ShapeHandle {
        let offset = match role {
            EntryShape::Receiver => {
                PropertyStorageProjection::decode_key(self.shape())
                    .expect("live property entry has a valid shape projection")
                    .1
            }
            EntryShape::Auxiliary => self.aux.load(Ordering::Relaxed),
            EntryShape::FieldOwner => self.owner.load(Ordering::Relaxed),
        };
        // SAFETY: write publishes only typed shape handles or zero here.
        // The receiver projection is stripped above. The weak pass removes
        // the whole entry before any of these shapes can be reclaimed.
        unsafe { ShapeHandle::from_offset(offset) }
    }

    fn aux(&self) -> ShapeHandle {
        self.live_shape(EntryShape::Auxiliary)
    }

    #[cfg(debug_assertions)]
    fn verify_store(&self, obj: JsObject, heap: &otter_gc::GcHeap) {
        let field = self.field();
        let owner = self.live_shape(EntryShape::FieldOwner);
        let shape = object::shape(obj, heap);
        let slot = u32::from(self.slot());
        debug_assert_eq!(self.shape_handle(), shape);
        debug_assert_eq!(field, object::field_location(shape, slot));
        let defining = object::field_type::owner(heap, shape, slot).expect("live data slot");
        if owner.is_null() {
            debug_assert_eq!(
                object::field_type::snapshot(defining),
                object::field_type::TOP
            );
        } else {
            debug_assert_eq!(owner, defining);
        }
    }

    #[inline]
    fn store_field(&self, obj: JsObject, heap: &mut otter_gc::GcHeap, value: Value) {
        #[cfg(debug_assertions)]
        self.verify_store(obj, heap);
        object::store_cached_field(
            obj,
            heap,
            self.field(),
            self.live_shape(EntryShape::FieldOwner),
            value,
        );
    }

    fn validity_word(&self) -> u64 {
        self.validity.load(Ordering::Relaxed)
    }

    /// Whether the entry already holds exactly `handler` for its key: the
    /// same field, kind, transition guard, slot, auxiliary shape and proof.
    fn holds(&self, handler: &IcHandler) -> bool {
        let validity = handler
            .validity
            .as_ref()
            .map_or(0, |cell| cell.address() as u64);
        self.field.load(Ordering::Relaxed) == handler.field.cache_key()
            && self.kind() == handler.kind
            && self.transition.load(Ordering::Relaxed) == handler.transition as u8
            && self.slot() == handler.slot
            && self.aux.load(Ordering::Relaxed) == handler.aux.offset()
            && self.owner.load(Ordering::Relaxed) == handler.owner.offset()
            && self.atom.load(Ordering::Relaxed) == handler.atom
            && self.validity_word() == validity
    }

    /// Publish native operands and transfer the owner to the site's bank.
    #[must_use]
    fn write(&self, handler: IcHandler) -> Option<Arc<PrototypeValidity>> {
        let key = handler.key();
        self.validity.store(
            handler.validity.as_ref().map_or(0, |p| p.address() as u64),
            Ordering::Relaxed,
        );
        self.field
            .store(handler.field.cache_key(), Ordering::Relaxed);
        self.kind.store(handler.kind as u8, Ordering::Relaxed);
        self.transition
            .store(handler.transition as u8, Ordering::Relaxed);
        self.slot.store(handler.slot, Ordering::Relaxed);
        self.aux.store(handler.aux.offset(), Ordering::Relaxed);
        self.owner.store(handler.owner.offset(), Ordering::Relaxed);
        self.atom.store(handler.atom, Ordering::Relaxed);
        self.shape.store(key, Ordering::Relaxed);
        handler.validity
    }

    /// Copy the atomic fields. The compiler retains its proofs separately.
    fn copy(&self) -> Self {
        Self {
            shape: AtomicU32::new(self.shape.load(Ordering::Relaxed)),
            field: AtomicU32::new(self.field.load(Ordering::Relaxed)),
            kind: AtomicU8::new(self.kind.load(Ordering::Relaxed)),
            transition: AtomicU8::new(self.transition.load(Ordering::Relaxed)),
            slot: AtomicU16::new(self.slot.load(Ordering::Relaxed)),
            aux: AtomicU32::new(self.aux.load(Ordering::Relaxed)),
            owner: AtomicU32::new(self.owner.load(Ordering::Relaxed)),
            atom: AtomicU32::new(self.atom.load(Ordering::Relaxed)),
            validity: AtomicU64::new(self.validity.load(Ordering::Relaxed)),
        }
    }

    /// The aligned shape named by this validated live entry.
    fn shape_handle(&self) -> ShapeHandle {
        self.live_shape(EntryShape::Receiver)
    }

    fn projection(&self) -> PropertyStorageProjection {
        PropertyStorageProjection::decode_key(self.shape())
            .expect("live property entry has a valid storage projection")
            .0
    }

    /// Move native operands. The owner moves at the same position.
    fn take_from(&self, other: &Self) {
        debug_assert_eq!(self.validity_word(), 0);
        self.shape.store(other.shape(), Ordering::Relaxed);
        self.field
            .store(other.field.load(Ordering::Relaxed), Ordering::Relaxed);
        self.kind
            .store(other.kind.load(Ordering::Relaxed), Ordering::Relaxed);
        self.transition
            .store(other.transition.load(Ordering::Relaxed), Ordering::Relaxed);
        self.slot.store(other.slot(), Ordering::Relaxed);
        self.aux
            .store(other.aux.load(Ordering::Relaxed), Ordering::Relaxed);
        self.owner
            .store(other.owner.load(Ordering::Relaxed), Ordering::Relaxed);
        self.atom
            .store(other.atom.load(Ordering::Relaxed), Ordering::Relaxed);
        self.validity
            .store(other.validity_word(), Ordering::Relaxed);
        other.reset();
    }

    fn reset(&self) {
        self.validity.store(0, Ordering::Relaxed);
        self.shape.store(EMPTY_SHAPE, Ordering::Relaxed);
        self.field.store(0, Ordering::Relaxed);
        self.kind
            .store(IcHandlerKind::Empty as u8, Ordering::Relaxed);
        self.transition.store(0, Ordering::Relaxed);
        self.slot.store(0, Ordering::Relaxed);
        self.aux.store(0, Ordering::Relaxed);
        self.owner.store(0, Ordering::Relaxed);
        self.atom.store(0, Ordering::Relaxed);
    }

    fn transition_guard(&self) -> TransitionGuard {
        match self.transition.load(Ordering::Relaxed) {
            1 => TransitionGuard::ChainMissing,
            2 => TransitionGuard::PrototypeWritable,
            _ => TransitionGuard::OwnAdd,
        }
    }
}

/// Complete result of a property read, shared by cache probes, ordinary
/// lookup and bytecode dispatch. Only the consumer invokes a getter.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum LoadHit {
    /// The property's value.
    Value(Value),
    /// The getter of an accessor, for the caller to call with the
    /// original receiver.
    Getter(Value),
}

impl LoadHit {
    /// The value of a data or absent answer.
    #[must_use]
    pub(crate) fn value(self) -> Option<Value> {
        match self {
            Self::Value(value) => Some(value),
            Self::Getter(_) => None,
        }
    }
}

/// One non-collecting resolution for the first write and both caches.
/// Only immutable shape metadata survives the write. The storage bank is
/// resolved against the live object each time the program runs.
pub(crate) struct OwnFieldStore {
    hit: object::AtomOwnPropertyHit,
    field: FieldLocation,
    owner: ShapeHandle,
}

impl OwnFieldStore {
    pub(crate) fn resolve(
        obj: JsObject,
        heap: &otter_gc::GcHeap,
        key: AtomizedPropertyKey<'_>,
    ) -> Option<Self> {
        let lookup = object::lookup_own_atom(obj, heap, key);
        let (Some(hit), object::PropertyLookup::Data { flags, .. }) = (lookup.hit, lookup.lookup)
        else {
            return None;
        };
        if !flags.writable() {
            return None;
        }
        Self::from_writable_hit(obj, heap, hit)
    }

    /// The caller already checked writability in this non-collecting lookup.
    pub(crate) fn from_writable_hit(
        obj: JsObject,
        heap: &otter_gc::GcHeap,
        hit: object::AtomOwnPropertyHit,
    ) -> Option<Self> {
        let receiver_shape = object::keyed_shape(obj, heap);
        if !IcHandler::eligible_own_receiver(receiver_shape)
            || object::shape_body::state_of(receiver_shape).is_prototype()
        {
            return None;
        }
        if hit.shape != receiver_shape {
            return None;
        }
        let owner = object::field_type::observer_owner(heap, receiver_shape, u32::from(hit.slot))?;
        let field = object::field_location(receiver_shape, u32::from(hit.slot));
        Some(Self { hit, field, owner })
    }

    /// Refusal leaves the incoming value and receiver untouched.
    pub(crate) fn commit(
        obj: JsObject,
        heap: &mut otter_gc::GcHeap,
        key: AtomizedPropertyKey<'_>,
        value: Value,
    ) -> Option<Self> {
        let store = Self::resolve(obj, heap, key)?;
        store.write(obj, heap, value);
        Some(store)
    }

    pub(crate) fn write(&self, obj: JsObject, heap: &mut otter_gc::GcHeap, value: Value) {
        object::store_cached_field(obj, heap, self.field, self.owner, value);
    }

    pub(crate) fn shared_action(&self) -> (object::AtomOwnPropertyHit, ShapeHandle) {
        (self.hit, self.owner)
    }

    pub(crate) fn into_handler(self) -> IcHandler {
        IcHandler {
            receiver_shape: self.hit.shape,
            projection: PropertyStorageProjection::Receiver,
            kind: IcHandlerKind::StoreField,
            field: self.field,
            slot: self.hit.slot,
            aux: ShapeHandle::null(),
            owner: self.owner,
            atom: 0,
            validity: None,
            transition: TransitionGuard::OwnAdd,
        }
    }
}

/// A handler ready to install: what an [`IcEntry`] holds, owned by Rust.
#[derive(Debug, Clone)]
pub(crate) struct IcHandler {
    receiver_shape: ShapeHandle,
    projection: PropertyStorageProjection,
    kind: IcHandlerKind,
    field: FieldLocation,
    slot: u16,
    aux: ShapeHandle,
    owner: ShapeHandle,
    /// Captured transition or dictionary atom. Other handlers leave this zero.
    atom: u32,
    validity: Option<Arc<PrototypeValidity>>,
    transition: TransitionGuard,
}

impl IcHandler {
    fn eligible_receiver(shape: ShapeHandle) -> bool {
        if shape.is_null() {
            return false;
        }
        let state = object::shape_body::state_of(shape);
        !state.is_dictionary() && !state.is_opaque()
    }

    /// Whether an own named slot of a receiver with `shape` is read and
    /// written by its layout alone: a non-ordinary `[[Prototype]]` (a
    /// function value) decides only the keys the receiver lacks.
    fn eligible_own_receiver(shape: ShapeHandle) -> bool {
        use object::ShapeState;
        if shape.is_null() {
            return false;
        }
        let state = object::shape_body::state_of(shape);
        let facts = ShapeState::OPAQUE_LOOKUP_MASK & !ShapeState::OPAQUE_PROTOTYPE_MASK;
        !state.is_dictionary() && state.bits() & facts == 0
    }

    /// The load handler for a resolved own or inherited data slot of a
    /// receiver whose layout is `receiver_shape`.
    #[must_use]
    pub(crate) fn load_resolved(
        receiver_shape: ShapeHandle,
        resolved: &crate::cache_ir::ResolvedDataSlot,
    ) -> Option<Self> {
        if resolved.hit.shape.is_null() {
            return None;
        }
        let eligible = if resolved.hops == 0 {
            Self::eligible_own_receiver(receiver_shape)
        } else {
            Self::eligible_receiver(receiver_shape)
        };
        if !eligible {
            return None;
        }
        let field = object::field_location(resolved.hit.shape, u32::from(resolved.hit.slot));
        if resolved.hops == 0 {
            if resolved.hit.shape != receiver_shape {
                return None;
            }
            return Some(Self {
                receiver_shape,
                projection: PropertyStorageProjection::Receiver,
                kind: IcHandlerKind::OwnField,
                field,
                slot: resolved.hit.slot,
                aux: ShapeHandle::null(),
                owner: ShapeHandle::null(),
                atom: 0,
                validity: None,
                transition: TransitionGuard::OwnAdd,
            });
        }
        if resolved.holder_root.is_null() {
            return None;
        }
        Some(Self {
            receiver_shape,
            projection: PropertyStorageProjection::Receiver,
            kind: IcHandlerKind::PrototypeField,
            field,
            slot: resolved.hit.slot,
            aux: resolved.holder_root,
            owner: ShapeHandle::null(),
            atom: 0,
            validity: Some(resolved.validity.clone()?),
            transition: TransitionGuard::OwnAdd,
        })
    }

    /// The load handler for a getter a prototype of the receiver owns.
    #[must_use]
    pub(crate) fn load_inherited_accessor(
        receiver_shape: ShapeHandle,
        resolved: &crate::cache_ir::ResolvedAccessorSlot,
    ) -> Option<Self> {
        if !Self::eligible_receiver(receiver_shape)
            || resolved.hit.shape.is_null()
            || resolved.holder_root.is_null()
            || resolved.getter.is_none()
        {
            return None;
        }
        Some(Self {
            receiver_shape,
            projection: PropertyStorageProjection::Receiver,
            kind: IcHandlerKind::PrototypeAccessor,
            field: object::field_location(resolved.hit.shape, u32::from(resolved.hit.slot)),
            slot: resolved.hit.slot,
            aux: resolved.holder_root,
            owner: ShapeHandle::null(),
            atom: 0,
            validity: Some(resolved.validity.clone()),
            transition: TransitionGuard::OwnAdd,
        })
    }

    /// The handler for a typed view's `length` resolved through its lookup
    /// start to the intrinsic getter: [`Self::load_inherited_accessor`]
    /// whose hit generated code serves from the view's count.
    #[must_use]
    pub(crate) fn load_typed_array_length(
        start_shape: ShapeHandle,
        resolved: &crate::cache_ir::ResolvedAccessorSlot,
    ) -> Option<Self> {
        let mut handler = Self::load_inherited_accessor(start_shape, resolved)?;
        handler.kind = IcHandlerKind::TypedArrayLength;
        handler.projected(PropertyStorageProjection::TypedArrayStart)
    }

    /// The load handler for an accessor the receiver owns at `hit`, read
    /// from the slot on every hit.
    #[must_use]
    pub(crate) fn load_own_accessor(
        receiver_shape: ShapeHandle,
        hit: &crate::object::AtomOwnPropertyHit,
    ) -> Option<Self> {
        if !Self::eligible_receiver(receiver_shape) || hit.shape != receiver_shape {
            return None;
        }
        Some(Self {
            receiver_shape,
            projection: PropertyStorageProjection::Receiver,
            kind: IcHandlerKind::OwnAccessor,
            field: object::field_location(hit.shape, u32::from(hit.slot)),
            slot: hit.slot,
            aux: ShapeHandle::null(),
            owner: ShapeHandle::null(),
            atom: 0,
            validity: None,
            transition: TransitionGuard::OwnAdd,
        })
    }

    /// The load handler for a key the receiver and its chain lack.
    #[must_use]
    pub(crate) fn load_nonexistent(
        receiver_shape: ShapeHandle,
        validity: Option<Arc<PrototypeValidity>>,
    ) -> Option<Self> {
        Self::eligible_receiver(receiver_shape).then(|| Self {
            receiver_shape,
            projection: PropertyStorageProjection::Receiver,
            kind: IcHandlerKind::NonExistent,
            field: FieldLocation::from_cache_key(0),
            slot: 0,
            aux: ShapeHandle::null(),
            owner: ShapeHandle::null(),
            atom: 0,
            validity,
            transition: TransitionGuard::OwnAdd,
        })
    }

    /// The handler for the site's key on receivers with the dictionary shape
    /// `receiver_shape`: their own key table answers first, then `chain`,
    /// which the shape's prototype fixes for every receiver of the shape. An
    /// opaque lookup (mapped arguments) has none.
    #[must_use]
    pub(crate) fn load_dictionary(
        receiver_shape: ShapeHandle,
        atom: AtomId,
        chain: &crate::cache_ir::Lookup,
    ) -> Option<Self> {
        if receiver_shape.is_null() || atom == AtomId::NONE {
            return None;
        }
        let state = object::shape_body::state_of(receiver_shape);
        if !state.is_dictionary() || state.is_opaque() {
            return None;
        }
        let mut handler = Self {
            receiver_shape,
            projection: PropertyStorageProjection::Receiver,
            kind: IcHandlerKind::DictionaryField,
            field: FieldLocation::from_cache_key(0),
            slot: 0,
            aux: ShapeHandle::null(),
            owner: ShapeHandle::null(),
            atom: atom.raw(),
            validity: None,
            transition: TransitionGuard::OwnAdd,
        };
        match chain {
            crate::cache_ir::Lookup::Unknown
            | crate::cache_ir::Lookup::OwnAccessor { .. }
            | crate::cache_ir::Lookup::Uncached(_)
            | crate::cache_ir::Lookup::Resume { .. } => {}
            crate::cache_ir::Lookup::Absent(validity) => {
                handler.kind = IcHandlerKind::DictionaryNonExistent;
                handler.validity = validity.clone();
            }
            crate::cache_ir::Lookup::Data(resolved) => {
                if resolved.hit.shape.is_null() || resolved.holder_root.is_null() {
                    return Some(handler);
                }
                let Some(validity) = &resolved.validity else {
                    return Some(handler);
                };
                handler.kind = IcHandlerKind::DictionaryPrototypeField;
                handler.field =
                    object::field_location(resolved.hit.shape, u32::from(resolved.hit.slot));
                handler.slot = resolved.hit.slot;
                handler.aux = resolved.holder_root;
                handler.validity = Some(validity.clone());
            }
            crate::cache_ir::Lookup::Accessor(resolved) => {
                if resolved.hit.shape.is_null()
                    || resolved.holder_root.is_null()
                    || resolved.getter.is_none()
                {
                    return Some(handler);
                }
                handler.kind = IcHandlerKind::DictionaryPrototypeAccessor;
                handler.field =
                    object::field_location(resolved.hit.shape, u32::from(resolved.hit.slot));
                handler.slot = resolved.hit.slot;
                handler.aux = resolved.holder_root;
                handler.validity = Some(resolved.validity.clone());
            }
        }
        Some(handler)
    }

    /// Select the object's role without granting array-chain absence or append.
    #[must_use]
    pub(crate) fn projected(mut self, projection: PropertyStorageProjection) -> Option<Self> {
        if (projection == PropertyStorageProjection::LookupStart
            && self.kind == IcHandlerKind::StoreTransition)
            || (projection == PropertyStorageProjection::TypedArrayStart
                && matches!(
                    self.kind,
                    IcHandlerKind::StoreField | IcHandlerKind::StoreTransition
                ))
            || (projection == PropertyStorageProjection::ArrayExpando
                && !matches!(
                    self.kind,
                    IcHandlerKind::OwnField | IcHandlerKind::StoreField
                ))
        {
            return None;
        }
        self.projection = projection;
        Some(self)
    }

    fn key(&self) -> u32 {
        self.projection.encode_key(self.receiver_shape.offset())
    }

    /// The store handler for the receiver's existing writable own data slot.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn store_existing(
        obj: JsObject,
        heap: &otter_gc::GcHeap,
        key: AtomizedPropertyKey<'_>,
    ) -> Option<Self> {
        OwnFieldStore::resolve(obj, heap, key).map(OwnFieldStore::into_handler)
    }

    /// The store handler replaying a captured append from `from_shape`.
    #[must_use]
    pub(crate) fn store_transition(
        heap: &otter_gc::GcHeap,
        from_shape: ShapeHandle,
        transition: &object::StorePropertyTransition,
    ) -> Option<Self> {
        use object::shape_body::ShapePrototype;
        if from_shape.is_null()
            || !heap.read_payload(from_shape, |parent| {
                let state = parent.state();
                !state.is_dictionary()
                    && !state.is_opaque()
                    && !state.is_prototype()
                    && state.is_extensible()
                    && parent.id() == transition.from_shape_id
                    && parent.property_count() == u32::from(transition.slot)
                    && matches!(
                        (&transition.kind, parent.prototype()),
                        (StorePropertyTransitionKind::OwnAdd, ShapePrototype::Null)
                            | (
                                StorePropertyTransitionKind::PrototypeChainMissing { .. }
                                    | StorePropertyTransitionKind::PrototypeWritableData { .. },
                                ShapePrototype::Object(_)
                            )
                    )
            })
        {
            return None;
        }
        let to_shape = transition.target.shape();
        if !to_shape.is_null()
            && !heap.read_payload(to_shape, |child| {
                child.parent() == from_shape
                    && !child.own_is_accessor()
                    && child.transition_atom() == transition.atom_id
            })
        {
            return None;
        }
        let (owner, field) = if to_shape.is_null() {
            (ShapeHandle::null(), FieldLocation::from_cache_key(0))
        } else {
            (
                object::field_type::observer_owner(heap, to_shape, u32::from(transition.slot))?,
                object::field_location(to_shape, u32::from(transition.slot)),
            )
        };
        let (guard, validity) = match &transition.kind {
            StorePropertyTransitionKind::OwnAdd => (TransitionGuard::OwnAdd, None),
            StorePropertyTransitionKind::PrototypeChainMissing { validity } => {
                (TransitionGuard::ChainMissing, Some(validity.clone()))
            }
            StorePropertyTransitionKind::PrototypeWritableData { validity } => {
                (TransitionGuard::PrototypeWritable, Some(validity.clone()))
            }
        };
        Some(Self {
            receiver_shape: from_shape,
            projection: PropertyStorageProjection::Receiver,
            kind: IcHandlerKind::StoreTransition,
            field,
            slot: transition.slot,
            aux: to_shape,
            owner,
            atom: transition.atom_id.raw(),
            validity,
            transition: guard,
        })
    }
}

#[cfg(test)]
impl IcHandler {
    /// A load handler naming an arbitrary handle, for slot bookkeeping tests
    /// that never probe, compile or collect.
    pub(crate) fn fixture_load(shape_offset: u32) -> Self {
        Self {
            // SAFETY: the fixture handle is never dereferenced.
            receiver_shape: unsafe { ShapeHandle::from_offset(shape_offset) },
            projection: PropertyStorageProjection::Receiver,
            kind: IcHandlerKind::OwnField,
            field: FieldLocation::inline(0),
            slot: 0,
            aux: ShapeHandle::null(),
            owner: ShapeHandle::null(),
            atom: 0,
            validity: None,
            transition: TransitionGuard::OwnAdd,
        }
    }
}

/// Result of installing a handler into a slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InstallOutcome {
    /// The slot now serves the handler's receiver shape.
    Installed,
    /// The slot overflowed and is now megamorphic.
    BecameMegamorphic,
    /// The slot is megamorphic; nothing changed.
    Unchanged,
}

/// Byte offsets of the native slot, read by both backends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PropertyIcLayout {
    /// `u32` shape of the first own-field entry, or [`EMPTY_SHAPE`].
    pub inline_shape_byte: u32,
    /// Signed byte displacement, nonnegative for the receiver and
    /// complemented for the overflow slab.
    pub inline_displacement_byte: u32,
    /// `u32` defining store owner, or zero for an absorbing Top summary.
    pub inline_owner_byte: u32,
    /// `u32` state: entry count in the low byte, then flags.
    pub state_byte: u32,
    /// Bit set in `state` once the slot is megamorphic.
    pub megamorphic_bit: u32,
    /// Mask of the entry count in `state`.
    pub count_mask: u32,
    /// `u32` property atom.
    pub atom_byte: u32,
    /// Aligned packed PropertySite for a named load or store miss.
    pub site_byte: u32,
    /// The first handler embedded in the site.
    pub first_entry_byte: u32,
    /// Pointer to the following handlers while the entry count exceeds one.
    pub overflow_entries_byte: u32,
    /// Bytes per entry.
    pub entry_bytes: u32,
    /// Entry `u32` receiver shape.
    pub entry_shape_byte: u32,
    /// Entry `u32` field key.
    pub entry_field_byte: u32,
    /// Entry `u8` handler kind.
    pub entry_kind_byte: u32,
    /// Entry `u32` auxiliary shape.
    pub entry_aux_byte: u32,
    /// Entry `u32` defining store owner: zero for shaped Top or a VM-only
    /// dictionary append with a null auxiliary target.
    pub entry_owner_byte: u32,
    /// Entry `u32` atom a dictionary-mode receiver's table is searched for.
    pub entry_atom_byte: u32,
    /// Entry `u64` validity word address.
    pub entry_validity_byte: u32,
    /// Pointer to the site cache of a named megamorphic site, or null.
    pub site_cache_byte: u32,
    /// Power-of-two entry count of a site cache.
    pub site_cache_entries: u32,
    /// Bytes per load entry: a `u64` shape identity and a `u64` slot word.
    pub site_load_cache_entry_bytes: u32,
    /// Bytes per store entry: one address-stable action-table row pointer.
    pub site_store_cache_entry_bytes: u32,
}

/// Entries of a named megamorphic site's own direct-mapped cache.
pub const SITE_CACHE_ENTRIES: usize = 32;

/// One load entry selected using the immutable receiver shape identity.
/// Keyed loads also carry the atom in the high half of the slot word and
/// index entries by identity XOR atom.
#[derive(Debug)]
#[repr(C)]
struct SiteLoadCacheEntry {
    shape_id: AtomicU64,
    word: AtomicU64,
}

type SiteLoadCache = [SiteLoadCacheEntry; SITE_CACHE_ENTRIES];

/// A named store caches the address of its last matching shared table row
/// for each group of receiver shape IDs. The fixed table lives for the
/// isolate lifetime. Generated code rechecks the full key and consumes the
/// live action, so a rewritten or expired row cannot authorize a stale store.
type SiteStoreCache = [AtomicU64; SITE_CACHE_ENTRIES];

const OVERFLOW_ENTRIES: usize = PROFILED_PROPERTY_PIC_CAPACITY - 1;
type OverflowEntries = [IcEntry; OVERFLOW_ENTRIES];

/// An address-stable payload with its source lease. Native readers see
/// the entries directly and depend on no allocation header layout.
#[derive(Debug)]
struct CacheAllocation<T> {
    entries: T,
    _lease: Option<ResourceLease>,
}

impl<T> CacheAllocation<T> {
    fn allocate(
        entries: T,
        account: Option<&ResourceAccount>,
        owner_bytes: usize,
    ) -> Option<Box<Self>> {
        let lease = match account {
            Some(account) => {
                let bytes = (size_of::<Self>() + owner_bytes) as u64;
                Some(
                    account
                        .reserve_exact(ResourceClass::SourceModuleBytes, bytes)
                        .ok()?,
                )
            }
            None => None,
        };
        Some(Box::new(Self {
            entries,
            _lease: lease,
        }))
    }
}

/// Source identity passed by value on a named-property miss. All bit
/// patterns are valid carriers. The VM checks the source opcode and name
/// against the owning code block before executing the operation.
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PropertySite(u64);

impl PropertySite {
    /// Pack the owning function and its logical instruction index.
    pub const fn new(function_id: u32, instruction_pc: u32) -> Self {
        Self((function_id as u64) << 32 | instruction_pc as u64)
    }

    /// Original function and logical PC, including for an inlined operation.
    pub const fn coordinates(self) -> (u32, u32) {
        ((self.0 >> 32) as u32, self.0 as u32)
    }
}

/// One property site's native feedback and lazily allocated handlers.
#[derive(Debug)]
#[repr(C)]
pub struct PropertyIcSlot {
    inline_shape: AtomicU32,
    inline_displacement: AtomicU32,
    inline_owner: AtomicU32,
    state: AtomicU32,
    atom: AtomicU32,
    /// A linked name has a one-based id. Element sites have no name id.
    name_id: Option<std::num::NonZeroU32>,
    /// Named sites publish one PropertySite. Element sites use this word
    /// for a numeric spelling, or u32::MAX for a non-integer key.
    site_or_index: AtomicU64,
    first: IcEntry,
    /// Non-owning native projection, read only while count exceeds one.
    overflow: AtomicPtr<()>,
    activity: Activity,
    /// Odd while the mutator rewrites the entries; a compiler thread's copy
    /// is consistent only between two equal even readings.
    version: AtomicU32,
    tables: tables::Tables,
    proofs: proofs::Proofs,
    /// One site cache, with layout selected by the immutable access kind.
    site_cache: AtomicPtr<()>,
}

/// A named cache probe never allocates. A transition borrows only the
/// CodeBlock's stable cache entry, never the receiver or its field bank.
#[must_use]
pub(crate) enum NamedStore<'a> {
    Complete,
    Miss,
    Transition(PendingTransition<'a>),
}

/// Consumed in the same dispatch turn, after publishing the source PC and
/// before any other mutation, user code, or possible collection.
pub(crate) struct PendingTransition<'a> {
    slot: &'a PropertyIcSlot,
    index: usize,
}

impl NamedStore<'_> {
    /// Complete an already published operation. A miss still has its
    /// original operands. The transition reads its proof before growing.
    #[inline]
    pub(crate) fn finish(
        self,
        obj: JsObject,
        heap: &mut otter_gc::GcHeap,
        key: AtomizedPropertyKey<'_>,
        value: Value,
    ) -> Result<bool, otter_gc::OutOfMemory> {
        match self {
            Self::Complete => Ok(true),
            Self::Miss => Ok(false),
            Self::Transition(pending) => {
                let Some(append) = pending.slot.transition_at(pending.index) else {
                    return Ok(false);
                };
                let stored = append.commit(obj, heap, key, value)?.is_some();
                if stored {
                    pending.slot.record_hit();
                }
                Ok(stored)
            }
        }
    }
}

impl PropertyIcSlot {
    /// The layout generated code addresses.
    pub const LAYOUT: PropertyIcLayout = PropertyIcLayout {
        inline_shape_byte: std::mem::offset_of!(Self, inline_shape) as u32,
        inline_displacement_byte: std::mem::offset_of!(Self, inline_displacement) as u32,
        inline_owner_byte: std::mem::offset_of!(Self, inline_owner) as u32,

        state_byte: std::mem::offset_of!(Self, state) as u32,
        megamorphic_bit: STATE_MEGAMORPHIC,
        count_mask: STATE_COUNT_MASK,
        atom_byte: std::mem::offset_of!(Self, atom) as u32,
        site_byte: std::mem::offset_of!(Self, site_or_index) as u32,
        first_entry_byte: std::mem::offset_of!(Self, first) as u32,
        overflow_entries_byte: std::mem::offset_of!(Self, overflow) as u32,
        entry_bytes: std::mem::size_of::<IcEntry>() as u32,
        entry_shape_byte: std::mem::offset_of!(IcEntry, shape) as u32,
        entry_field_byte: std::mem::offset_of!(IcEntry, field) as u32,
        entry_kind_byte: std::mem::offset_of!(IcEntry, kind) as u32,
        entry_aux_byte: std::mem::offset_of!(IcEntry, aux) as u32,
        entry_owner_byte: std::mem::offset_of!(IcEntry, owner) as u32,
        entry_atom_byte: std::mem::offset_of!(IcEntry, atom) as u32,

        entry_validity_byte: std::mem::offset_of!(IcEntry, validity) as u32,
        site_cache_byte: std::mem::offset_of!(Self, site_cache) as u32,
        site_cache_entries: SITE_CACHE_ENTRIES as u32,
        site_load_cache_entry_bytes: std::mem::size_of::<SiteLoadCacheEntry>() as u32,
        site_store_cache_entry_bytes: std::mem::size_of::<AtomicU64>() as u32,
    };

    /// A cold slot with its final access kind and optional one-based linked id.
    #[must_use]
    pub(crate) const fn new(kind: PropertyIcKind, name_id: Option<std::num::NonZeroU32>) -> Self {
        Self {
            inline_shape: AtomicU32::new(EMPTY_SHAPE),
            inline_displacement: AtomicU32::new(0),
            inline_owner: AtomicU32::new(0),
            state: AtomicU32::new(kind.initial_state()),
            atom: AtomicU32::new(0),
            name_id,
            site_or_index: AtomicU64::new(if name_id.is_some() {
                0
            } else {
                u32::MAX as u64
            }),
            first: IcEntry::new(),
            overflow: AtomicPtr::new(std::ptr::null_mut()),
            activity: Activity::new(),
            version: AtomicU32::new(0),
            tables: tables::Tables::new(),
            proofs: proofs::Proofs::new(),
            site_cache: AtomicPtr::new(std::ptr::null_mut()),
        }
    }

    pub(crate) fn named_site(&self) -> Option<usize> {
        self.name_id.map(|id| (id.get() - 1) as usize)
    }

    /// Allocate a shared-table front cache after receiver or key overflow.
    pub(crate) fn allocate_site_cache(&self, account: Option<&ResourceAccount>) {
        if !self.site_cache.load(Ordering::Relaxed).is_null()
            || self.state() & STATE_SITE_CACHE_REFUSED != 0
        {
            return;
        }
        if !self
            .tables
            .add_cache(self.kind(), account, &self.site_cache)
        {
            self.state
                .store(self.state() | STATE_SITE_CACHE_REFUSED, Ordering::Relaxed);
        }
    }

    /// Additional heap bytes held beyond the resident site.
    #[cfg(test)]
    pub(crate) fn side_bytes(&self) -> u64 {
        (self.tables.side_bytes() + self.proofs.side_bytes()) as u64
    }

    /// Start rewriting the entries: the version turns odd.
    fn begin_write(&self) {
        let version = self.version.load(Ordering::Relaxed);
        self.version
            .store(version.wrapping_add(1), Ordering::Relaxed);
        std::sync::atomic::fence(Ordering::Release);
    }

    /// Finish rewriting the entries: the version turns even again.
    fn end_write(&self) {
        let version = self.version.load(Ordering::Relaxed);
        self.version
            .store(version.wrapping_add(1), Ordering::Release);
    }

    /// A busy compiler snapshot declines rather than waiting. The second
    /// version check covers both the operands and their independently owned
    /// proofs. A failed snapshot drops any acquired references normally.
    fn consistent_entries(&self) -> Option<proofs::Snapshot> {
        let before = self.version.load(Ordering::Acquire);
        if before & 1 != 0 {
            return None;
        }
        let count = self.entry_count().min(PROFILED_PROPERTY_PIC_CAPACITY);
        let mut copies = self
            .entries_through(count)?
            .map(|entry| (entry.copy(), None))
            .collect::<proofs::Snapshot>();
        self.proofs.snapshot(&mut copies)?;
        std::sync::atomic::fence(Ordering::Acquire);
        (self.version.load(Ordering::Relaxed) == before).then_some(copies)
    }

    /// Address generated code embeds for this site.
    #[must_use]
    pub(crate) fn address(&self) -> u64 {
        std::ptr::from_ref(self) as u64
    }

    /// Record the site identity the generated miss decodes. Idempotent: a
    /// site's function, pc and atom never change after linking.
    pub(crate) fn bind_site(&self, function_id: u32, instruction_pc: u32, atom: u32) {
        assert!(
            self.name_id.is_some(),
            "only named properties bind miss coordinates"
        );
        self.site_or_index.store(
            PropertySite::new(function_id, instruction_pc).0,
            Ordering::Relaxed,
        );
        self.atom.store(atom, Ordering::Relaxed);
    }

    /// Opcode family.
    #[must_use]
    pub(crate) fn kind(&self) -> PropertyIcKind {
        if self.state() & STATE_STORE != 0 {
            PropertyIcKind::Store
        } else {
            PropertyIcKind::Load
        }
    }

    fn state(&self) -> u32 {
        self.state.load(Ordering::Relaxed)
    }

    /// Number of live entries.
    #[must_use]
    pub(crate) fn entry_count(&self) -> usize {
        (self.state() & STATE_COUNT_MASK) as usize
    }

    /// Bind the first canonical key. A receiver overflow retires the local
    /// handlers but preserves that key. A different atom permanently rules
    /// out a shape-only probe, even when the old handler list was empty.
    pub(crate) fn bind_keyed_atom(
        &self,
        atom: AtomId,
        index: Option<u32>,
        account: Option<&ResourceAccount>,
    ) -> KeyObservation {
        let state = self.state();
        let shared = KeyObservation {
            local: false,
            changed: false,
        };
        if self.name_id.is_some() || state & STATE_MULTIPLE_KEYS != 0 {
            return shared;
        }
        let local = state & STATE_MEGAMORPHIC == 0;
        let text = if atom.is_string() && index.is_none() {
            STATE_STRING_KEY
        } else {
            0
        };
        if state & STATE_KEYED_BOUND == 0 {
            if atom == AtomId::NONE {
                return shared;
            }
            self.atom.store(atom.raw(), Ordering::Relaxed);
            self.site_or_index
                .store(u64::from(index.unwrap_or(u32::MAX)), Ordering::Relaxed);
            self.state
                .store(state | STATE_KEYED_BOUND | text, Ordering::Release);
            return KeyObservation {
                local,
                changed: true,
            };
        }
        if self.atom.load(Ordering::Relaxed) == atom.raw() {
            // Integer 12 and string "12" share handlers. Native code must
            // no longer assume the tagged integer alone covers the site.
            let changed = text != 0 && state & text == 0;
            if changed {
                self.state.store(state | text, Ordering::Release);
            }
            return KeyObservation { local, changed };
        }
        self.state
            .store(state | STATE_MULTIPLE_KEYS, Ordering::Release);
        if local {
            self.begin_write();
            self.finish_megamorphic(account, false);
        }
        KeyObservation {
            local: false,
            changed: true,
        }
    }

    /// The atom survives receiver overflow. An integer-only site guards
    /// the tagged index. Once text also names that slot the guard requires
    /// a published string atom, even for a numeric spelling.
    #[must_use]
    pub(crate) fn keyed_guard(&self) -> Option<(AtomId, crate::jit::JitKeyedName)> {
        use crate::jit::{JitKeyAtom, JitKeyedName};
        let state = self.state.load(Ordering::Acquire);
        if state & (STATE_KEYED_BOUND | STATE_MULTIPLE_KEYS) != STATE_KEYED_BOUND {
            return None;
        }
        let atom = AtomId::from_global(self.atom.load(Ordering::Relaxed));
        debug_assert!(self.name_id.is_none());
        let index = self.site_or_index.load(Ordering::Relaxed) as u32;
        let guard = if index != u32::MAX && state & STATE_STRING_KEY == 0 {
            JitKeyedName::Index {
                index: i32::try_from(index).ok()?,
            }
        } else if atom.is_string() {
            JitKeyedName::Cell(JitKeyAtom::String(atom.raw()))
        } else {
            JitKeyedName::Cell(JitKeyAtom::Symbol(atom.raw()))
        };
        Some((atom, guard))
    }

    /// Whether the site overflowed into the shared table.
    #[must_use]
    pub(crate) fn is_megamorphic(&self) -> bool {
        self.state() & STATE_MEGAMORPHIC != 0
    }

    /// Whether property dispatch has run at this site.
    #[must_use]
    pub(crate) fn attempted(&self) -> bool {
        self.state() & STATE_ATTEMPTED != 0
    }

    /// Whether a named read has observed a primitive Number receiver.
    pub(crate) fn read_number_receiver(&self) -> bool {
        self.state() & STATE_NUMBER_RECEIVER != 0
    }

    /// Only a classified length read can support a receiver specialization.
    pub(crate) fn length_observed(&self) -> bool {
        self.state() & STATE_LENGTH_OBSERVED != 0
    }

    /// Whether this `length` site has read something other than an Array.
    #[must_use]
    pub(crate) fn length_read_non_array(&self) -> bool {
        self.state() & STATE_LENGTH_NON_ARRAY != 0
    }

    /// Whether this `length` site has read something other than a typed
    /// array.
    #[must_use]
    pub(crate) fn length_read_non_typed_array(&self) -> bool {
        self.state() & STATE_LENGTH_NON_TYPED_ARRAY != 0
    }

    /// Whether this `length` site has read something other than a primitive
    /// string.
    #[must_use]
    pub(crate) fn length_read_non_string(&self) -> bool {
        self.state() & STATE_LENGTH_NON_STRING != 0
    }

    /// Classify the receiver once for feedback and any unshadowable length.
    /// Only a training dispatch publishes evidence. Plain reads never access
    /// the observation state, even for polymorphic length sites.
    #[inline]
    pub(crate) fn named_load<const TRAIN: bool>(
        &self,
        receiver: Value,
        length: bool,
        heap: &otter_gc::GcHeap,
    ) -> (bool, Option<Value>) {
        let mut observed = STATE_ATTEMPTED;
        if length {
            observed |= STATE_LENGTH_OBSERVED;
        }
        if receiver.is_number() {
            observed |= STATE_NUMBER_RECEIVER;
        }
        let value = if !length {
            None
        } else if let Some(array) = receiver.as_array() {
            observed |= STATE_LENGTH_NON_TYPED_ARRAY | STATE_LENGTH_NON_STRING;
            Some(Value::number_u32(crate::array::len(array, heap) as u32))
        } else if let Some(string) = receiver.as_string(heap) {
            observed |= STATE_LENGTH_NON_ARRAY | STATE_LENGTH_NON_TYPED_ARRAY;
            Some(Value::number_u32(string.len()))
        } else {
            observed |= STATE_LENGTH_NON_ARRAY | STATE_LENGTH_NON_STRING;
            if !receiver.is_typed_array() {
                observed |= STATE_LENGTH_NON_TYPED_ARRAY;
            }
            None
        };
        (TRAIN && self.record_observation(observed), value)
    }

    /// Mark the first dispatch. Returns whether this was it.
    pub(crate) fn record_attempt(&self) -> bool {
        self.record_observation(STATE_ATTEMPTED)
    }

    #[inline]
    fn record_observation(&self, observed: u32) -> bool {
        let state = self.state();
        let next = state | observed;
        if state == next {
            return false;
        }
        self.state.store(next, Ordering::Relaxed);
        true
    }

    fn set_count(&self, count: usize) {
        let state = self.state() & !STATE_COUNT_MASK;
        let reached = if count == 0 { 0 } else { STATE_ATTEMPTED };
        self.state
            .store(state | reached | count as u32, Ordering::Relaxed);
        self.refresh_inline();
    }

    /// Republish the generated fast path's own-field pair: the first entry
    /// whose handler is the site's own-field kind.
    fn refresh_inline(&self) {
        let own = match self.kind() {
            PropertyIcKind::Load => IcHandlerKind::OwnField,
            PropertyIcKind::Store => IcHandlerKind::StoreField,
        };
        let entry = self.live().find_map(|entry| {
            if entry.kind() != own || entry.projection() != PropertyStorageProjection::Receiver {
                return None;
            }
            let field = FieldLocation::from_cache_key(entry.field.load(Ordering::Relaxed));
            let layout = object::FieldLayout::current();
            let base = if field.is_inline() {
                layout.inline_values_byte
            } else {
                layout.slab_words_byte
            };
            let displacement = i32::try_from(base.checked_add(field.byte_offset())?).ok()?;
            let word = if field.is_inline() {
                displacement
            } else {
                !displacement
            };
            Some((entry, word as u32))
        });
        match entry {
            Some((entry, word)) => {
                self.inline_displacement.store(word, Ordering::Relaxed);
                self.inline_owner
                    .store(entry.owner.load(Ordering::Relaxed), Ordering::Relaxed);
                self.inline_shape.store(entry.shape(), Ordering::Relaxed);
            }
            None => {
                self.inline_shape.store(EMPTY_SHAPE, Ordering::Relaxed);
                self.inline_displacement.store(0, Ordering::Relaxed);
                self.inline_owner.store(0, Ordering::Relaxed);
            }
        }
    }

    /// A compiler-side preference only. The shape pair may change between
    /// these reads or after compilation, so generated code rechecks the bank.
    pub(crate) fn inline_field_bank(&self) -> Option<crate::jit::JitInlineFieldBank> {
        use crate::jit::JitInlineFieldBank;
        if self.inline_shape.load(Ordering::Relaxed) == EMPTY_SHAPE {
            return None;
        }
        let displacement = self.inline_displacement.load(Ordering::Relaxed) as i32;
        Some(if displacement < 0 {
            JitInlineFieldBank::Slab
        } else {
            JitInlineFieldBank::Object
        })
    }

    fn overflow(&self) -> Option<&OverflowEntries> {
        self.tables.overflow()
    }

    fn entries_through(&self, count: usize) -> Option<impl Iterator<Item = &IcEntry>> {
        let rest = if count > 1 {
            &self.overflow()?[..count - 1]
        } else {
            &[]
        };
        Some((count != 0).then_some(&self.first).into_iter().chain(rest))
    }

    fn live(&self) -> impl Iterator<Item = &IcEntry> {
        self.entries_through(self.entry_count())
            .expect("the mutator publishes overflow before raising the count")
    }

    fn entry(&self, index: usize) -> &IcEntry {
        if index == 0 {
            &self.first
        } else {
            &self.overflow().expect("overflow slot exists")[index - 1]
        }
    }

    /// Empty and megamorphic sites have no local entries. Skip the heap
    /// access for the receiver's shape until there is a guard to check.
    #[inline]
    fn matching(&self, key: impl FnOnce() -> Option<u32>) -> Option<(usize, &IcEntry)> {
        let count = self.entry_count();
        if count == 0 {
            return None;
        }
        self.matching_shape(count, key()?)
    }

    #[inline]
    fn matching_shape(&self, count: usize, shape: u32) -> Option<(usize, &IcEntry)> {
        debug_assert!(count > 0);
        if self.first.shape() == shape {
            return Some((0, &self.first));
        }
        if count == 1 {
            return None;
        }
        self.overflow()?[..count - 1]
            .iter()
            .enumerate()
            .find(|(_, entry)| entry.shape() == shape)
            .map(|(offset, entry)| (offset + 1, entry))
    }

    #[inline]
    fn matching_receiver(
        &self,
        obj: JsObject,
        heap: &otter_gc::GcHeap,
    ) -> Option<(usize, &IcEntry)> {
        self.matching(|| Some(object::shape(obj, heap).offset()))
    }

    /// Run the load handler of `obj`'s shape. `None` on a miss.
    #[must_use]
    pub(crate) fn probe_load(&self, obj: JsObject, heap: &otter_gc::GcHeap) -> Option<Value> {
        self.probe_load_hit(obj, heap).and_then(LoadHit::value)
    }

    /// Run the load handler of `obj`'s shape, including one that names an
    /// inherited getter for the caller to call. `None` on a miss.
    #[must_use]
    #[inline]
    pub(crate) fn probe_load_hit(&self, obj: JsObject, heap: &otter_gc::GcHeap) -> Option<LoadHit> {
        self.probe_load_from(obj, heap, |body| Some(body.receiver_shape().offset()))
    }

    /// Whether the load handler of `obj`'s shape finds the key: a field of the
    /// object or its chain (`true`) or a proven absence (`false`). `None` on a
    /// miss. Presence reads no value, so the entry that answers `[[Get]]`
    /// answers `in` too.
    #[must_use]
    pub(crate) fn probe_has(&self, obj: JsObject, heap: &otter_gc::GcHeap) -> Option<bool> {
        let (index, entry) = self.matching_receiver(obj, heap)?;
        match entry.kind() {
            IcHandlerKind::OwnField => Some(true),
            IcHandlerKind::OwnAccessor => Some(true),
            kind if kind.reads_receiver_table() => {
                match object::lookup_dictionary_own(obj, heap, entry.cached_atom())? {
                    object::DictionaryOwn::Data(_) | object::DictionaryOwn::Accessor(_) => {
                        Some(true)
                    }
                    object::DictionaryOwn::Absent => match kind {
                        IcHandlerKind::DictionaryNonExistent => {
                            self.proofs.holds(index, entry).then_some(false)
                        }
                        IcHandlerKind::DictionaryPrototypeField
                        | IcHandlerKind::DictionaryPrototypeAccessor => {
                            self.proofs.holds(index, entry).then_some(true)
                        }
                        _ => None,
                    },
                }
            }
            IcHandlerKind::PrototypeField
            | IcHandlerKind::PrototypeAccessor
            | IcHandlerKind::TypedArrayLength => self.proofs.holds(index, entry).then_some(true),
            IcHandlerKind::NonExistent => self.proofs.holds(index, entry).then_some(false),
            _ => None,
        }
    }

    /// Run the load handler of a receiver whose named lookup starts at
    /// `start`. `None` on a miss.
    #[must_use]
    pub(crate) fn probe_projected_load(
        &self,
        start: JsObject,
        projection: PropertyStorageProjection,
        heap: &otter_gc::GcHeap,
    ) -> Option<LoadHit> {
        self.probe_load_from(start, heap, |body| {
            let shape = body.keyed_shape();
            (!shape.is_null()).then(|| projection.encode_key(shape.offset()))
        })
    }

    #[inline]
    fn matching_projected(
        &self,
        start: JsObject,
        projection: PropertyStorageProjection,
        heap: &otter_gc::GcHeap,
    ) -> Option<(usize, &IcEntry)> {
        self.matching(|| {
            let shape = object::keyed_shape(start, heap);
            (!shape.is_null()).then(|| projection.encode_key(shape.offset()))
        })
    }

    /// Run the own-field store handler for the selected `bag` and projection.
    /// `false` on a miss; the original receiver never becomes this bag.
    #[must_use]
    pub(crate) fn probe_projected_store(
        &self,
        bag: JsObject,
        projection: PropertyStorageProjection,
        heap: &mut otter_gc::GcHeap,
        value: Value,
    ) -> bool {
        match self.matching_projected(bag, projection, heap) {
            Some((_, entry)) if entry.kind() == IcHandlerKind::StoreField => {
                entry.store_field(bag, heap, value);
                true
            }
            _ => false,
        }
    }

    /// Leave empty sites untouched. A shape match authorizes the same
    /// physical field that generated loads use, including a projected bag.
    #[inline]
    fn probe_load_from(
        &self,
        obj: JsObject,
        heap: &otter_gc::GcHeap,
        key: impl FnOnce(&object::ObjectBody) -> Option<u32>,
    ) -> Option<LoadHit> {
        let count = self.entry_count();
        if count == 0 {
            return None;
        }
        heap.read_resident(obj, |body| {
            let (index, entry) = self.matching_shape(count, key(body)?)?;
            if entry.kind() == IcHandlerKind::OwnField {
                let value = object::load_resident_field(body, entry.field());
                return Some(LoadHit::Value(value));
            }
            self.probe_indirect_load(obj, index, entry, heap)
        })
    }

    /// Accessor, dictionary and prototype handlers require additional reads.
    fn probe_indirect_load(
        &self,
        obj: JsObject,
        index: usize,
        entry: &IcEntry,
        heap: &otter_gc::GcHeap,
    ) -> Option<LoadHit> {
        if entry.projection() == PropertyStorageProjection::ArrayExpando {
            return None;
        }
        let holder = || match object::shape_body::prototype_of(entry.aux()) {
            object::shape_body::ShapePrototype::Object(holder) => Some(holder),
            _ => None,
        };
        match entry.kind() {
            IcHandlerKind::PrototypeField if self.proofs.holds(index, entry) => Some(
                LoadHit::Value(object::load_proven_data_slot(holder()?, heap, entry.slot())),
            ),
            IcHandlerKind::OwnAccessor => {
                object::load_proven_getter(obj, heap, entry.slot()).map(LoadHit::Getter)
            }
            IcHandlerKind::PrototypeAccessor | IcHandlerKind::TypedArrayLength
                if self.proofs.holds(index, entry) =>
            {
                object::load_proven_getter(holder()?, heap, entry.slot()).map(LoadHit::Getter)
            }
            IcHandlerKind::NonExistent if self.proofs.holds(index, entry) => {
                Some(LoadHit::Value(Value::undefined()))
            }
            kind if kind.reads_receiver_table() => {
                match object::lookup_dictionary_own(obj, heap, entry.cached_atom())? {
                    object::DictionaryOwn::Data(value) => Some(LoadHit::Value(value)),
                    object::DictionaryOwn::Accessor(Some(getter)) => Some(LoadHit::Getter(getter)),
                    object::DictionaryOwn::Accessor(None) => {
                        Some(LoadHit::Value(Value::undefined()))
                    }
                    object::DictionaryOwn::Absent if self.proofs.holds(index, entry) => {
                        match kind {
                            IcHandlerKind::DictionaryNonExistent => {
                                Some(LoadHit::Value(Value::undefined()))
                            }
                            IcHandlerKind::DictionaryPrototypeField => Some(LoadHit::Value(
                                object::load_proven_data_slot(holder()?, heap, entry.slot()),
                            )),
                            IcHandlerKind::DictionaryPrototypeAccessor => {
                                object::load_proven_getter(holder()?, heap, entry.slot())
                                    .map(LoadHit::Getter)
                            }
                            _ => None,
                        }
                    }
                    object::DictionaryOwn::Absent => None,
                }
            }
            _ => None,
        }
    }

    /// Named sites have a fixed key. A computed site must bind and check
    /// its atom first. Only a capacity miss or dictionary conversion needs
    /// publication after a successful transition guard.
    #[inline]
    pub(crate) fn probe_store(
        &self,
        obj: JsObject,
        heap: &mut otter_gc::GcHeap,
        value: Value,
    ) -> NamedStore<'_> {
        let count = self.entry_count();
        if count == 0 {
            return NamedStore::Miss;
        }
        // A suffix or transition has its own installation rules. Preserve
        // the selected entry across the end of the pin, never a body pointer.
        let mut deferred = None;
        let stored = crate::heap_read::store_object_word(
            heap,
            obj,
            value,
            (self, count, &mut deferred),
            |body, (site, count, deferred)| {
                let (index, entry) = site.matching_shape(count, body.receiver_shape().offset())?;
                let field = entry.field();
                if entry.kind() == IcHandlerKind::StoreField && field.is_inline() {
                    body.debug_verify_field_layout();
                    debug_assert!(!body.state().is_prototype());
                    debug_assert!((field.index() as usize) < body.inline_capacity());
                    Some((field.index() as usize, entry))
                } else {
                    *deferred = Some((index, entry));
                    None
                }
            },
        );
        if let Some(entry) = stored {
            // Classify after releasing the write pin. The stored value can be obj.
            #[cfg(debug_assertions)]
            entry.verify_store(obj, heap);
            let owner = entry.live_shape(EntryShape::FieldOwner);
            if !owner.is_null() {
                object::field_type::observe_owner(heap, owner, value);
            }
            self.record_hit();
            return NamedStore::Complete;
        }
        let Some((index, entry)) = deferred else {
            return NamedStore::Miss;
        };
        match entry.kind() {
            IcHandlerKind::StoreField => {
                entry.store_field(obj, heap, value);
                self.record_hit();
                NamedStore::Complete
            }
            IcHandlerKind::StoreTransition => {
                if !self.proofs.holds(index, entry) {
                    return NamedStore::Miss;
                }
                let child = entry.aux();
                if child.is_null()
                    || !object::append_cached_field(
                        obj,
                        heap,
                        child,
                        entry.field(),
                        entry.live_shape(EntryShape::FieldOwner),
                        value,
                    )
                {
                    return NamedStore::Transition(PendingTransition { slot: self, index });
                }
                self.record_hit();
                NamedStore::Complete
            }
            _ => NamedStore::Miss,
        }
    }

    /// Snapshot the guards before any reservation can sweep this slot.
    fn transition_at(&self, index: usize) -> Option<object::StorePropertyTransition> {
        let entry = self.entry(index);
        let kind = match entry.transition_guard() {
            TransitionGuard::OwnAdd => StorePropertyTransitionKind::OwnAdd,
            TransitionGuard::ChainMissing => StorePropertyTransitionKind::PrototypeChainMissing {
                validity: self.proofs.transition(index, entry)?,
            },
            TransitionGuard::PrototypeWritable => {
                StorePropertyTransitionKind::PrototypeWritableData {
                    validity: self.proofs.transition(index, entry)?,
                }
            }
        };
        let child = entry.aux();
        let target = if child.is_null() {
            object::TransitionTarget::Dictionary(object::ShapeId::UNASSIGNED)
        } else {
            object::TransitionTarget::Shape(child)
        };
        Some(object::StorePropertyTransition {
            from_shape_id: object::shape_body::id_of(entry.shape_handle()),
            atom_id: entry.cached_atom(),
            target,
            kind,
            slot: entry.slot(),
        })
    }

    /// Install `handler` into a non-global named IC.
    ///
    /// An entry for the same receiver shape is replaced (healing a handler
    /// whose proof died); entries with dead proofs are dropped; a new shape is
    /// appended while capacity remains, otherwise the slot becomes megamorphic.
    pub(crate) fn install(
        &self,
        handler: IcHandler,
        account: Option<&ResourceAccount>,
    ) -> InstallOutcome {
        if self.is_megamorphic() {
            return InstallOutcome::Unchanged;
        }
        debug_assert_eq!(
            handler.kind.is_store(),
            self.kind() == PropertyIcKind::Store,
            "handler family matches the site"
        );
        if handler.validity.is_some() && !self.proofs.ensure(account) {
            self.begin_write();
            self.finish_megamorphic(account, true);
            return InstallOutcome::BecameMegamorphic;
        }
        if let Some((index, entry)) = self.matching(|| Some(handler.key())) {
            // Re-learning the handler an entry already holds (a receiver
            // that missed only because it reached the site before its shape
            // settled) is no transition: the site's feedback did not change.
            if entry.holds(&handler) {
                return InstallOutcome::Unchanged;
            }
            self.begin_write();
            self.proofs.replace(index, entry.write(handler));
            self.refresh_inline();
            self.end_write();
            self.activity.install();
            return InstallOutcome::Installed;
        }
        self.begin_write();
        self.retain(|index, entry| self.proofs.holds(index, entry));
        // A settled own-field overwrite supersedes the append transition that
        // produced its receiver shape: once a receiver of the target shape
        // reaches this site, the pre-transition source shape is historical
        // feedback. At the capacity boundary drop that transition so a store
        // that starts as a transition and settles into a plain slot write stays
        // polymorphic instead of going terminally megamorphic.
        if self.entry_count() == PROFILED_PROPERTY_PIC_CAPACITY
            && handler.kind == IcHandlerKind::StoreField
        {
            let target = handler.receiver_shape.offset();
            self.retain(|_, entry| {
                !(entry.kind() == IcHandlerKind::StoreTransition
                    && entry.projection() == handler.projection
                    && entry.aux().offset() == target)
            });
        }
        let count = self.entry_count();
        if count < PROFILED_PROPERTY_PIC_CAPACITY {
            if count != 0
                && self.overflow().is_none()
                && !self
                    .tables
                    .add_overflow(self.kind(), account, &self.overflow)
            {
                self.finish_megamorphic(account, true);
                return InstallOutcome::BecameMegamorphic;
            }
            self.proofs.replace(count, self.entry(count).write(handler));
            self.set_count(count + 1);
            self.end_write();
            self.activity.install();
            return InstallOutcome::Installed;
        }
        self.finish_megamorphic(account, false);
        InstallOutcome::BecameMegamorphic
    }

    /// Retire the last live entries inside an open write. A declined overflow
    /// takes the shared-table fallback without trying a second allocation.
    fn finish_megamorphic(&self, account: Option<&ResourceAccount>, allocation_refused: bool) {
        for entry in self.live() {
            entry.reset();
        }
        self.proofs.clear();
        let mut state = (self.state() & !STATE_COUNT_MASK) | STATE_MEGAMORPHIC;
        if allocation_refused {
            state |= STATE_SITE_CACHE_REFUSED;
        }
        self.state.store(state, Ordering::Relaxed);
        self.refresh_inline();
        self.end_write();
        self.allocate_site_cache(account);
    }

    /// Compact native entries and their owners together inside a write.
    fn retain(&self, mut keep: impl FnMut(usize, &IcEntry) -> bool) {
        let count = self.entry_count();
        let mut kept = 0;
        for index in 0..count {
            let entry = self.entry(index);
            if !keep(index, entry) {
                entry.reset();
                self.proofs.replace(index, None);
                continue;
            }
            if kept != index {
                self.entry(kept).take_from(entry);
                self.proofs.move_entry(index, kept);
            }
            kept += 1;
        }
        if kept != count {
            self.set_count(kept);
        }
    }

    /// Full-collector weak pass: forget entries naming unmarked shapes.
    pub(crate) fn sweep_dead(&self, heap: &otter_gc::GcHeap) {
        if self.entry_count() == 0 {
            return;
        }
        let live = |handle: u32| {
            // SAFETY: entry words hold shape handles published by `write`.
            heap.is_marked(unsafe { ShapeHandle::from_offset(handle) }.raw())
        };
        self.begin_write();
        self.retain(|_, entry| {
            PropertyStorageProjection::decode_key(entry.shape())
                .is_some_and(|(_, shape)| live(shape))
                && (entry.aux.load(Ordering::Relaxed) == 0
                    || live(entry.aux.load(Ordering::Relaxed)))
                && (entry.owner.load(Ordering::Relaxed) == 0
                    || live(entry.owner.load(Ordering::Relaxed)))
        });
        self.end_write();
    }

    /// The sole unprojected own-field load as (receiver shape, logical
    /// slot). A compiler cannot observe an in-progress mutator rewrite.
    #[must_use]
    pub(crate) fn consistent_mono_own_field(&self) -> Option<(ShapeHandle, u16)> {
        let entries = self.consistent_entries()?;
        let [(entry, _)] = entries.as_slice() else {
            return None;
        };
        (entry.kind() == IcHandlerKind::OwnField
            && entry.projection() == PropertyStorageProjection::Receiver)
            .then(|| (entry.shape_handle(), entry.slot()))
    }

    /// Devtools view of the site.
    #[must_use]
    pub(crate) fn snapshot_state(&self) -> crate::inspect::IcSiteState {
        use crate::inspect::{IcEntrySnapshot, IcEntryVariant, IcSiteState};
        if self.is_megamorphic() {
            return IcSiteState::Megamorphic;
        }
        if self.entry_count() == 0 {
            return if self.attempted() {
                IcSiteState::Uncacheable
            } else {
                IcSiteState::Empty
            };
        }
        let entries = self
            .live()
            .map(|entry| {
                let receiver = entry.shape_handle();
                let variant = match (entry.kind(), entry.transition_guard()) {
                    (IcHandlerKind::OwnField | IcHandlerKind::StoreField, _) => {
                        IcEntryVariant::OwnData
                    }
                    (IcHandlerKind::PrototypeField, _) => IcEntryVariant::InheritedData,
                    (IcHandlerKind::PrototypeAccessor | IcHandlerKind::TypedArrayLength, _) => {
                        IcEntryVariant::InheritedAccessor
                    }
                    (IcHandlerKind::OwnAccessor, _) => IcEntryVariant::OwnAccessor,
                    (IcHandlerKind::NonExistent, _) => IcEntryVariant::NonExistent,
                    (
                        IcHandlerKind::DictionaryField
                        | IcHandlerKind::DictionaryNonExistent
                        | IcHandlerKind::DictionaryPrototypeField
                        | IcHandlerKind::DictionaryPrototypeAccessor,
                        _,
                    ) => IcEntryVariant::DictionaryData,
                    (IcHandlerKind::StoreTransition, TransitionGuard::OwnAdd) => {
                        IcEntryVariant::OwnAddTransition
                    }
                    (IcHandlerKind::StoreTransition, TransitionGuard::ChainMissing) => {
                        IcEntryVariant::PrototypeChainMissingTransition
                    }
                    (IcHandlerKind::StoreTransition, TransitionGuard::PrototypeWritable) => {
                        IcEntryVariant::PrototypeWritableDataTransition
                    }
                    (IcHandlerKind::Empty, _) => IcEntryVariant::OwnData,
                };
                let transition = entry.kind() == IcHandlerKind::StoreTransition;
                IcEntrySnapshot {
                    variant,
                    storage_projection: entry.projection(),
                    storage_shape_id: object::shape_body::id_of(receiver).raw(),
                    key: None,
                    slot: (!transition
                        && !matches!(
                            entry.kind(),
                            IcHandlerKind::NonExistent
                                | IcHandlerKind::DictionaryField
                                | IcHandlerKind::DictionaryNonExistent
                        ))
                    .then(|| entry.slot()),
                    to_shape_id: (transition && !entry.aux().is_null())
                        .then(|| object::shape_body::id_of(entry.aux()).raw()),
                }
            })
            .collect();
        IcSiteState::Polymorphic { entries }
    }

    /// Copy every entry the optimizing tier can lower into compile metadata.
    ///
    /// `proofs` names a shape in the compilation (and retains it) and
    /// retains a still-valid proof. An entry whose shape can
    /// no longer be named or whose proof died is dropped, as are entries with
    /// no CacheIR lowering (nonexistent keys, dictionary transitions): their
    /// receivers reach the optimized code like unseen shapes. `None` when
    /// nothing remains.
    pub(crate) fn jit_programs(
        &self,
        atom: u32,
        proofs: &mut impl crate::jit_roots::CompileProofs,
    ) -> Option<Vec<crate::jit::JitCacheIrProgram>> {
        use crate::jit::JitCacheIrOp;
        let entries = self.consistent_entries()?;
        let mut programs = Vec::with_capacity(entries.len());
        for (entry, cell) in &entries {
            // A lookup-start receiver lowers only as a function's bag owning
            // the data slot; an inherited or absent key, or another receiver
            // kind's start object, reaches the generic node like an unseen
            // shape.
            if entry.projection() == PropertyStorageProjection::LookupStart
                && entry.kind() != IcHandlerKind::OwnField
            {
                continue;
            }
            let receiver = entry.shape_handle();
            // A direct store never commits into a prototype, nor appends to
            // an object that cannot grow: both are immutable facts of the
            // receiver's shape, so a program for such a shape could never
            // pass. Exporting none lets an exact shape guard alone prove a
            // store's receiver eligible.
            let state = object::shape_body::state_of(receiver);
            match entry.kind() {
                IcHandlerKind::StoreField if state.is_prototype() => continue,
                IcHandlerKind::StoreTransition
                    if state.is_prototype() || !state.is_extensible() =>
                {
                    continue;
                }
                _ => {}
            }
            if entry.kind().reads_receiver_table() {
                // The receiver's key table answers first; the shape proves
                // only its mode and prototype. A key the table lacks takes
                // the second program: the chain answer the entry caches. An
                // inherited getter has no lowering; its receivers leave.
                if entry.projection() != PropertyStorageProjection::Receiver {
                    continue;
                }
                let Some(shape) = proofs.dictionary_shape(receiver) else {
                    continue;
                };
                programs.push(crate::jit::JitCacheIrProgram {
                    ops: vec![
                        JitCacheIrOp::GuardShape { object: 0, shape },
                        JitCacheIrOp::LoadDictionaryField { object: 0, atom },
                    ]
                    .into(),
                });
                let validity = match cell {
                    None => None,
                    Some(cell) => match proofs.validity(cell) {
                        Some(validity) => Some(validity),
                        None => continue,
                    },
                };
                let mut absent = vec![
                    JitCacheIrOp::GuardShape { object: 0, shape },
                    JitCacheIrOp::GuardDictionaryAbsent { object: 0, atom },
                ];
                match (entry.kind(), validity) {
                    (IcHandlerKind::DictionaryNonExistent, validity) => {
                        absent.extend(
                            validity
                                .map(|validity| JitCacheIrOp::GuardPrototypeValidity { validity }),
                        );
                        absent.push(JitCacheIrOp::LoadUndefined);
                    }
                    (IcHandlerKind::DictionaryPrototypeField, Some(validity)) => {
                        let Some(root) = proofs.shape(entry.aux()) else {
                            continue;
                        };
                        let field = entry.field();
                        absent.extend([
                            JitCacheIrOp::GuardPrototypeValidity { validity },
                            JitCacheIrOp::LoadPrototypeHolder { root, result: 1 },
                            JitCacheIrOp::LoadField { object: 1, field },
                        ]);
                    }
                    _ => continue,
                }
                programs.push(crate::jit::JitCacheIrProgram { ops: absent.into() });
                continue;
            }
            let Some(shape) = proofs.shape(receiver) else {
                continue;
            };
            let validity = match cell {
                None => None,
                Some(cell) => match proofs.validity(cell) {
                    Some(validity) => Some(validity),
                    None => continue,
                },
            };
            let field = entry.field();
            let mut ops: Vec<JitCacheIrOp> = match entry.kind() {
                IcHandlerKind::OwnField => vec![
                    JitCacheIrOp::GuardShape { object: 0, shape },
                    JitCacheIrOp::GuardAtomSlot {
                        object: 0,
                        atom,
                        field,
                        writable: false,
                    },
                    JitCacheIrOp::LoadField { object: 0, field },
                ],
                IcHandlerKind::PrototypeField => {
                    let (Some(root), Some(validity)) = (proofs.shape(entry.aux()), validity) else {
                        continue;
                    };
                    vec![
                        JitCacheIrOp::GuardShape { object: 0, shape },
                        JitCacheIrOp::GuardPrototypeValidity { validity },
                        JitCacheIrOp::LoadPrototypeHolder { root, result: 1 },
                        JitCacheIrOp::LoadField { object: 1, field },
                    ]
                }
                IcHandlerKind::StoreField => vec![
                    JitCacheIrOp::GuardShape { object: 0, shape },
                    JitCacheIrOp::GuardAtomSlot {
                        object: 0,
                        atom,
                        field,
                        writable: true,
                    },
                    JitCacheIrOp::StoreField { object: 0, field },
                ],
                IcHandlerKind::StoreTransition => {
                    let target = entry.aux();
                    if object::shape_body::append_field(receiver, target) != Some(field) {
                        continue;
                    }
                    let Some(to_shape) = proofs.shape(target) else {
                        continue;
                    };
                    let mut ops = vec![JitCacheIrOp::GuardShape { object: 0, shape }];
                    match (entry.transition_guard(), validity) {
                        (TransitionGuard::OwnAdd, _) => {
                            ops.push(JitCacheIrOp::GuardPrototypeNull { object: 0 });
                        }
                        (_, Some(validity)) => {
                            ops.push(JitCacheIrOp::GuardPrototypeValidity { validity });
                        }
                        (_, None) => continue,
                    }
                    ops.push(JitCacheIrOp::GuardExtensible { object: 0, field });
                    ops.push(JitCacheIrOp::StoreField { object: 0, field });
                    ops.push(JitCacheIrOp::PublishShape {
                        object: 0,
                        shape: to_shape,
                    });
                    ops
                }
                IcHandlerKind::NonExistent
                | IcHandlerKind::PrototypeAccessor
                | IcHandlerKind::TypedArrayLength
                | IcHandlerKind::OwnAccessor
                | IcHandlerKind::DictionaryField
                | IcHandlerKind::DictionaryNonExistent
                | IcHandlerKind::DictionaryPrototypeField
                | IcHandlerKind::DictionaryPrototypeAccessor
                | IcHandlerKind::Empty => continue,
            };
            if entry.projection() == PropertyStorageProjection::LookupStart {
                for op in &mut ops {
                    match op {
                        JitCacheIrOp::GuardShape { object, .. }
                        | JitCacheIrOp::GuardAtomSlot { object, .. }
                        | JitCacheIrOp::LoadField { object, .. } => *object = 1,
                        _ => unreachable!("a function bag lowers existing own slots only"),
                    }
                }
                ops.insert(
                    0,
                    JitCacheIrOp::LoadFunctionBag {
                        object: 0,
                        result: 1,
                    },
                );
            }
            if entry.projection() == PropertyStorageProjection::TypedArrayStart {
                // The receiver proof reads the start into operand 1; the
                // start's own or inherited slot follows as for an object.
                for op in &mut ops {
                    match op {
                        JitCacheIrOp::GuardShape { object, .. }
                        | JitCacheIrOp::GuardAtomSlot { object, .. }
                        | JitCacheIrOp::LoadField { object, .. }
                            if *object == 0 =>
                        {
                            *object = 1;
                        }
                        JitCacheIrOp::GuardShape { .. }
                        | JitCacheIrOp::GuardAtomSlot { .. }
                        | JitCacheIrOp::LoadField { .. }
                        | JitCacheIrOp::GuardPrototypeValidity { .. }
                        | JitCacheIrOp::LoadPrototypeHolder { .. } => {}
                        _ => unreachable!("a typed array's start lowers loaded slots only"),
                    }
                }
                ops.insert(
                    0,
                    JitCacheIrOp::LoadTypedArrayStart {
                        object: 0,
                        result: 1,
                    },
                );
            }
            if entry.projection() == PropertyStorageProjection::ArrayExpando {
                if !matches!(
                    entry.kind(),
                    IcHandlerKind::OwnField | IcHandlerKind::StoreField
                ) {
                    continue;
                }
                for op in &mut ops {
                    match op {
                        JitCacheIrOp::GuardShape { object, .. }
                        | JitCacheIrOp::GuardAtomSlot { object, .. }
                        | JitCacheIrOp::LoadField { object, .. }
                        | JitCacheIrOp::StoreField { object, .. } => *object = 1,
                        _ => unreachable!("array expando admits existing own slots only"),
                    }
                }
                ops.insert(
                    0,
                    JitCacheIrOp::LoadArrayExpando {
                        object: 0,
                        result: 1,
                        layout: crate::jit::JitArrayLayout::current(),
                    },
                );
            }
            programs.push(crate::jit::JitCacheIrProgram {
                ops: ops.into_boxed_slice(),
            });
        }
        (!programs.is_empty()).then_some(programs)
    }
}

const _: () = {
    assert!(SITE_CACHE_ENTRIES.is_power_of_two());
    assert!(std::mem::size_of::<SiteLoadCacheEntry>() == 16);
    assert!(std::mem::size_of::<AtomicU64>() == 8);
    assert!(std::mem::size_of::<IcEntry>() == 32);
    assert!(std::mem::offset_of!(IcEntry, validity) == 24);
    assert!(std::mem::offset_of!(PropertyIcSlot, inline_shape) == 0);
    assert!(std::mem::offset_of!(PropertyIcSlot, inline_displacement) == 4);
    assert!(std::mem::offset_of!(PropertyIcSlot, first) == 32);
};

#[cfg(test)]
#[path = "property_ic/tests.rs"]
mod tests;
