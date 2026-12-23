//! Runtime iterator-state machine.
//!
//! Each `Op::GetIterator` produces an [`IteratorHandle`] pointing at
//! one of these states; every `Op::IteratorNext` advances the state
//! by one step. Built-in iterators (Array / String / Map / Set /
//! RegExp-String) plus the iterator-helpers proposal wrappers (map /
//! filter / take / drop / flatMap / chunks / windows) share this enum
//! so the dispatcher can drive every shape with one opcode.
//!
//! # Contents
//! - [`IteratorState`] — variant enum, one variant per iterator
//!   shape.
//! - [`ArrayIterKind`] / [`MapIteratorKind`] / [`SetIteratorKind`] —
//!   yield-shape discriminators for the Array/Map/Set methods.
//! - [`BuiltinIteratorOrigin`] — prototype-routing tag used by
//!   `[[GetPrototypeOf]]` so each kind exposes its spec-mandated
//!   `@@toStringTag`.
//! - [`ITERATOR_STATE_TYPE_TAG`] — GC body type tag (distinct from
//!   `BOUND_FUNCTION_BODY_TYPE_TAG` so the eight-byte tagged
//!   [`crate::Value`] family-dispatch can disambiguate them).
//!
//! - Realm-local iterator prototype roots shared by bootstrap, collection
//!   and snapshot traversal.
//!
//! # Invariants
//! - Each iterator owns its prototype override and property bag independently
//!   of state transitions. Both edges participate in every strong trace.
//! - Writes to an existing iterator must notify the generational barrier.
//!
//! # See also
//! - <https://tc39.es/ecma262/#sec-iterator-objects>
//! - <https://tc39.es/proposal-iterator-helpers/>

#![forbid(unsafe_code)]

use crate::Value;
use crate::array::JsArray;
use crate::binary::typed_array::JsTypedArray;
use crate::collections::{JsMap, JsSet};
use crate::string::JsString;

/// Reserved [`otter_gc::Traceable::TYPE_TAG`] for [`IteratorState`].
///
/// Previously shared `0x1c` with
/// [`crate::BOUND_FUNCTION_BODY_TYPE_TAG`]. The collision is fatal
/// once the eight-byte tagged [`crate::value::Value`] dispatches
/// through [`otter_gc::raw::RawGc::checked_cast`] — both bodies live
/// in the `TAG_PTR_FUNCTION` family, and a shared tag would let an
/// iterator handle masquerade as a bound function. Bumped to a fresh
/// value here.
pub const ITERATOR_STATE_TYPE_TAG: u8 = 0x24;

/// Heap-shared iterator state handle.
pub type IteratorHandle = otter_gc::Gc<IteratorBody>;

/// GC body of an iterator value: its map word, then its state.
#[derive(Debug)]
#[repr(C)]
pub struct IteratorBody {
    /// Map word: this value cell's type, at body offset 0.
    map: otter_gc::cell_map::TypeMap<ITERATOR_STATE_TYPE_TAG>,
    /// What the iterator walks and how far it got.
    pub state: IteratorState,
    // Undefined selects the default prototype; null is an explicit override.
    prototype: Value,
    properties: Value,
}

impl IteratorBody {
    /// A fresh iterator body over `state`.
    #[must_use]
    pub fn new(state: IteratorState, prototype: Option<Value>) -> Self {
        Self {
            map: otter_gc::cell_map::TypeMap::NEW,
            state,
            prototype: prototype.unwrap_or_else(Value::undefined),
            properties: Value::undefined(),
        }
    }

    pub(crate) fn visit_function_ids(&self, visitor: &mut dyn FnMut(u32)) {
        crate::code_liveness::visit_value(&self.prototype, visitor);
        self.state.visit_function_ids(visitor);
    }

    pub(crate) fn prototype(&self) -> Option<Value> {
        (!self.prototype.is_undefined()).then_some(self.prototype)
    }

    pub(crate) fn properties(&self) -> Option<crate::JsObject> {
        self.properties.as_object()
    }

    pub(crate) fn set_prototype(heap: &mut otter_gc::GcHeap, owner: IteratorHandle, proto: Value) {
        heap.with_payload(owner, |body| body.prototype = proto);
        heap.record_write(owner, &proto);
    }

    pub(crate) fn set_properties(
        heap: &mut otter_gc::GcHeap,
        owner: IteratorHandle,
        bag: crate::JsObject,
    ) {
        heap.with_payload(owner, |body| body.properties = Value::object(bag));
        heap.record_write(owner, &bag);
    }

    fn trace_properties(&mut self, visitor: &mut otter_gc::raw::SlotVisitor<'_>) {
        self.prototype.trace_value_slot_mut(visitor);
        self.properties.trace_value_slot_mut(visitor);
    }
}

impl std::ops::Deref for IteratorBody {
    type Target = IteratorState;

    fn deref(&self) -> &IteratorState {
        &self.state
    }
}

impl std::ops::DerefMut for IteratorBody {
    fn deref_mut(&mut self) -> &mut IteratorState {
        &mut self.state
    }
}

const _: () = assert!(std::mem::offset_of!(IteratorBody, map) == 0);

impl otter_gc::SafeTraceable for IteratorBody {
    const TYPE_TAG: u8 = ITERATOR_STATE_TYPE_TAG;
    const MAP_WORD: otter_gc::cell_map::MapWord =
        otter_gc::cell_map::MapWord::of_type(ITERATOR_STATE_TYPE_TAG);

    fn trace_slots_safe(&mut self, visitor: &mut otter_gc::raw::SlotVisitor<'_>) {
        self.trace_properties(visitor);
        self.state.trace_slots_safe(visitor);
    }

    fn trace_remembered_slots_safe(&mut self, visitor: &mut otter_gc::raw::SlotVisitor<'_>) {
        self.trace_properties(visitor);
        self.state.trace_remembered_slots_safe(visitor);
    }

    fn trace_pending_slots_safe(&mut self, visitor: &mut otter_gc::raw::SlotVisitor<'_>) {
        self.trace_properties(visitor);
        self.state.trace_pending_slots_safe(visitor);
    }

    fn trace_ephemeron_slots_safe(&mut self, visitor: &mut otter_gc::trace::EphemeronVisitor<'_>) {
        self.state.trace_ephemeron_slots_safe(visitor);
    }
}

/// Kind discriminator for `Array.prototype.{values, keys, entries}`
/// iterators, matching `CreateArrayIterator(O, kind)` per §23.1.5.1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArrayIterKind {
    /// `values()` — yields each element.
    Value,
    /// `keys()` — yields the numeric index.
    Key,
    /// `entries()` — yields a fresh `[index, value]` Array.
    Entry,
}

/// Kind discriminator for `Map.prototype.{keys, values, entries}`
/// iterators, matching `CreateMapIterator(map, kind)` per §24.1.5.1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MapIteratorKind {
    /// `keys()` — yields each map key.
    Key,
    /// `values()` — yields each map value.
    Value,
    /// `entries()` / `@@iterator` — yields `[key, value]` Arrays.
    Entry,
}

/// Kind discriminator for `Set.prototype.{values, entries}` iterators,
/// matching `CreateSetIterator(set, kind)` per §24.2.5.1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetIteratorKind {
    /// `values()` / `keys()` / `@@iterator` — yields each set value.
    Value,
    /// `entries()` — yields `[value, value]` Arrays.
    Entry,
}

/// Origin of a built-in iterator. Used to route `[[GetPrototypeOf]]`
/// to the correct per-kind iterator prototype.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BuiltinIteratorOrigin {
    /// `%ArrayIteratorPrototype%`.
    #[default]
    Array,
    /// `%MapIteratorPrototype%`.
    Map,
    /// `%SetIteratorPrototype%`.
    Set,
    /// `%StringIteratorPrototype%`.
    String,
    /// `%RegExpStringIteratorPrototype%`.
    RegExpString,
    /// `%IteratorHelperPrototype%` — §27.1.2.1.
    Helper,
    /// `%WrapForValidIteratorPrototype%` — §27.1.3.2.
    WrapForValidIterator,
}

/// One order for the active realm, parked realms and heap images.
#[derive(Clone, Debug)]
pub(crate) struct IteratorPrototypes([crate::gc_trace::RootCell<crate::JsObject>; Self::COUNT]);

impl IteratorPrototypes {
    pub(crate) const COUNT: usize = 7;

    pub(crate) fn new(objects: [crate::JsObject; Self::COUNT]) -> Self {
        Self(objects.map(crate::gc_trace::RootCell::new))
    }

    pub(crate) fn get(&self, origin: BuiltinIteratorOrigin) -> Option<crate::JsObject> {
        let handle = self.0[origin as usize].get();
        (!handle.is_null()).then_some(handle)
    }

    pub(crate) fn trace(&self, visitor: &mut crate::gc_trace::GcRootVisitor<'_>) {
        for slot in &self.0 {
            if !slot.get().is_null() {
                slot.trace_handle(visitor);
            }
        }
    }

    pub(crate) fn snapshot(&self) -> [otter_gc::raw::RawGc; Self::COUNT] {
        self.0.each_ref().map(|slot| slot.get().raw())
    }
}

impl Default for IteratorPrototypes {
    fn default() -> Self {
        Self::new([crate::JsObject::null(); Self::COUNT])
    }
}

/// Runtime state for iterator handles driven via `Op::IteratorNext`.
/// Covers both built-in array / string iterators and the lazy
/// iterator-helpers wrappers per the proposal.
#[derive(Debug, otter_macros::Pelt)]
#[pelt(tag = ITERATOR_STATE_TYPE_TAG)]
pub enum IteratorState {
    /// Walks `array`'s dense storage in insertion order.
    Array {
        /// Backing array — held by `JsArray`'s GC handle so mutation
        /// through the original handle is observable.
        array: JsArray,
        /// Next element index to read. Compared against the array's
        /// `len()` at every step so resizing the array during
        /// iteration is observed correctly.
        #[pelt(skip)]
        index: usize,
        /// Per-kind iterator origin. Map / Set / String iterators
        /// reuse the dense-array snapshot shape but inherit from
        /// distinct realm prototypes (§23.1.5 / §24.1.5 / §24.2.5 /
        /// §22.1.5) carrying their kind-specific `@@toStringTag`.
        #[pelt(skip)]
        origin: BuiltinIteratorOrigin,
    },
    /// Walks `array` yielding only its numeric indices —
    /// `Array.prototype.keys()` per §23.1.3.18.
    ArrayKey {
        /// Backing array.
        array: JsArray,
        /// Next index to yield.
        #[pelt(skip)]
        index: usize,
    },
    /// Walks `array` yielding `[index, value]` pairs per §23.1.3.7
    /// `Array.prototype.entries()`.
    ArrayEntry {
        /// Backing array.
        array: JsArray,
        /// Next index to yield.
        #[pelt(skip)]
        index: usize,
    },
    /// Live walk over a generic array-like object (e.g. an `arguments`
    /// object) per §23.1.5.1 `CreateArrayIterator(O, kind)`. Reads
    /// `LengthOfArrayLike(O)` and `Get(O, index)` on every step so a
    /// `length` / element mutation during iteration is observed —
    /// unlike the dense `Array` states, whose backing handle already
    /// reflects mutation, this holds an arbitrary object.
    ArrayLike {
        /// Backing array-like object (traced live).
        object: Value,
        /// Next index to read.
        #[pelt(skip)]
        index: usize,
        /// Yield shape (values / keys / entries).
        #[pelt(skip)]
        kind: ArrayIterKind,
    },
    /// Live walk over a TypedArray's elements per §23.2.5.1
    /// `CreateArrayIterator(O, kind)`. Unlike the Array snapshot
    /// states, this reads `typed_array[index]` on every step so
    /// element mutations during iteration are observed, and reports
    /// `done` when the backing buffer is detached.
    TypedArray {
        /// Backing typed array (traced live).
        #[pelt(via = crate::binary::typed_array::JsTypedArray::trace_value_slots)]
        typed_array: JsTypedArray,
        /// Next element index to read.
        #[pelt(skip)]
        index: usize,
        /// Yield shape (values / keys / entries).
        #[pelt(skip)]
        kind: ArrayIterKind,
    },
    /// Walks `string`'s WTF-16 code units while yielding full
    /// code-point strings; surrogate pairs advance as one item.
    String {
        /// Backing string (traced: a moving collection rewrites it).
        string: JsString,
        /// Next code-unit index.
        #[pelt(skip)]
        index: u32,
    },
    /// Lazy RegExp String Iterator created by
    /// `RegExp.prototype[@@matchAll]` per §22.2.7.2.
    RegExpString {
        /// The cloned matcher object used for iteration.
        matcher: Value,
        /// Input string being matched (traced: a moving collection rewrites it).
        input: JsString,
        /// Whether the matcher has the `g` flag.
        #[pelt(skip)]
        global: bool,
        /// Whether `AdvanceStringIndex` uses Unicode mode (`u`/`v`).
        #[pelt(skip)]
        full_unicode: bool,
        /// Sticky exhaustion flag for repeated `done` results.
        #[pelt(skip)]
        done: bool,
    },
    /// Walks a live `Map` in insertion order.
    MapCollection {
        /// Backing map.
        map: JsMap,
        /// Next live entry index.
        #[pelt(skip)]
        index: usize,
        /// Yield shape.
        #[pelt(skip)]
        kind: MapIteratorKind,
    },
    /// Walks a live `Set` in insertion order.
    SetCollection {
        /// Backing set.
        set: JsSet,
        /// Next live entry index.
        #[pelt(skip)]
        index: usize,
        /// Yield shape.
        #[pelt(skip)]
        kind: SetIteratorKind,
    },
    /// User-defined iterable: the result of calling `obj[@@iterator]()`.
    User {
        /// Iterator object returned by `obj[@@iterator]()`.
        iterator: Value,
        /// §7.4.4 GetIteratorDirect — `next` read once when the
        /// iterator record is created (Iterator.from / iterator
        /// helpers). `None` for paths that defer the lookup to the
        /// first step (for-of `GetIterator`).
        next_method: Option<Value>,
    },
    /// Permanently exhausted iterator. Keeps the origin of the state
    /// it replaced so `[[GetPrototypeOf]]` stays stable across
    /// exhaustion.
    Exhausted {
        /// Prototype-routing origin of the pre-exhaustion state.
        #[pelt(skip)]
        origin: Option<BuiltinIteratorOrigin>,
    },
    /// Lazy `Iterator.prototype.map(fn)` wrapper.
    Map {
        /// Underlying iterator handle.
        source: IteratorHandle,
        /// Per-element mapper. Must be callable.
        mapper: Value,
        /// True while the mapper callback is running. Re-entrant
        /// `.next()` calls on the same helper must throw without
        /// closing the underlying iterator.
        #[pelt(skip)]
        running: bool,
        /// §27.1.4.7 — zero-based counter passed as the mapper's
        /// second argument.
        #[pelt(skip)]
        counter: u64,
    },
    /// Lazy `Iterator.prototype.filter(predicate)` wrapper.
    Filter {
        /// Underlying iterator handle.
        source: IteratorHandle,
        /// Per-element predicate. Must be callable.
        predicate: Value,
        /// True while the predicate callback is running.
        #[pelt(skip)]
        running: bool,
        /// §27.1.4.6 — zero-based counter passed as the predicate's
        /// second argument.
        #[pelt(skip)]
        counter: u64,
    },
    /// Lazy `Iterator.prototype.take(n)` wrapper.
    Take {
        /// Underlying iterator handle.
        source: IteratorHandle,
        /// Steps still allowed before the wrapper reports `done`.
        #[pelt(skip)]
        remaining: u64,
        /// True while a `next()` step is in flight — re-entry from the
        /// underlying iterator throws per §27.5.3.2 GeneratorValidate.
        #[pelt(skip)]
        running: bool,
    },
    /// Lazy `Iterator.prototype.drop(n)` wrapper.
    Drop {
        /// Underlying iterator handle.
        source: IteratorHandle,
        /// Elements still to discard before forwarding kicks in.
        #[pelt(skip)]
        to_drop: u64,
        /// True while a `next()` step is in flight — re-entry from the
        /// underlying iterator throws per §27.5.3.2 GeneratorValidate.
        #[pelt(skip)]
        running: bool,
    },
    /// `Value::Generator` driven through the iterator protocol.
    Generator {
        /// Underlying generator handle.
        #[pelt(via = crate::generator::JsGenerator::trace_value_slots)]
        handle: crate::generator::JsGenerator,
    },
    /// Lazy `Iterator.prototype.flatMap(mapper)` wrapper.
    FlatMap {
        /// Underlying iterator handle.
        source: IteratorHandle,
        /// Per-element mapper. Must be callable.
        mapper: Value,
        /// True while the mapper callback is running.
        #[pelt(skip)]
        running: bool,
        /// Inner iterator currently being drained, when the last
        /// `mapper` call produced an iterable.
        inner: Option<IteratorHandle>,
        /// §27.1.4.5 — zero-based counter passed as the mapper's
        /// second argument.
        #[pelt(skip)]
        counter: u64,
    },
    /// Lazy `Iterator.prototype.chunks(chunkSize)` wrapper.
    Chunks {
        /// Underlying iterator handle.
        source: IteratorHandle,
        /// Elements collected for the chunk still under construction.
        /// Handed out as-is once it reaches `chunk_size` entries (or on
        /// source exhaustion while non-empty), so every yielded chunk is
        /// a distinct Array.
        buffer: JsArray,
        /// Elements per full chunk. Validated to `1..=2**32 - 1` before
        /// the wrapper is built.
        #[pelt(skip)]
        chunk_size: u32,
        /// True while a `next()` step is in flight — re-entry from the
        /// underlying iterator throws per §27.5.3.2 GeneratorValidate.
        #[pelt(skip)]
        running: bool,
    },
    /// Lazy `Iterator.prototype.windows(windowSize, undersized)` wrapper.
    Windows {
        /// Underlying iterator handle.
        source: IteratorHandle,
        /// Sliding window contents. The oldest element is dropped once
        /// the window is full and a further element arrives; each yield
        /// hands out a fresh copy so the retained buffer stays private.
        buffer: JsArray,
        /// Elements per emitted window. Validated to `1..=2**32 - 1`.
        #[pelt(skip)]
        window_size: u32,
        /// `undersized` is `"allow-partial"` — emit the trailing short
        /// window when the source runs dry before the window ever
        /// filled. `"only-full"` emits nothing in that case.
        #[pelt(skip)]
        allow_partial: bool,
        /// True while a `next()` step is in flight.
        #[pelt(skip)]
        running: bool,
    },
    /// Lazy `Iterator.concat(...items)` sequence.
    Concat {
        /// Flat `[iterable, @@iterator method, …]` pairs captured
        /// eagerly by `Iterator.concat`: the methods are read up front,
        /// the iterator objects are opened one at a time on demand.
        sources: JsArray,
        /// Iterator currently being drained, when one is open.
        inner: Option<IteratorHandle>,
        /// Index of the next pair to open, counted in pairs.
        #[pelt(skip)]
        index: usize,
        /// True while a `next()` step is in flight.
        #[pelt(skip)]
        running: bool,
    },
    /// Lazy `Iterator.zip` / `Iterator.zipKeyed` join.
    Zip {
        /// One entry per input iterator. An entry is replaced by `null`
        /// once that iterator reports done — in `"longest"` mode the
        /// remaining ones keep stepping and the null slots pad.
        iters: JsArray,
        /// `"longest"` padding values, one per input. Empty in the
        /// other modes, where it is never read.
        padding: JsArray,
        /// `zipKeyed` result keys, parallel to `iters`. Empty for
        /// `zip`, whose results are Arrays.
        keys: JsArray,
        /// Scratch buffer for the round being assembled. Lives in the
        /// state (rather than a Rust `Vec`) so the collected values stay
        /// traced across the `next` calls that produce them.
        results: JsArray,
        /// What to do when one input runs out before the others.
        #[pelt(skip)]
        mode: ZipMode,
        /// Result shape: `true` builds an object keyed by `keys`,
        /// `false` builds an Array.
        #[pelt(skip)]
        keyed: bool,
        /// Whether `next()` has run at least once. A close from the
        /// suspended-start state completes the helper before forwarding,
        /// so a re-entrant close observes a completed generator rather
        /// than an executing one.
        #[pelt(skip)]
        started: bool,
        /// True while a `next()` step is in flight.
        #[pelt(skip)]
        running: bool,
    },
}

/// `Iterator.zip` / `Iterator.zipKeyed` `mode` option — what happens
/// when the inputs have different lengths.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ZipMode {
    /// Stop as soon as any input is done (the default).
    #[default]
    Shortest,
    /// Keep going until every input is done, padding the finished ones.
    Longest,
    /// Every input must finish on the same step; otherwise `TypeError`.
    Strict,
}

impl IteratorState {
    pub(crate) fn visit_function_ids(&self, visitor: &mut dyn FnMut(u32)) {
        match self {
            Self::ArrayLike { object, .. } => crate::code_liveness::visit_value(object, visitor),
            Self::RegExpString { matcher, .. } => {
                crate::code_liveness::visit_value(matcher, visitor);
            }
            Self::User {
                iterator,
                next_method,
            } => {
                crate::code_liveness::visit_value(iterator, visitor);
                if let Some(value) = next_method {
                    crate::code_liveness::visit_value(value, visitor);
                }
            }
            Self::Map { mapper, .. } | Self::FlatMap { mapper, .. } => {
                crate::code_liveness::visit_value(mapper, visitor);
            }
            Self::Filter { predicate, .. } => {
                crate::code_liveness::visit_value(predicate, visitor);
            }
            Self::Array { .. }
            | Self::ArrayKey { .. }
            | Self::ArrayEntry { .. }
            | Self::TypedArray { .. }
            | Self::String { .. }
            | Self::MapCollection { .. }
            | Self::SetCollection { .. }
            | Self::Exhausted { .. }
            | Self::Take { .. }
            | Self::Drop { .. }
            | Self::Generator { .. }
            | Self::Chunks { .. }
            | Self::Windows { .. }
            | Self::Concat { .. }
            | Self::Zip { .. } => {}
        }
    }

    /// Per-kind iterator-prototype origin for the built-in iterator
    /// variants. Returns `None` for variants whose prototype is
    /// `%IteratorPrototype%` directly (user iterators, helpers,
    /// generators).
    #[must_use]
    pub fn builtin_origin(&self) -> Option<BuiltinIteratorOrigin> {
        match self {
            IteratorState::Array { origin, .. } => Some(*origin),
            IteratorState::ArrayKey { .. }
            | IteratorState::ArrayEntry { .. }
            | IteratorState::ArrayLike { .. }
            | IteratorState::TypedArray { .. } => {
                // §23.2.5.1 — TypedArray iterators inherit
                // %ArrayIteratorPrototype% just like Array iterators.
                Some(BuiltinIteratorOrigin::Array)
            }
            IteratorState::String { .. } => Some(BuiltinIteratorOrigin::String),
            IteratorState::RegExpString { .. } => Some(BuiltinIteratorOrigin::RegExpString),
            IteratorState::MapCollection { .. } => Some(BuiltinIteratorOrigin::Map),
            IteratorState::SetCollection { .. } => Some(BuiltinIteratorOrigin::Set),
            // §27.1.2.1 — the lazy helper wrappers expose
            // `%IteratorHelperPrototype%` (own `next` / `return`).
            IteratorState::Map { .. }
            | IteratorState::Filter { .. }
            | IteratorState::Take { .. }
            | IteratorState::Drop { .. }
            | IteratorState::FlatMap { .. }
            | IteratorState::Chunks { .. }
            | IteratorState::Windows { .. }
            | IteratorState::Concat { .. }
            | IteratorState::Zip { .. } => Some(BuiltinIteratorOrigin::Helper),
            // §27.1.3.2 — wrapped user / generator iterators expose
            // `%WrapForValidIteratorPrototype%` (own `next` / `return`).
            IteratorState::User { .. } | IteratorState::Generator { .. } => {
                Some(BuiltinIteratorOrigin::WrapForValidIterator)
            }
            IteratorState::Exhausted { origin } => *origin,
        }
    }

    /// Fold the state to [`IteratorState::Exhausted`] while keeping
    /// the prototype-routing origin stable.
    pub fn exhaust(&mut self) {
        *self = IteratorState::Exhausted {
            origin: self.builtin_origin(),
        };
    }
}
