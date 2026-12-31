//! Isolate-wide shared property actions under one `(shape, atom)` key.
//!
//! # Contents
//! - [Lookup] supplies one descriptor and proof for a site and its current read.
//! - Existing writable data uses the same field proof as the local IC.
//! - [`PropertyActionCache`] owns one fixed set-associative scalar table.
//! - [`Rows`] allocates private, aligned storage on first publication or JIT use.
//!   Empty probes and GC visits never allocate the table.
//! - Independent load and store facts share each key and retained proof owners.
//! - [`projection`] excludes virtual receiver keys before probing lookup-start shapes.
//! - [`jit`] describes the same entries to all generated property probes.
//!
//! # Invariants
//! Exact immutable shape identity fixes own descriptors and the first prototype.
//! A dictionary shape fixes only the mode and the prototype: its rows hold
//! the chain answer (absence or inherited data) for a key the receiver's own
//! table lacks, which every probe checks first, and key no store fact.
//! A key can simultaneously load an inherited slot and append an own slot;
//! those actions have separate slots and nonreviving validity proofs. Generated
//! probes do not allocate or reenter. Pinned target shapes are marked by
//! value; holder references are weak and cleared by their own mark state
//! before reuse. An inherited load compares the live holder's exact shape
//! handle; a shaped append checks its child's current parent. A runtime
//! allocating replay releases all proof borrows and
//! roots the selected child before any allocation. Every miss precedes effects and
//! enters the source operation once.
//! Store owners are retained by their receiver or append child. Weak cleanup
//! clears a whole row before a dead receiver or defining owner can be reused.
//! Store facts exist only for shapes whose stores stay in place (not a
//! dictionary, opaque or prototype shape) and appends only from extensible
//! ones; shape state is immutable, so probes test no state.
//! A shaped store uses zero owner only for an absorbing Top summary. An append
//! with a null child has zero owner for VM dictionary replay; generated probes
//! reject null children before effects and never use that replay marker.
//! Inherited loads and own additions retain independent slots. All data words
//! are valid Values; reads preserve their encoding and writes observe the
//! incoming category even when the summary is already Top.
//!
//! # See also
//! - `crate::object::shape_transition` owns the one add-property replay kernel.
//! - `crate::cache_ir` owns bounded per-site programs over the same semantics.

use crate::heap_read::CurrentPayload as _;
use std::cell::{Cell, OnceCell, RefCell};
use std::sync::Arc;

use crate::cache_ir::{self, Lookup};
use crate::object::prototype_validity::PrototypeValidity;
use crate::object::{self, AtomOwnPropertyHit, JsObject, ShapeId};
use crate::property_atom::{AtomId, AtomizedPropertyKey};
use crate::property_ic::{IcHandler, LoadHit, PropertyStorageProjection as Projection};

pub(crate) mod jit;
mod projection;
pub(crate) use projection::{NamedMiss, ProjectedSource};

/// Keep the four-way table within 512 KiB per isolate. Even sparse startup
/// keys scatter across pages, so demand-zero storage alone does not bound
/// the resident cost of this cache. Eviction only discards a lookup proof.
const SETS: usize = 2048;
const WAYS: usize = 4;
/// A key hashes as one multiplicative product: the atom shifted above the
/// shape identity, times the multiplier, whose top bits select the set.
const HASH_MULTIPLIER: u64 = 0x9E37_79B9_7F4A_7C15;
const HASH_ATOM_SHIFT: u8 = 32;
const HASH_SHIFT: u8 = 64 - SETS.trailing_zeros() as u8;

/// Whether a receiver of a shape in `state` stores through the table: not a
/// dictionary, not an opaque lookup and not a prototype, whose semantic
/// mutations retire dependent proofs in the runtime. Shape state is
/// immutable, so a recorded store fact needs no state test at its probe.
fn stores_in_place(state: object::ShapeState) -> bool {
    !state.is_dictionary() && !state.is_opaque() && !state.is_prototype()
}

/// One slot resolved in the layout of the shape a key proves, as generated
/// probes read it: the byte offset into its bank, the bank, and for an
/// own-overwrite the value classes the field's summary already holds, which
/// a store of such a value needs no observation for.
pub mod slot_word {
    /// Byte offset from the object (inline bank) or the slab's first word.
    pub const OFFSET_MASK: u32 = 0xffff;
    /// The slot lives in the object's slab.
    pub const SLAB: u32 = 1 << 16;
    /// The summary is Top: every value is covered.
    pub const ANY: u32 = 1 << 24;
    /// Every Int32 value is covered.
    pub const INT32: u32 = 1 << 25;
    /// Every double value is covered.
    pub const DOUBLE: u32 = 1 << 26;
    /// `null` is covered.
    pub const NULL: u32 = 1 << 27;
    /// `undefined` is covered.
    pub const UNDEFINED: u32 = 1 << 28;
    /// The summary tracks value shapes: an uncovered value is observed
    /// through the defining owner instead of missing.
    pub const OBSERVE: u32 = 1 << 29;
}

/// [`slot_word`] of logical `slot` in `shape`'s layout; zero (a miss for
/// every probe, since no slot sits at the object's first byte) when the
/// offset does not fit.
fn slot_word(shape: object::ShapeHandle, slot: u16) -> u32 {
    if shape.is_null() {
        return 0;
    }
    let layout = object::FieldLayout::current();
    let inline = object::shape_body::inline_capacity_of(shape);
    let slot = usize::from(slot);
    let (offset, bank) = if slot < inline {
        (layout.inline_values_byte as usize + slot * 8, 0)
    } else {
        ((slot - inline) * 8, slot_word::SLAB)
    };
    u32::try_from(offset)
        .ok()
        .filter(|offset| *offset <= slot_word::OFFSET_MASK)
        .map_or(0, |offset| offset | bank)
}

/// The value classes `owner`'s summary covers (a null owner is Top).
fn covered_classes(owner: object::ShapeHandle) -> u32 {
    use object::field_type as summary;
    if owner.is_null() {
        return slot_word::ANY;
    }
    let word = summary::snapshot(owner);
    if word == summary::TOP {
        return slot_word::ANY;
    }
    let mut classes = 0;
    if word & summary::SHAPE_COUNT_MASK != 0 {
        classes |= slot_word::OBSERVE;
    }
    // An exact Int32 constant covers only its own value, and its presence
    // makes every other category a widening.
    if word & summary::CONST_PAYLOAD == 0 {
        for (bit, class) in [
            (summary::INT32, slot_word::INT32),
            (summary::DOUBLE, slot_word::DOUBLE),
            (summary::NULL, slot_word::NULL),
            (summary::UNDEFINED, slot_word::UNDEFINED),
        ] {
            if word & bit != 0 {
                classes |= class;
            }
        }
    }
    classes
}

/// Selected live shared-table load action. Unknown and Unresolvable are misses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum PropertyLoadAction {
    /// No load resolution is recorded under this key.
    Unknown = 0,
    /// A full walk found no cacheable data slot; retain the semantic ladder.
    Unresolvable = 1,
    /// Load a current own data slot.
    OwnData = 2,
    /// Load a current holder data slot under a complete chain proof.
    InheritedData = 3,
    /// The key is absent from the receiver and its whole chain: `undefined`
    /// under the chain proof (none when the receiver's shape fixes a `null`
    /// prototype).
    NonExistent = 4,
    /// A dictionary-mode receiver of the keyed shape: the key the receiver's
    /// own table lacks is absent along its chain, `undefined` under the chain
    /// proof (none for a `null` prototype). An own key misses.
    DictionaryNonExistent = 5,
    /// A dictionary-mode receiver of the keyed shape: the key the receiver's
    /// own table lacks is a holder data slot under the chain proof. An own
    /// key misses.
    DictionaryInheritedData = 6,
}

/// Selected live shared-table store action, independently authorized from loads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum PropertyStoreAction {
    /// No store authorization is recorded under this key.
    Unknown = 0,
    /// Overwrite a current own writable data slot.
    OwnWritable = 1,
    /// Append an own slot and publish the recorded child shape.
    AddOwn = 2,
}

/// The one cache-line-sized scalar row read by generated and runtime probes.
#[derive(Debug, Clone, Copy)]
#[repr(C, align(64))]
struct PropertyActionEntry {
    receiver_shape_id: ShapeId,
    atom: AtomId,
    load_action: PropertyLoadAction,
    store_action: PropertyStoreAction,
    load_slot: u16,
    store_slot: u16,
    load_writable: bool,
    /// The load slot resolved in its holder's layout ([`slot_word`]).
    load_word: u32,
    /// The own-overwrite slot resolved in the receiver's layout, with the
    /// value classes its field summary already holds ([`slot_word`]).
    store_word: u32,
    holder_shape: object::ShapeHandle,
    holder_root: object::ShapeHandle,
    target_shape: object::ShapeHandle,
    store_owner: object::ShapeHandle,
    store_receiver: object::ShapeHandle,
    load_validity: usize,
    /// For a shaped append, the retained chain validity address (or zero).
    /// A null target uses this word for the runtime's dictionary layout id.
    store_guard: u64,
}

impl PropertyActionEntry {
    const EMPTY: Self = Self {
        receiver_shape_id: ShapeId::UNASSIGNED,
        atom: AtomId::NONE,
        load_action: PropertyLoadAction::Unknown,
        store_action: PropertyStoreAction::Unknown,
        load_slot: 0,
        store_slot: 0,
        load_writable: false,
        load_word: 0,
        store_word: 0,
        holder_shape: object::ShapeHandle::null(),
        holder_root: object::ShapeHandle::null(),
        target_shape: object::ShapeHandle::null(),
        store_owner: object::ShapeHandle::null(),
        store_receiver: object::ShapeHandle::null(),
        load_validity: 0,
        store_guard: 0,
    };

    fn hit(self) -> AtomOwnPropertyHit {
        AtomOwnPropertyHit {
            shape_id: object::shape_body::id_of(self.holder_shape),
            shape: self.holder_shape,
            atom_id: self.atom,
            slot: self.load_slot,
            is_data: true,
        }
    }

    fn clear_load(&mut self) {
        self.load_action = PropertyLoadAction::Unknown;
        self.load_slot = 0;
        self.load_word = 0;
        self.load_writable = false;
        self.holder_shape = object::ShapeHandle::null();
        self.holder_root = object::ShapeHandle::null();
        self.load_validity = 0;
    }
}

/// Retention metadata only; the key, slots and child live solely in the scalar row.
#[derive(Debug, Default)]
struct ActionOwners {
    load: Option<Arc<PrototypeValidity>>,
    store: Option<object::StorePropertyTransitionKind>,
}

/// The selected runtime load fact, including an existing semantic resolution.
#[derive(Debug)]
pub(crate) enum PropertyProbe {
    /// A live data slot authorized under the key and retained chain proof.
    Resolved(cache_ir::ResolvedDataSlot),
    /// The key is absent from the receiver and its chain, under the live
    /// proof (none when the receiver's shape fixes a `null` prototype).
    Absent(Option<Arc<PrototypeValidity>>),
    /// A guarded walk found no cacheable data slot.
    Unresolvable,
    /// No matching valid fact exists.
    Unknown,
}

/// A data-only probe. Callers that can consume getters use the complete
/// [Lookup] directly. No accessor cell is exposed as a data slot.
#[derive(Debug)]
pub(crate) enum PropertyLoad {
    /// A live own or inherited data slot.
    Data(cache_ir::ResolvedDataSlot),
    /// The key is absent from the receiver and its whole ordinary chain,
    /// under this proof (none for a `null` prototype).
    Absent(Option<Arc<PrototypeValidity>>),
    /// Anything the full `[[Get]]` must complete.
    Other,
}

impl Lookup {
    /// A partial lookup resumes at the first unchecked base. Without a
    /// checked prefix the caller supplies its live receiver after preparation.
    pub(crate) fn into_load_hit(self) -> Result<LoadHit, Option<(crate::Value, usize)>> {
        let getter = match self {
            Self::Data(data) => return Ok(LoadHit::Value(data.value)),
            Self::Absent(_) => return Ok(LoadHit::Value(crate::Value::UNDEFINED)),
            Self::OwnAccessor { getter, .. } => getter,
            Self::Accessor(accessor) => accessor.getter,
            Self::Uncached(own) => return Ok(LoadHit::from_own(own).expect("present descriptor")),
            Self::Resume { base, hops } => return Err(Some((base, hops))),
            Self::Unknown => return Err(None),
        };
        Ok(LoadHit::accessor(getter))
    }
}

mod rows;
use rows::Rows;

/// One fixed key table for independent property read and write actions.
#[derive(Debug, Default)]
pub(crate) struct PropertyActionCache {
    entries: OnceCell<Rows>,
    /// Next replacement for each full set. Unrelated inserts preserve the
    /// addresses cached by sites, and replace at most one key and its owners.
    victims: OnceCell<Box<[Cell<u8>]>>,
    /// Proof owners of the rows that have any, by row index.
    owners: RefCell<rustc_hash::FxHashMap<u32, ActionOwners>>,
}

impl PropertyActionCache {
    /// A row address remains stable even when the interpreter moves.
    fn rows(&self) -> &Rows {
        self.entries.get_or_init(Rows::new)
    }

    /// Take row `index`'s proof owners, leaving it none.
    fn take_owners(&self, index: usize) -> ActionOwners {
        self.owners
            .borrow_mut()
            .remove(&(index as u32))
            .unwrap_or_default()
    }

    /// Change row `index`'s proof owners in place.
    fn update_owners(&self, index: usize, change: impl FnOnce(&mut ActionOwners)) {
        use std::collections::hash_map::Entry;
        match self.owners.borrow_mut().entry(index as u32) {
            Entry::Occupied(mut entry) => {
                let owners = entry.get_mut();
                change(owners);
                if owners.load.is_none() && owners.store.is_none() {
                    entry.remove();
                }
            }
            Entry::Vacant(entry) => {
                let mut owners = ActionOwners::default();
                change(&mut owners);
                if owners.load.is_some() || owners.store.is_some() {
                    entry.insert(owners);
                }
            }
        }
    }

    /// Row `index`'s load proof.
    fn load_owner(&self, index: usize) -> Option<Arc<PrototypeValidity>> {
        self.owners
            .borrow()
            .get(&(index as u32))
            .and_then(|owners| owners.load.clone())
    }

    /// Row `index`'s store transition kind.
    fn store_owner(&self, index: usize) -> Option<object::StorePropertyTransitionKind> {
        self.owners
            .borrow()
            .get(&(index as u32))
            .and_then(|owners| owners.store.clone())
    }

    fn set_start(shape: ShapeId, atom: AtomId) -> usize {
        let key = shape.raw() ^ (u64::from(atom.raw()) << HASH_ATOM_SHIFT);
        ((key.wrapping_mul(HASH_MULTIPLIER) >> HASH_SHIFT) as usize) * WAYS
    }

    fn find(&self, shape: ShapeId, atom: AtomId) -> Option<usize> {
        let entries = self.entries.get()?;
        let start = Self::set_start(shape, atom);
        (start..start + WAYS).find(|&index| {
            let entry = entries[index].get();
            entry.receiver_shape_id == shape && entry.atom == atom
        })
    }

    /// Publish `entry` at `index` with its slot words resolved.
    fn publish(&self, index: usize, mut entry: PropertyActionEntry) {
        entry.load_word = match entry.load_action {
            PropertyLoadAction::OwnData
            | PropertyLoadAction::InheritedData
            | PropertyLoadAction::DictionaryInheritedData => {
                slot_word(entry.holder_shape, entry.load_slot)
            }
            _ => 0,
        };
        entry.store_word = match entry.store_action {
            PropertyStoreAction::OwnWritable => {
                let word = slot_word(entry.store_receiver, entry.store_slot);
                if word == 0 {
                    0
                } else {
                    word | covered_classes(entry.store_owner)
                }
            }
            PropertyStoreAction::AddOwn if !entry.target_shape.is_null() => {
                // A shaped transition can commit only in the receiver's
                // current banks. The child retains its exact source shape.
                slot_word(
                    object::shape_body::parent_of(entry.target_shape),
                    entry.store_slot,
                )
            }
            _ => 0,
        };
        self.rows()[index].set(entry);
    }

    fn record_way(&self, shape: ShapeId, atom: AtomId) -> usize {
        if let Some(index) = self.find(shape, atom) {
            return index;
        }
        let start = Self::set_start(shape, atom);
        let entries = self.rows();
        let index = (start..start + WAYS)
            .find(|&index| entries[index].get().receiver_shape_id == ShapeId::UNASSIGNED)
            .unwrap_or_else(|| {
                let victims = self
                    .victims
                    .get_or_init(|| vec![Cell::new(0); SETS].into_boxed_slice());
                let victim = &victims[start / WAYS];
                let way = usize::from(victim.get());
                victim.set(((way + 1) % WAYS) as u8);
                let index = start + way;
                self.take_owners(index);
                index
            });
        entries[index].set(PropertyActionEntry {
            receiver_shape_id: shape,
            atom,
            ..PropertyActionEntry::EMPTY
        });
        index
    }

    #[inline]
    fn entry_for(
        &self,
        obj: JsObject,
        heap: &otter_gc::GcHeap,
        key: AtomizedPropertyKey<'_>,
    ) -> Option<(usize, PropertyActionEntry)> {
        let atom = key.atom().id();
        if atom == AtomId::NONE {
            return None;
        }
        let index = self.find(object::cacheable_shape_id(obj, heap)?, atom)?;
        Some((index, self.rows()[index].get()))
    }

    pub(crate) fn probe_load(
        &self,
        obj: JsObject,
        heap: &otter_gc::GcHeap,
        key: AtomizedPropertyKey<'_>,
    ) -> PropertyProbe {
        let Some((index, entry)) = self.entry_for(obj, heap, key) else {
            return PropertyProbe::Unknown;
        };
        let validity = self.load_owner(index);
        if matches!(
            entry.load_action,
            PropertyLoadAction::Unresolvable | PropertyLoadAction::NonExistent
        ) {
            return if !validity.as_ref().is_none_or(|cell| cell.is_valid()) {
                PropertyProbe::Unknown
            } else if entry.load_action == PropertyLoadAction::NonExistent {
                PropertyProbe::Absent(validity)
            } else {
                PropertyProbe::Unresolvable
            };
        }
        let (hops, value, hit) = match entry.load_action {
            PropertyLoadAction::OwnData => {
                let hit = entry.hit();
                (0, object::load_own_data_slot_atom(obj, heap, key, hit), hit)
            }
            PropertyLoadAction::InheritedData
                if validity.as_ref().is_some_and(|cell| cell.is_valid())
                    && !heap.read_payload(obj, |body| body.chain_link_opaque()) =>
            {
                let value = match object::shape_body::prototype_of(entry.holder_root) {
                    object::shape_body::ShapePrototype::Object(holder)
                        if object::shape(holder, heap) == entry.holder_shape =>
                    {
                        Some(object::load_proven_data_slot(holder, heap, entry.load_slot))
                    }
                    _ => None,
                };
                (1, value, entry.hit())
            }
            _ => return PropertyProbe::Unknown,
        };
        let Some(value) = value else {
            return PropertyProbe::Unknown;
        };
        let holder_root_id = if entry.holder_root.is_null() {
            ShapeId::UNASSIGNED
        } else {
            heap.read_payload(entry.holder_root, object::shape_body::ShapeBody::id)
        };
        PropertyProbe::Resolved(cache_ir::ResolvedDataSlot {
            hops,
            hit,
            value,
            is_writable: entry.load_writable,
            validity,
            holder_root: entry.holder_root,
            holder_root_id,
        })
    }

    /// Record the chain answer every receiver of the dictionary-mode `obj`'s
    /// shape shares for `key`: its prototype is the shape's, so the row holds
    /// for any receiver whose own table lacks the key. Only absence and
    /// inherited data are recorded; the row keys no store fact.
    pub(crate) fn record_dictionary_chain(
        &self,
        obj: JsObject,
        heap: &otter_gc::GcHeap,
        key: AtomizedPropertyKey<'_>,
        chain: &Lookup,
    ) {
        let state = object::state(obj, heap);
        if key.atom().id() == AtomId::NONE || !state.is_dictionary() || state.is_opaque() {
            return;
        }
        let (action, validity, resolved) = match chain {
            Lookup::Absent(proof) => (
                PropertyLoadAction::DictionaryNonExistent,
                proof.clone(),
                None,
            ),
            Lookup::Data(resolved)
                if resolved.validity.is_some() && !resolved.holder_root.is_null() =>
            {
                (
                    PropertyLoadAction::DictionaryInheritedData,
                    resolved.validity.clone(),
                    Some(resolved),
                )
            }
            _ => return,
        };
        // The row keys the shared dictionary shape, not the object's own
        // layout identity: every receiver of the shape shares the answer.
        let shape = object::shape_body::id_of(object::shape(obj, heap));
        let index = self.record_way(shape, key.atom().id());
        let mut entry = self.rows()[index].get();
        entry.clear_load();
        entry.load_action = action;
        entry.load_validity = validity.as_ref().map_or(0, |cell| cell.address());
        if let Some(resolved) = resolved {
            entry.load_slot = resolved.hit.slot;
            entry.holder_shape = resolved.hit.shape;
            entry.holder_root = resolved.holder_root;
        }
        self.update_owners(index, |owners| owners.load = validity);
        self.publish(index, entry);
    }

    /// The chain answer the dictionary-mode `obj`'s shape recorded for `key`,
    /// while its proof and holder still hold.
    pub(crate) fn probe_dictionary_chain(
        &self,
        obj: JsObject,
        heap: &otter_gc::GcHeap,
        key: AtomizedPropertyKey<'_>,
    ) -> Option<Lookup> {
        if key.atom().id() == AtomId::NONE {
            return None;
        }
        let shape = object::shape_body::id_of(object::shape(obj, heap));
        let index = self.find(shape, key.atom().id())?;
        let entry = self.rows()[index].get();
        let validity = self.load_owner(index);
        match entry.load_action {
            PropertyLoadAction::DictionaryNonExistent => validity
                .as_ref()
                .is_none_or(|cell| cell.is_valid())
                .then_some(Lookup::Absent(validity)),
            PropertyLoadAction::DictionaryInheritedData
                if validity.as_ref().is_some_and(|cell| cell.is_valid()) =>
            {
                let object::shape_body::ShapePrototype::Object(holder) =
                    object::shape_body::prototype_of(entry.holder_root)
                else {
                    return None;
                };
                if object::shape(holder, heap) != entry.holder_shape {
                    return None;
                }
                let value = object::load_proven_data_slot(holder, heap, entry.load_slot);
                Some(Lookup::Data(cache_ir::ResolvedDataSlot {
                    hops: 1,
                    hit: entry.hit(),
                    value,
                    is_writable: false,
                    validity,
                    holder_root: entry.holder_root,
                    holder_root_id: heap
                        .read_payload(entry.holder_root, object::shape_body::ShapeBody::id),
                }))
            }
            _ => None,
        }
    }

    pub(crate) fn record_load(
        &self,
        obj: JsObject,
        heap: &otter_gc::GcHeap,
        key: AtomizedPropertyKey<'_>,
        lookup: &Lookup,
    ) {
        let atom = key.atom().id();
        if atom == AtomId::NONE {
            return;
        }
        let Some(shape) = object::cacheable_shape_id(obj, heap) else {
            return;
        };
        // The shared table has no accessor action. The site can install its
        // own getter from this lookup without another descriptor walk.
        let validity = match lookup {
            Lookup::Data(data) => data.validity.clone(),
            Lookup::Absent(proof) => proof.clone(),
            Lookup::Accessor(_)
            | Lookup::OwnAccessor { .. }
            | Lookup::Resume { .. }
            | Lookup::Uncached(_) => return,
            Lookup::Unknown => match object::prototype_value(obj, heap) {
                None => None,
                Some(proto) => {
                    let Some(proof) = proto.as_object().and_then(|first| {
                        object::prototype_validity::current_chain_validity(first, heap)
                    }) else {
                        return;
                    };
                    Some(proof)
                }
            },
        };
        let index = self.record_way(shape, atom);
        let mut entry = self.rows()[index].get();
        entry.clear_load();
        entry.load_validity = validity.as_ref().map_or(0, |cell| cell.address());
        if let Lookup::Data(resolved) = lookup {
            entry.load_action = if resolved.hops == 0 {
                PropertyLoadAction::OwnData
            } else {
                PropertyLoadAction::InheritedData
            };
            entry.load_slot = resolved.hit.slot;

            entry.load_writable = resolved.is_writable;
            entry.holder_shape = resolved.hit.shape;
            entry.holder_root = resolved.holder_root;
            if resolved.hops == 0 && resolved.is_writable {
                let Some(owner) = object::field_type::observer_owner(
                    heap,
                    resolved.hit.shape,
                    u32::from(resolved.hit.slot),
                ) else {
                    entry.store_action = PropertyStoreAction::Unknown;
                    entry.store_owner = object::ShapeHandle::null();
                    entry.store_receiver = object::ShapeHandle::null();
                    self.update_owners(index, |owners| {
                        owners.store = None;
                        owners.load = validity;
                    });
                    self.publish(index, entry);
                    return;
                };
                entry.store_action = PropertyStoreAction::OwnWritable;
                entry.store_slot = resolved.hit.slot;

                entry.target_shape = object::ShapeHandle::null();
                entry.store_guard = 0;
                entry.store_owner = owner;
                entry.store_receiver = resolved.hit.shape;
                self.update_owners(index, |owners| owners.store = None);
            }
        } else if matches!(lookup, Lookup::Absent(_)) {
            entry.load_action = PropertyLoadAction::NonExistent;
        } else {
            entry.load_action = PropertyLoadAction::Unresolvable;
        }
        self.update_owners(index, |owners| owners.load = validity);
        self.publish(index, entry);
    }

    /// Publish the existing own-data hit of a committed writable store program.
    /// The program's constructor already proved the data descriptor writable;
    /// immutable shape identity makes its load and overwrite facts compatible.
    pub(crate) fn record_own_store(&self, store: &crate::property_ic::OwnFieldStore) {
        let (hit, owner) = store.shared_action();
        if hit.atom_id == AtomId::NONE {
            return;
        }
        let index = self.record_way(hit.shape_id, hit.atom_id);
        self.take_owners(index);
        let mut entry = PropertyActionEntry {
            receiver_shape_id: hit.shape_id,
            atom: hit.atom_id,
            load_action: PropertyLoadAction::OwnData,
            store_action: PropertyStoreAction::OwnWritable,
            load_slot: hit.slot,
            store_slot: hit.slot,
            load_writable: true,
            holder_shape: hit.shape,
            store_owner: owner,
            store_receiver: hit.shape,
            ..PropertyActionEntry::EMPTY
        };
        // The receiver's shape fixes its state: a shape whose stores the
        // runtime owns keeps the load fact alone.
        if !stores_in_place(object::shape_body::state_of(hit.shape)) {
            entry.store_action = PropertyStoreAction::Unknown;
            entry.store_slot = 0;
            entry.store_owner = object::ShapeHandle::null();
            entry.store_receiver = object::ShapeHandle::null();
        }

        self.publish(index, entry);
    }

    /// Merge a committed add sample into its original key, retaining any load.
    pub(crate) fn record_store(
        &self,
        heap: &otter_gc::GcHeap,
        transition: object::StorePropertyTransition,
    ) {
        if transition.atom_id == AtomId::NONE {
            return;
        }
        let target = transition.target.shape();
        if !target.is_null() {
            let parent = object::shape_body::parent_of(target);
            if parent.is_null() || object::shape_body::id_of(parent) != transition.from_shape_id {
                return;
            }
            // The source shape fixes its state: only an extensible shape
            // whose stores stay in place appends through the table.
            let state = object::shape_body::state_of(parent);
            if !stores_in_place(state) || !state.is_extensible() {
                return;
            }
        }
        let owner = if target.is_null() {
            object::ShapeHandle::null()
        } else {
            let Some(owner) =
                object::field_type::observer_owner(heap, target, u32::from(transition.slot))
            else {
                return;
            };
            owner
        };
        let index = self.record_way(transition.from_shape_id, transition.atom_id);
        let mut entry = self.rows()[index].get();
        entry.store_action = PropertyStoreAction::AddOwn;
        entry.store_slot = transition.slot;

        entry.target_shape = target;
        entry.store_owner = owner;
        entry.store_receiver = object::ShapeHandle::null();
        entry.store_guard = match transition.target {
            object::TransitionTarget::Dictionary(id) => id.raw(),
            object::TransitionTarget::Shape(_) => match &transition.kind {
                object::StorePropertyTransitionKind::OwnAdd => 0,
                object::StorePropertyTransitionKind::PrototypeChainMissing { validity }
                | object::StorePropertyTransitionKind::PrototypeWritableData { validity } => {
                    validity.address() as u64
                }
            },
        };
        self.update_owners(index, |owners| owners.store = Some(transition.kind));
        self.publish(index, entry);
    }

    /// Replay only the selected store action, preserving a matched refusal.
    pub(crate) fn replay_store(
        obj: JsObject,
        heap: &mut otter_gc::GcHeap,
        key: AtomizedPropertyKey<'_>,
        value: &crate::Value,
    ) -> Result<Option<PropertyStoreAction>, otter_gc::OutOfMemory> {
        if object::state(obj, heap).is_prototype() {
            return Ok(None);
        }
        let cache = &crate::gc_trace::HeapRoots::of(heap).cached.property_cache;
        let Some((index, entry)) = cache.entry_for(obj, heap, key) else {
            return Ok(None);
        };
        match entry.store_action {
            PropertyStoreAction::OwnWritable => {
                // entry_for matched the immutable receiver shape and key.
                // Only the physical location needs deriving from the shared
                // table's logical slot. Its owner is already known.
                let field =
                    object::field_location(entry.store_receiver, u32::from(entry.store_slot));
                object::store_cached_field(obj, heap, field, entry.store_owner, *value);
                Ok(Some(PropertyStoreAction::OwnWritable))
            }
            PropertyStoreAction::AddOwn => {
                // No proof borrow crosses the allocating replay/weak sweep.
                let Some(kind) = cache.store_owner(index) else {
                    return Ok(None);
                };
                let target = if entry.target_shape.is_null() {
                    object::TransitionTarget::Dictionary(ShapeId::from_raw(entry.store_guard))
                } else {
                    object::TransitionTarget::Shape(entry.target_shape)
                };
                object::StorePropertyTransition {
                    from_shape_id: entry.receiver_shape_id,
                    atom_id: entry.atom,
                    target,
                    kind,
                    slot: entry.store_slot,
                }
                .commit(obj, heap, key, *value)
                .map(|result| result.map(|()| PropertyStoreAction::AddOwn))
            }
            PropertyStoreAction::Unknown => Ok(None),
        }
    }

    /// The full collection's weak pass: clear every load fact whose holder
    /// shape or holder root the marking left unreached, before the sweep frees
    /// those cells, without retiring a separately retained store.
    ///
    /// Liveness is read per reference from the mark bits, not from the shape
    /// id registry: heap-only producers (prototype-state and other state
    /// variants) create holder shapes that no id table names, and their death
    /// must still clear the weak word before its cell can be reused.
    pub(crate) fn sweep_dead_holders(&self, heap: &otter_gc::GcHeap) {
        let dead = |shape: object::ShapeHandle| !shape.is_null() && !heap.is_marked(shape.raw());
        let Some(entries) = self.entries.get() else {
            return;
        };
        for (index, way) in entries.iter().enumerate() {
            let mut entry = way.get();
            if dead(entry.store_receiver) || dead(entry.store_owner) {
                way.set(PropertyActionEntry::EMPTY);
                self.take_owners(index);
                continue;
            }
            if dead(entry.holder_shape) || dead(entry.holder_root) {
                entry.clear_load();
                if entry.store_action == PropertyStoreAction::Unknown {
                    entry = PropertyActionEntry::EMPTY;
                }
                way.set(entry);
                self.update_owners(index, |owners| owners.load = None);
            }
        }
    }

    /// Report pinned append children by value, never as writable storage.
    pub(crate) fn mark_targets(&self, mark: &mut dyn FnMut(otter_gc::GcEdge)) {
        let Some(entries) = self.entries.get() else {
            return;
        };
        // Every append retains its replay kind, even an unconditional own
        // add. Own overwrites and loads have no child to trace.
        for (&index, owners) in self.owners.borrow().iter() {
            if owners.store.is_none() {
                continue;
            }
            if let Some(edge) =
                otter_gc::GcEdge::from_gc(entries[index as usize].get().target_shape)
            {
                mark(edge);
            }
        }
    }
}

impl crate::Interpreter {
    /// Data probes leave accessor invocation to their caller.
    #[must_use]
    pub(crate) fn resolve_property_load(
        &self,
        obj: JsObject,
        key: AtomizedPropertyKey<'_>,
    ) -> PropertyLoad {
        Self::data_load(self.resolve_slot(obj, key))
    }

    fn data_load(lookup: Lookup) -> PropertyLoad {
        match lookup {
            Lookup::Data(data) => PropertyLoad::Data(data),
            Lookup::Absent(proof) => PropertyLoad::Absent(proof),
            _ => PropertyLoad::Other,
        }
    }

    /// A shared-table miss has one descriptor resolution. Site installation
    /// and the current read consume that very same answer.
    pub(crate) fn resolve_slot(&self, obj: JsObject, key: AtomizedPropertyKey<'_>) -> Lookup {
        let heap = &self.gc_heap;
        if key.atom().id() == AtomId::NONE {
            return match cache_ir::resolve_atom(obj, heap, key) {
                Lookup::Absent(_) => Lookup::Unknown,
                result => result,
            };
        }
        if object::state(obj, heap).is_dictionary() {
            return self.resolve_dictionary_load(obj, key);
        }
        let table = &self.cached_roots().property_cache;
        match table.probe_load(obj, heap, key) {
            PropertyProbe::Resolved(data) => return Lookup::Data(data),
            PropertyProbe::Absent(proof) => return Lookup::Absent(proof),
            PropertyProbe::Unresolvable => return Lookup::Unknown,
            PropertyProbe::Unknown => {}
        }
        let result = cache_ir::resolve_atom(obj, heap, key);
        if !matches!(
            result,
            Lookup::Unknown | Lookup::Resume { .. } | Lookup::Uncached(_)
        ) {
            self.shape_runtime
                .register_shape(heap, object::shape(obj, heap));
        }
        self.register_load_holder(&result);
        table.record_load(obj, heap, key, &result);
        result
    }

    fn register_load_holder(&self, result: &Lookup) {
        let root = match result {
            Lookup::Data(data) if !data.holder_root.is_null() => data.holder_root,
            Lookup::Accessor(accessor) => accessor.holder_root,
            _ => return,
        };
        self.shape_runtime.register_shape(&self.gc_heap, root);
    }

    /// [`Self::resolve_property_load`], giving the receiver's chain its hidden
    /// classes (MakePrototypesFast) and resolving once more when a
    /// dictionary-mode prototype on it left the load unanswered: a cache
    /// names no such prototype, so it would resolve by name on every access.
    /// The preparation allocates; `obj` is rooted and refreshed.
    pub(crate) fn resolve_property_load_preparing(
        &mut self,
        obj: &mut JsObject,
        key: AtomizedPropertyKey<'_>,
    ) -> PropertyLoad {
        Self::data_load(self.resolve_slot_preparing(obj, key))
    }

    fn resolve_slot_preparing(
        &mut self,
        obj: &mut JsObject,
        key: AtomizedPropertyKey<'_>,
    ) -> Lookup {
        let lookup = self.resolve_slot(*obj, key);
        if !matches!(lookup, Lookup::Unknown | Lookup::Resume { .. })
            || !object::chain_has_describable_dictionary_prototype(*obj, &self.gc_heap)
        {
            return lookup;
        }
        self.make_prototypes_fast(obj);
        self.resolve_slot(*obj, key)
    }

    /// Compiled spread calls only accept a data target from their property probe.
    pub(crate) fn resolve_method_ic<'a>(
        &mut self,
        mut obj: JsObject,
        slot: crate::feedback::PropertyFeedbackSlot<'_>,
        key: impl FnOnce() -> Option<AtomizedPropertyKey<'a>>,
    ) -> Option<crate::Value> {
        if let Some(hit) = slot.native().probe_load_hit(obj, &self.gc_heap) {
            slot.record_hit();
            return hit.value();
        }
        let key = key()?;
        let train = !slot.is_megamorphic();
        if train {
            slot.record_miss();
        }
        let lookup = self.resolve_slot_preparing(&mut obj, key);
        if train {
            self.install_load(slot, obj, key, Projection::Receiver, &lookup);
        }
        lookup.into_load_hit().ok()?.value()
    }

    /// A dictionary receiver always checks its own table. Only the answer
    /// past that table belongs to its shape and may be shared.
    ///
    /// An own hit reports a non-writable slot: a dictionary slot changes
    /// through the key table's write path, which honours the compiled proofs
    /// that watch it.
    fn resolve_dictionary_load(&self, obj: JsObject, key: AtomizedPropertyKey<'_>) -> Lookup {
        let heap = &self.gc_heap;
        if key.symbol_handle().is_some() || object::state(obj, heap).is_opaque() {
            return Lookup::Unknown;
        }
        if let Some(mut own) = cache_ir::resolve_own(object::lookup_own_atom(obj, heap, key)) {
            if let Lookup::Data(data) = &mut own {
                data.is_writable = false;
            }
            return own;
        }
        self.cached_roots()
            .property_cache
            .probe_dictionary_chain(obj, heap, key)
            .unwrap_or_else(|| {
                let chain = self.dictionary_chain(obj, key);
                self.cached_roots()
                    .property_cache
                    .record_dictionary_chain(obj, heap, key, &chain);
                chain
            })
    }

    /// What the chain past the dictionary-mode `obj` answers for `key`,
    /// whatever `obj`'s own table holds: every receiver of its dictionary
    /// shape shares the prototype, so one site entry serves them all.
    pub(crate) fn dictionary_chain(&self, obj: JsObject, key: AtomizedPropertyKey<'_>) -> Lookup {
        let heap = &self.gc_heap;
        if key.symbol_handle().is_some() || key.atom().id() == AtomId::NONE {
            return Lookup::Unknown;
        }
        let chain = cache_ir::resolve_chain(obj, heap, key);
        self.register_load_holder(&chain);
        chain
    }

    /// A published load uses the same descriptor to install a handler and
    /// deliver the current value. An array expando uses own-only lookup.
    pub(crate) fn resolve_site_property(
        &self,
        slot: crate::feedback::PropertyFeedbackSlot<'_>,
        start: JsObject,
        key: AtomizedPropertyKey<'_>,
        projection: Projection,
    ) -> Lookup {
        let lookup = self.resolve_slot(start, key);
        if !slot.is_megamorphic() {
            self.install_load(slot, start, key, projection, &lookup);
        }
        lookup
    }

    fn install_load(
        &self,
        slot: crate::feedback::PropertyFeedbackSlot<'_>,
        start: JsObject,
        key: AtomizedPropertyKey<'_>,
        projection: Projection,
        lookup: &Lookup,
    ) {
        let heap = &self.gc_heap;
        let shape = object::keyed_shape(start, heap);
        let handler = if object::state(start, heap).is_dictionary() {
            // Only inherited answers describe the chain. An own hit can
            // train a table probe without looking past the shadowing entry.
            IcHandler::load_dictionary(object::shape(start, heap), key.atom().id(), lookup)
        } else {
            match lookup {
                Lookup::Data(data) => IcHandler::load_resolved(shape, data),
                Lookup::Absent(proof) => IcHandler::load_nonexistent(shape, proof.clone()),
                Lookup::OwnAccessor {
                    hit,
                    getter: Some(_),
                    ..
                } => IcHandler::load_own_accessor(shape, hit),
                Lookup::Accessor(accessor) => {
                    let Some(getter) = accessor.getter else {
                        return;
                    };
                    if projection == Projection::TypedArrayStart
                        && crate::bootstrap_typed_array::is_intrinsic_length_getter(getter, heap)
                    {
                        IcHandler::load_typed_array_length(shape, accessor)
                    } else {
                        IcHandler::load_inherited_accessor(shape, accessor)
                    }
                }
                _ => None,
            }
        };
        if let Some(handler) = handler.and_then(|h| h.projected(projection)) {
            slot.install(handler);
        }
    }

    /// Getter-only request from a compiled miss after its data probe.
    pub(crate) fn cache_inherited_getter(
        &self,
        slot: crate::feedback::PropertyFeedbackSlot<'_>,
        start: JsObject,
        key: AtomizedPropertyKey<'_>,
        projection: Projection,
    ) -> Option<crate::Value> {
        let lookup = cache_ir::resolve_atom(start, &self.gc_heap, key);
        let getter = match &lookup {
            Lookup::OwnAccessor { getter, .. } => (*getter)?,
            Lookup::Accessor(accessor) => accessor.getter?,
            _ => return None,
        };
        if !slot.is_megamorphic() {
            self.install_load(slot, start, key, projection, &lookup);
        }
        Some(getter)
    }

    /// Commit an ordinary own-field miss and publish its shared action.
    /// The caller has ruled out exotic receiver semantics. A keyed runtime
    /// operation may have no local site. Refusal never changes the receiver.
    pub(crate) fn try_store_existing_field(
        &mut self,
        obj: JsObject,
        key: AtomizedPropertyKey<'_>,
        value: crate::Value,
        site: Option<crate::feedback::PropertyFeedbackSlot<'_>>,
    ) -> bool {
        let Some(store) =
            crate::property_ic::OwnFieldStore::commit(obj, &mut self.gc_heap, key, value)
        else {
            return false;
        };
        self.publish_field_store(store, site);
        true
    }

    pub(crate) fn publish_field_store(
        &self,
        store: crate::property_ic::OwnFieldStore,
        site: Option<crate::feedback::PropertyFeedbackSlot<'_>>,
    ) {
        self.cached_roots().property_cache.record_own_store(&store);
        if let Some(site) = site
            && !site.is_megamorphic()
        {
            site.install(store.into_handler());
        }
    }

    /// The `[[Prototype]]` a closure's own-property bag takes for the
    /// function's `[[Prototype]]` `prototype`. A closure with a bag or a class
    /// stands for itself by its bag or statics, so a re-parented constructor's
    /// lookup is one chain of ordinary objects the property caches walk; the
    /// keys a function synthesizes (`name`, `length`, `prototype`, `caller`,
    /// `arguments`) never resolve along it. Any other value is itself.
    pub(crate) fn function_lookup_parent(&self, prototype: crate::Value) -> crate::Value {
        if let Some(closure) = prototype.as_closure(&self.gc_heap) {
            return closure
                .own_props(&self.gc_heap)
                .map_or(prototype, crate::Value::object);
        }
        if let Some(class) = prototype.as_class_constructor() {
            return crate::Value::object(class.statics(&self.gc_heap));
        }
        prototype
    }

    /// The property bag a closure, native function or class constructor (its
    /// statics) keeps its own named properties in, when present and in the
    /// default realm (for a native, with no `[[Prototype]]` override).
    fn function_bag(&self, receiver: crate::Value) -> Option<JsObject> {
        if self.active_realm_id != 0 {
            return None;
        }
        if let Some(native) = receiver.as_native_function() {
            return (!native.has_prototype_override(&self.gc_heap))
                .then(|| native.own_properties_bag(&self.gc_heap))
                .filter(|bag| !bag.is_null());
        }
        if let Some(class) = receiver.as_class_constructor() {
            return Some(class.statics(&self.gc_heap));
        }
        // A closure's bag mirrors its [[Prototype]], override or not.
        receiver.as_closure(&self.gc_heap)?.own_props(&self.gc_heap)
    }

    /// The object a named lookup on `receiver` starts at, whatever the key,
    /// or `None` when the receiver's own lookup is not a bag or array.
    fn lookup_start_object(&self, receiver: crate::Value) -> Option<JsObject> {
        if let Some(array) = receiver.as_array() {
            return if crate::array::is_ordinary_dense(array, &self.gc_heap) {
                self.default_array_prototype()
            } else {
                None
            };
        }
        if let Some(start) = self.exotic_lookup_start(receiver) {
            return start;
        }
        if self.active_realm_id != 0 {
            return None;
        }
        if let Some(native) = receiver.as_native_function() {
            return (!native.has_prototype_override(&self.gc_heap))
                .then(|| native.own_properties_bag(&self.gc_heap));
        }
        if let Some(class) = receiver.as_class_constructor() {
            return Some(class.statics(&self.gc_heap));
        }
        let closure = receiver.as_closure(&self.gc_heap)?;
        // A closure's bag mirrors its [[Prototype]], override or not.
        if let Some(bag) = closure.own_props(&self.gc_heap) {
            return Some(bag);
        }
        // A closure without an own-property bag owns only its virtual
        // `name`, `length` and `prototype`, which admission refuses: every
        // other key starts at the `%Function.prototype%` an ordinary kind
        // inherits from.
        (closure.named_lookup(&self.gc_heap) == crate::closure::CLOSURE_LOOKUP_ORDINARY)
            .then(|| self.function_prototype_object().ok())
            .flatten()
    }

    /// The lookup start of a bag-backed exotic receiver: `Some(None)` while
    /// its expando bag or a non-object prototype makes it own its lookup,
    /// `None` when the receiver is no such exotic.
    #[allow(clippy::option_option)]
    fn exotic_lookup_start(&self, receiver: crate::Value) -> Option<Option<JsObject>> {
        use crate::collections;
        use crate::realm_intrinsics::Intrinsic;
        let heap = &self.gc_heap;
        let (expando, prototype, intrinsic) = if let Some(map) = receiver.as_map() {
            (
                collections::map_expando(map, heap),
                collections::map_prototype_override(map, heap),
                Intrinsic::MapPrototype,
            )
        } else if let Some(set) = receiver.as_set() {
            (
                collections::set_expando(set, heap),
                collections::set_prototype_override(set, heap),
                Intrinsic::SetPrototype,
            )
        } else if let Some(map) = receiver.as_weak_map() {
            (
                collections::weak_map_expando(map, heap),
                collections::weak_map_prototype_override(map, heap),
                Intrinsic::WeakMapPrototype,
            )
        } else if let Some(set) = receiver.as_weak_set() {
            (
                collections::weak_set_expando(set, heap),
                collections::weak_set_prototype_override(set, heap),
                Intrinsic::WeakSetPrototype,
            )
        } else if let Some(view) = receiver.as_data_view() {
            (
                view.expando(heap),
                view.custom_proto(heap),
                Intrinsic::DataViewPrototype,
            )
        } else if let Some(buffer) = receiver.as_array_buffer() {
            let intrinsic = if buffer.is_shared() {
                Intrinsic::SharedArrayBufferPrototype
            } else {
                Intrinsic::ArrayBufferPrototype
            };
            (buffer.expando(heap), buffer.custom_proto(heap), intrinsic)
        } else if let Some(array) = receiver.as_typed_array(heap) {
            (
                array.expando(heap),
                array.custom_proto(heap),
                Intrinsic::typed_array_prototype(array.kind()),
            )
        } else if let Some(promise) = receiver.as_promise() {
            (
                promise.expando(heap),
                promise.prototype_override(heap),
                Intrinsic::PromisePrototype,
            )
        } else {
            let regexp = receiver.as_regexp()?;
            (
                regexp.expando(heap),
                regexp.prototype_override(heap),
                Intrinsic::RegExpPrototype,
            )
        };
        if expando.is_some() {
            return Some(None);
        }
        Some(match prototype {
            Some(prototype) => prototype.as_object(),
            None => self.realm_intrinsics().get(intrinsic),
        })
    }

    /// `start` as the lookup start of `key` on `receiver`, once the key is
    /// one the receiver does not synthesize and a function's bag mirrors its
    /// prototype.
    fn prepare_lookup_start(
        &mut self,
        receiver: crate::Value,
        mut start: JsObject,
    ) -> Option<JsObject> {
        if receiver.is_class_constructor() {
            // Re-seating the statics on their [[Prototype]] after the class
            // body defined members leaves them a dictionary; the first miss
            // gives them a hidden class, as a native's bag gets one.
            if object::state(start, &self.gc_heap).is_dictionary() {
                self.migrate_slow_to_fast(&mut start);
            }
            return Some(start);
        }
        if receiver.as_native_function().is_none() && receiver.as_closure(&self.gc_heap).is_none() {
            return Some(start);
        }
        let native = receiver.as_native_function().is_some();
        let bagless = receiver
            .as_closure(&self.gc_heap)
            .is_some_and(|closure| closure.own_props(&self.gc_heap).is_none());
        if bagless {
            // The lookup already starts at the inherited prototype.
            return Some(start);
        }
        let prototype = self.get_prototype_for_op(&receiver).ok()?;
        let prototype = if native {
            prototype
        } else {
            self.function_lookup_parent(prototype)
        };
        let mirrored = match object::prototype_value(start, &self.gc_heap) {
            Some(bag_prototype) => bag_prototype == prototype,
            None => prototype.is_null(),
        };
        if !mirrored {
            let prototype = prototype.as_object().filter(|_| native)?;
            if !object::set_prototype(&mut start, &mut self.gc_heap, Some(prototype)).ok()? {
                return None;
            }
        }
        // A native's first miss, or a closure's bag re-seated on a new
        // [[Prototype]] with properties in it, leaves a dictionary.
        if object::state(start, &self.gc_heap).is_dictionary() {
            self.migrate_slow_to_fast(&mut start);
        }
        Some(start)
    }

    /// Cache update for an ordinary receiver that missed its site: install
    /// the handler of the resolved data slot, or of a key the receiver and
    /// its whole chain lack; a dictionary-mode receiver gets its shape's
    /// table-then-chain handler. Neither allocates nor runs code.
    pub(crate) fn update_load_ic(
        &self,
        slot: crate::feedback::PropertyFeedbackSlot<'_>,
        obj: JsObject,
        key: AtomizedPropertyKey<'_>,
        load: &PropertyLoad,
    ) {
        if slot.is_megamorphic() {
            return;
        }
        if object::state(obj, &self.gc_heap).is_dictionary() {
            let chain = match load {
                PropertyLoad::Data(data) if data.hops != 0 => Lookup::Data(data.clone()),
                PropertyLoad::Absent(proof) => Lookup::Absent(proof.clone()),
                _ => Lookup::Unknown,
            };
            if let Some(handler) = IcHandler::load_dictionary(
                object::shape(obj, &self.gc_heap),
                key.atom().id(),
                &chain,
            ) {
                slot.install(handler);
            }
            return;
        }
        let shape = object::keyed_shape(obj, &self.gc_heap);
        let handler = match load {
            PropertyLoad::Data(resolved) => {
                crate::property_ic::IcHandler::load_resolved(shape, resolved)
            }
            PropertyLoad::Absent(proof) => {
                crate::property_ic::IcHandler::load_nonexistent(shape, proof.clone())
            }
            PropertyLoad::Other => None,
        };
        if let Some(handler) = handler {
            slot.install(handler);
        }
    }
}

#[cfg(test)]
mod tests;
