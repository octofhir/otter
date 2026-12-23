//! JavaScript `Symbol` primitive — identity-shared values with an
//! optional description.
//!
//! Two `Symbol(desc)` calls always produce **distinct** values even
//! when the description matches; identity is the per-symbol GC body
//! ([`SymbolBody`]) reachable through a [`SymbolHandle`]. The shared
//! global registry that backs `Symbol.for(key)` / `Symbol.keyFor(sym)`
//! lives on the [`crate::Interpreter`] so symbols stay scoped to one
//! VM instance.
//!
//! # Contents
//! - [`SymbolBody`] — GC-allocated identity bearer + canonical
//!   description / well-known tag / registry flag.
//! - [`JsSymbol`] — heap handle wrapping [`SymbolHandle`]
//!   (`Gc<SymbolBody>`) plus a cached copy of the per-symbol
//!   descriptor fields so reads stay heap-free.
//! - [`WellKnown`] — enum of every well-known symbol named by the
//!   spec (§6.1.5.1). Each tag maps to a stable singleton `JsSymbol`
//!   in the per-interpreter [`WellKnownSymbols`] table.
//! - [`WellKnownSymbols`] — eager-init lookup table populated by
//!   [`Interpreter::new`]. Stable across the interpreter's lifetime.
//! - [`SymbolRegistry`] — registry that `Symbol.for` / `keyFor`
//!   walk. Lives on the [`Interpreter`].
//!
//! # Invariants
//! - Every allocating constructor initializes its wrapper cache and barrier
//!   from the completed body, whose pending description may have moved during
//!   the old-space allocation. Copied preallocation operands are not reused.
//! - `JsSymbol::ptr_eq` is the only correctness-bearing equality —
//!   description text is informational, never compared for identity.
//! - Well-known symbols are NOT placed in the [`SymbolRegistry`];
//!   `Symbol.keyFor(Symbol.iterator)` returns `undefined` per spec.
//! - The registry's keys are arbitrary user strings ("foo", "@k",
//!   …); descriptions on registered symbols are forced to match the
//!   key per §20.4.2.4 step 9.
//! - Every live `JsSymbol` reachable from a root (registry, well-known
//!   table, value-model slot) must be visited by
//!   [`crate::gc_trace::GcTrace`] so the embedded `SymbolHandle`
//!   stays live across collections.
//!
//! # See also
//! - <https://tc39.es/ecma262/#sec-symbol-objects>
//! - <https://tc39.es/ecma262/#sec-well-known-symbols>
//! - <https://tc39.es/ecma262/#sec-symbol.for>
//! - <https://tc39.es/ecma262/#sec-symbol.keyfor>

use std::cell::RefCell;

use otter_gc::raw::SlotVisitor;
use otter_macros::Pelt;

use crate::string::JsString;

/// Reserved [`otter_gc::Traceable::TYPE_TAG`] for [`SymbolBody`].
pub const SYMBOL_BODY_TYPE_TAG: u8 = 0x26;

/// 4-byte compressed GC handle to a [`SymbolBody`]. `Copy`. Packs
/// into [`crate::value::Value`] under `TAG_PTR_OTHER`.
pub type SymbolHandle = otter_gc::Gc<SymbolBody>;

/// Allocate a `SymbolBody` on the GC heap.
///
/// # Errors
///
/// Surfaces [`otter_gc::OutOfMemory`] verbatim.
pub fn alloc_symbol(
    heap: &mut otter_gc::GcHeap,
    description: Option<JsString>,
    well_known: Option<WellKnown>,
    registered: bool,
) -> Result<SymbolHandle, otter_gc::OutOfMemory> {
    let inner = heap.alloc_old(SymbolBody {
        map: otter_gc::cell_map::TypeMap::NEW,
        description,
        well_known,
        registered,
        private_name: false,
        atom: crate::property_atom::AtomId::NONE.raw(),
    })?;
    // The collecting old allocation may rewrite the pending body's young
    // description. Its completed body owns the current barrier operand.
    if let Some(description) = heap.read_payload(inner, |body| body.description) {
        heap.record_write(inner, &description.handle());
    }
    Ok(inner)
}

/// Allocate a Private Name carrier — same identity semantics as an
/// ordinary symbol, plus the `private_name` marker the MOP fast
/// paths consult.
pub fn alloc_private_name_symbol(
    heap: &mut otter_gc::GcHeap,
    description: Option<JsString>,
) -> Result<SymbolHandle, otter_gc::OutOfMemory> {
    let inner = heap.alloc_old(SymbolBody {
        map: otter_gc::cell_map::TypeMap::NEW,
        description,
        well_known: None,
        registered: false,
        private_name: true,
        atom: crate::property_atom::AtomId::NONE.raw(),
    })?;
    // The collecting old allocation may rewrite the pending body's young
    // description. Its completed body owns the current barrier operand.
    if let Some(description) = heap.read_payload(inner, |body| body.description) {
        heap.record_write(inner, &description.handle());
    }
    Ok(inner)
}

/// One `Symbol` body — the GC-allocated identity bearer plus the
/// per-symbol descriptor fields. Allocation is always through
/// [`alloc_symbol`]; cloning a [`JsSymbol`] copies the handle but
/// keeps the same body, so `ptr_eq` is the truth-bearer for `===`.
#[derive(Debug, Pelt)]
#[pelt(tag = SYMBOL_BODY_TYPE_TAG, value_cell)]
#[repr(C)]
pub struct SymbolBody {
    /// Map word: this value cell's type, at body offset 0.
    pub(crate) map: otter_gc::cell_map::TypeMap<SYMBOL_BODY_TYPE_TAG>,
    /// Optional human-readable description, exposed through
    /// [`Symbol.prototype.description`] and the `toString` form
    /// `Symbol(<desc>)`. `None` means "no description" — distinct
    /// from a description that is the empty string.
    //
    // Symbol bodies are identity-stable old-space cells. The description is a
    // moving string handle, so the derive traces it and constructors record
    // the old-to-young edge immediately after allocation.
    pub description: Option<JsString>,
    /// Stable tag identifying which well-known slot this symbol
    /// belongs to. `None` for ordinary `Symbol(...)` calls and
    /// registry entries; `Some` for the singletons populated by
    /// [`WellKnownSymbols::new`]. The tag is informational —
    /// identity is still handle equality — but it lets the runtime
    /// fast-path well-known checks (e.g. `Symbol.iterator`,
    /// `Symbol.toPrimitive`) without walking a comparison table.
    #[pelt(skip)]
    pub well_known: Option<WellKnown>,
    /// `true` for symbols created by `Symbol.for`. Registered
    /// symbols are shared through the global registry and cannot be
    /// used as WeakMap / WeakSet keys.
    #[pelt(skip)]
    pub registered: bool,
    /// `true` for Private Name carriers minted by the class
    /// machinery (`Op::NewPrivateName`). Private names never route
    /// through Proxy traps and gate the §7.3.28 extensibility check.
    #[pelt(skip)]
    pub private_name: bool,
    /// The property atom this symbol keys hidden-class slots by, minted on
    /// first use as a key; [`crate::property_atom::AtomId::NONE`]'s raw id
    /// until then.
    #[pelt(skip)]
    pub(crate) atom: u32,
}

/// Cell byte of [`SymbolBody`]'s property atom (raw `u32`; all ones until
/// the symbol first keys a hidden-class slot), for generated keyed access.
pub const SYMBOL_ATOM_BYTE: u32 =
    (otter_gc::header::HEADER_SIZE + std::mem::offset_of!(SymbolBody, atom)) as u32;

/// Heap handle for [`Value::Symbol`].
///
/// Backed by a GC body ([`SymbolBody`]) reached through a 4-byte
/// compressed [`SymbolHandle`]. The wrapper carries cached copies of
/// the descriptor fields so `description()`, `well_known_tag()`,
/// `is_registered()`, and `descriptive_string()` stay heap-free —
/// matches the JsIntl / JsTemporal cache pattern in
/// `docs/value-cutover-plan.md`. Cloning copies the cache and the
/// handle (a 4-byte offset), preserving identity.
#[derive(Debug, Clone, Copy)]
pub struct JsSymbol {
    inner: SymbolHandle,
    description: Option<JsString>,
    well_known: Option<WellKnown>,
    registered: bool,
    private_name: bool,
}

impl JsSymbol {
    /// Construct a fresh ordinary symbol with the given (optional)
    /// description. Two calls with the same description always
    /// produce distinct symbols, per ECMA-262 §20.4.1.1.
    ///
    /// # Errors
    ///
    /// Surfaces [`otter_gc::OutOfMemory`] verbatim from the body
    /// allocation.
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-symbol-description>
    pub fn new(
        heap: &mut otter_gc::GcHeap,
        description: Option<JsString>,
    ) -> Result<Self, otter_gc::OutOfMemory> {
        let inner = alloc_symbol(heap, description, None, false)?;
        Ok(Self::from_handle(heap, inner))
    }

    /// Construct a well-known symbol singleton. Used by
    /// [`WellKnownSymbols::new`] only — user code reaches these
    /// through `Symbol.<name>` static accessors.
    ///
    /// # Errors
    ///
    /// Surfaces [`otter_gc::OutOfMemory`] verbatim.
    /// A shell whose body handle the snapshot root walk fills in. The
    /// well-known tag is spec-fixed; the description cache is re-read
    /// from the restored body by [`Self::refresh_from_body`].
    #[must_use]
    pub(crate) fn restored_shell(tag: WellKnown) -> Self {
        Self {
            inner: SymbolHandle::null(),
            description: None,
            well_known: Some(tag),
            registered: false,
            private_name: false,
        }
    }

    /// Re-read the wrapper-side caches from the (restored) body.
    pub(crate) fn refresh_from_body(&mut self, heap: &otter_gc::GcHeap) {
        if self.inner.is_null() {
            return;
        }
        self.description = heap.read_payload(self.inner, |body| body.description);
    }

    /// Allocate a well-known symbol's body with its spec tag and
    /// description.
    ///
    /// # Errors
    /// Propagates [`otter_gc::OutOfMemory`].
    pub fn well_known(
        heap: &mut otter_gc::GcHeap,
        tag: WellKnown,
        description: JsString,
    ) -> Result<Self, otter_gc::OutOfMemory> {
        let inner = alloc_symbol(heap, Some(description), Some(tag), false)?;
        Ok(Self::from_handle(heap, inner))
    }

    /// Construct a registered symbol — `Symbol.for` step 4. The
    /// description is forced to match the registry key per §20.4.2.4
    /// step 9.
    ///
    /// # Errors
    ///
    /// Surfaces [`otter_gc::OutOfMemory`] verbatim.
    pub fn registered(
        heap: &mut otter_gc::GcHeap,
        description: JsString,
    ) -> Result<Self, otter_gc::OutOfMemory> {
        let inner = alloc_symbol(heap, Some(description), None, true)?;
        Ok(Self::from_handle(heap, inner))
    }

    /// Construct a Private Name carrier (`Op::NewPrivateName`).
    ///
    /// # Errors
    /// Surfaces [`otter_gc::OutOfMemory`] verbatim.
    pub fn new_private(
        heap: &mut otter_gc::GcHeap,
        description: Option<JsString>,
    ) -> Result<Self, otter_gc::OutOfMemory> {
        let inner = alloc_private_name_symbol(heap, description)?;
        Ok(Self::from_handle(heap, inner))
    }

    /// Whether this symbol came from `Symbol.for`.
    #[must_use]
    pub fn is_registered(&self) -> bool {
        self.registered
    }

    /// Whether this symbol is a Private Name carrier.
    #[must_use]
    pub fn is_private_name(&self) -> bool {
        self.private_name
    }

    /// Borrow the description, if any. Reads the wrapper-side cache;
    /// no heap touch.
    #[must_use]
    pub fn description(&self) -> Option<&JsString> {
        self.description.as_ref()
    }

    /// Returns the well-known tag, if this symbol is one. Reads the
    /// wrapper-side cache.
    #[must_use]
    pub fn well_known_tag(&self) -> Option<WellKnown> {
        self.well_known
    }

    /// Identity comparison — strict `===` for symbols. Follows
    /// compressed-offset equality on the GC handle.
    #[must_use]
    pub fn ptr_eq(self, other: Self) -> bool {
        self.inner == other.inner
    }

    /// Stable identity token for hashing the symbol as a map key.
    /// Returns the underlying GC handle's compressed offset cast to
    /// `usize`; two clones of the same symbol return the same value.
    #[must_use]
    pub fn identity_addr(&self) -> usize {
        self.inner.offset() as usize
    }

    /// The atom this symbol keys hidden-class slots by, minting it on first
    /// use.
    pub(crate) fn property_atom(
        &self,
        heap: &mut otter_gc::GcHeap,
    ) -> crate::property_atom::AtomId {
        if let Some(atom) = self.minted_atom(heap) {
            return atom;
        }
        let atom = crate::isolate_names::names_mut(heap).mint_symbol();
        heap.with_payload(self.inner, |body| body.atom = atom.raw());
        atom
    }

    /// The atom this symbol keys slots by, when it ever keyed one: a symbol
    /// without one names no hidden-class slot.
    #[must_use]
    pub(crate) fn minted_atom(
        &self,
        heap: &otter_gc::GcHeap,
    ) -> Option<crate::property_atom::AtomId> {
        let raw = heap.read_payload(self.inner, |body| body.atom);
        let atom = crate::property_atom::AtomId::from_global(raw);
        (atom != crate::property_atom::AtomId::NONE).then_some(atom)
    }

    /// Raw GC handle — used by tracing and write barriers.
    #[doc(hidden)]
    #[inline]
    #[must_use]
    pub fn handle(&self) -> SymbolHandle {
        self.inner
    }

    /// Rebuild a [`JsSymbol`] from a pre-existing [`SymbolHandle`].
    /// Reads the body once to repopulate the wrapper-side cache
    /// (description / well-known / registered) so subsequent accessor
    /// calls stay heap-free.
    #[inline]
    #[must_use]
    pub fn from_handle(heap: &otter_gc::GcHeap, handle: SymbolHandle) -> Self {
        let (description, well_known, registered, private_name) =
            heap.read_payload(handle, |body| {
                (
                    body.description,
                    body.well_known,
                    body.registered,
                    body.private_name,
                )
            });
        Self {
            inner: handle,
            description,
            well_known,
            registered,
            private_name,
        }
    }

    /// Visit the embedded GC handle so the scavenger can rewrite the
    /// compressed offset in place if the body moves. Called from
    /// [`crate::Value::trace_value_slots`] and from
    /// [`crate::gc_trace::GcTrace`] adapters for the registry / table.
    /// Visit only the body handle, unconditionally — one slot per
    /// symbol regardless of description state. The snapshot root walk
    /// needs a shape that does not depend on isolate state; the
    /// wrapper's description/well-known fields are caches over the
    /// body, re-read after a restore rewrites the handle.
    pub(crate) fn visit_handle_slot(&self, visitor: &mut SlotVisitor<'_>) {
        let p = &self.inner as *const SymbolHandle as *mut otter_gc::raw::RawGc;
        visitor(p);
    }

    pub(crate) fn trace_value_slots(&self, visitor: &mut SlotVisitor<'_>) {
        let p = &self.inner as *const SymbolHandle as *mut otter_gc::raw::RawGc;
        visitor(p);
        if let Some(description) = &self.description {
            description.trace_handle_slot(visitor);
        }
    }
}

/// The edges a stored symbol key carries — the body handle and the
/// description string — so a write barrier can remember them against
/// whatever holds the key. Must stay in step with
/// [`JsSymbol::trace_value_slots`]: an edge the tracer follows but the
/// barrier does not record is an old parent the scavenger never re-traces.
impl otter_gc::GcStore for JsSymbol {
    fn visit_gc_edges(&self, visitor: &mut dyn FnMut(otter_gc::GcEdge)) {
        self.inner.visit_gc_edges(visitor);
        if let Some(description) = &self.description {
            description.visit_gc_edges(visitor);
        }
    }
}

impl JsSymbol {
    /// Render the symbol per `Symbol.prototype.toString` —
    /// `Symbol(<desc>)` with empty description rendered as
    /// `Symbol()`. Spec §20.4.3.3.
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-symboldescriptivestring>
    #[must_use]
    pub fn descriptive_string(&self, heap: &otter_gc::GcHeap) -> String {
        match &self.description {
            Some(s) => format!("Symbol({})", s.to_lossy_string(heap)),
            None => "Symbol()".to_string(),
        }
    }
}

/// Tag enumerating every well-known symbol the spec defines
/// (ECMA-262 §6.1.5.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WellKnown {
    /// `@@asyncDispose` — async explicit-resource-management hook
    /// (`await using`). Spec §6.1.5.1.
    AsyncDispose,
    /// `@@asyncIterator` — iterator factory for `for await … of`.
    /// Spec §27.1.2.1.
    AsyncIterator,
    /// `@@dispose` — explicit-resource-management hook (`using`).
    /// Spec §6.1.5.1.
    Dispose,
    /// `@@hasInstance` — `instanceof` override. Spec §22.2.1.2.
    HasInstance,
    /// `@@isConcatSpreadable` — `Array.prototype.concat` spread
    /// switch. Spec §23.1.1.5.
    IsConcatSpreadable,
    /// `@@iterator` — iterator factory for `for…of`, spread,
    /// destructuring. Spec §22.1.1.
    Iterator,
    /// `@@match` — `String.prototype.match` regex hook. Spec §22.1.3.
    Match,
    /// `@@matchAll` — `String.prototype.matchAll`. Spec §22.1.4.
    MatchAll,
    /// `@@replace` — `String.prototype.replace`. Spec §22.1.5.
    Replace,
    /// `@@search` — `String.prototype.search`. Spec §22.1.6.
    Search,
    /// `@@species` — subclass-aware constructor. Spec §22.1.7.
    Species,
    /// `@@split` — `String.prototype.split`. Spec §22.1.8.
    Split,
    /// `@@toPrimitive` — `ToPrimitive` hook. Spec §22.1.9.
    ToPrimitive,
    /// `@@toStringTag` — `Object.prototype.toString` tag.
    /// Spec §22.1.10.
    ToStringTag,
    /// `@@unscopables` — `with`-statement exclusion list.
    /// Spec §22.1.11. The runtime does not implement `with`, but the
    /// well-known symbol must still exist for spec conformance.
    Unscopables,
}

impl WellKnown {
    /// JS-visible name on the `Symbol` namespace (e.g. `"iterator"`
    /// for `Symbol.iterator`).
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            WellKnown::AsyncDispose => "asyncDispose",
            WellKnown::AsyncIterator => "asyncIterator",
            WellKnown::Dispose => "dispose",
            WellKnown::HasInstance => "hasInstance",
            WellKnown::IsConcatSpreadable => "isConcatSpreadable",
            WellKnown::Iterator => "iterator",
            WellKnown::Match => "match",
            WellKnown::MatchAll => "matchAll",
            WellKnown::Replace => "replace",
            WellKnown::Search => "search",
            WellKnown::Species => "species",
            WellKnown::Split => "split",
            WellKnown::ToPrimitive => "toPrimitive",
            WellKnown::ToStringTag => "toStringTag",
            WellKnown::Unscopables => "unscopables",
        }
    }

    /// Description string used by `Symbol.<name>.description`
    /// (e.g. `"Symbol.iterator"`). Spec §6.1.5.1 mandates this
    /// exact wording.
    #[must_use]
    pub const fn description_text(self) -> &'static str {
        match self {
            WellKnown::AsyncDispose => "Symbol.asyncDispose",
            WellKnown::AsyncIterator => "Symbol.asyncIterator",
            WellKnown::Dispose => "Symbol.dispose",
            WellKnown::HasInstance => "Symbol.hasInstance",
            WellKnown::IsConcatSpreadable => "Symbol.isConcatSpreadable",
            WellKnown::Iterator => "Symbol.iterator",
            WellKnown::Match => "Symbol.match",
            WellKnown::MatchAll => "Symbol.matchAll",
            WellKnown::Replace => "Symbol.replace",
            WellKnown::Search => "Symbol.search",
            WellKnown::Species => "Symbol.species",
            WellKnown::Split => "Symbol.split",
            WellKnown::ToPrimitive => "Symbol.toPrimitive",
            WellKnown::ToStringTag => "Symbol.toStringTag",
            WellKnown::Unscopables => "Symbol.unscopables",
        }
    }

    /// Resolve a `Symbol.<name>` member name to its tag.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "asyncDispose" => WellKnown::AsyncDispose,
            "asyncIterator" => WellKnown::AsyncIterator,
            "dispose" => WellKnown::Dispose,
            "hasInstance" => WellKnown::HasInstance,
            "isConcatSpreadable" => WellKnown::IsConcatSpreadable,
            "iterator" => WellKnown::Iterator,
            "match" => WellKnown::Match,
            "matchAll" => WellKnown::MatchAll,
            "replace" => WellKnown::Replace,
            "search" => WellKnown::Search,
            "species" => WellKnown::Species,
            "split" => WellKnown::Split,
            "toPrimitive" => WellKnown::ToPrimitive,
            "toStringTag" => WellKnown::ToStringTag,
            "unscopables" => WellKnown::Unscopables,
            _ => return None,
        })
    }

    /// Every well-known tag in declaration order. Used by the
    /// [`WellKnownSymbols::new`] table builder.
    #[must_use]
    pub const fn all() -> &'static [WellKnown] {
        &[
            WellKnown::AsyncDispose,
            WellKnown::AsyncIterator,
            WellKnown::Dispose,
            WellKnown::HasInstance,
            WellKnown::IsConcatSpreadable,
            WellKnown::Iterator,
            WellKnown::Match,
            WellKnown::MatchAll,
            WellKnown::Replace,
            WellKnown::Search,
            WellKnown::Species,
            WellKnown::Split,
            WellKnown::ToPrimitive,
            WellKnown::ToStringTag,
            WellKnown::Unscopables,
        ]
    }
}

/// Per-interpreter table of well-known symbol singletons. Eagerly
/// initialised during [`crate::Interpreter::new`] so any reader path
/// can hand out the canonical `Rc` without an allocation.
#[derive(Debug)]
pub struct WellKnownSymbols {
    entries: Vec<JsSymbol>,
}

impl WellKnownSymbols {
    /// A shell for the snapshot restore path: one entry per spec tag,
    /// in [`WellKnown::all`] order, each holding a null body handle.
    /// The snapshot root walk writes the restored handles through
    /// [`JsSymbol::visit_handle_slot`]; call
    /// [`Self::refresh_from_bodies`] afterwards to re-read the
    /// wrapper-side caches from the restored bodies.
    #[must_use]
    pub(crate) fn restored_shell() -> Self {
        let entries = WellKnown::all()
            .iter()
            .map(|tag| JsSymbol::restored_shell(*tag))
            .collect();
        Self { entries }
    }

    /// Re-read each wrapper's description cache from its restored body.
    pub(crate) fn refresh_from_bodies(&mut self, heap: &otter_gc::GcHeap) {
        for symbol in &mut self.entries {
            symbol.refresh_from_body(heap);
        }
    }

    /// Allocate every well-known symbol with its spec-mandated
    /// description text. Each entry's [`SymbolBody`] lives on the GC
    /// heap; root tracing keeps them alive across collections.
    ///
    /// # Errors
    /// Returns the first [`WellKnownInitError`] encountered while
    /// interning a description string or allocating a body.
    pub fn new(gc_heap: &mut otter_gc::GcHeap) -> Result<Self, WellKnownInitError> {
        let scope = otter_gc::HandleScope::new(gc_heap.handle_stack());
        let mut entries = Vec::with_capacity(WellKnown::all().len());
        for tag in WellKnown::all() {
            // The singleton and its cached description have the same lifetime.
            // Neither may move while heap-only installers borrow the table.
            let units: smallvec::SmallVec<[u16; 32]> =
                tag.description_text().encode_utf16().collect();
            let handle = crate::string::gc_body::alloc_old_string_body_with_roots(
                gc_heap,
                &units,
                &mut |_| {},
            )?;
            let desc = JsString::from_handle(handle, gc_heap);
            let symbol = JsSymbol::well_known(gc_heap, *tag, desc)?;
            scope.local(symbol.handle());
            entries.push(symbol);
        }
        Ok(Self { entries })
    }

    /// Keep every singleton reachable for the rest of the caller's scope.
    pub(crate) fn root_in(&self, scope: &otter_gc::HandleScope) {
        for symbol in &self.entries {
            scope.local(symbol.handle());
        }
    }

    /// Resolve a tag to its singleton symbol.
    #[must_use]
    pub fn get(&self, tag: WellKnown) -> JsSymbol {
        // Linear scan over 13 entries; no observable cost.
        self.entries
            .iter()
            .find(|s| s.well_known_tag() == Some(tag))
            .cloned()
            .expect("well-known table populated by new()")
    }

    /// Iterate the singletons for root tracing.
    pub(crate) fn entries(&self) -> impl Iterator<Item = &JsSymbol> {
        self.entries.iter()
    }
}

/// Init-time failure for [`WellKnownSymbols::new`]. Folds
/// [`otter_gc::OutOfMemory`] sources from description interning and
/// GC body allocation so the per-realm bootstrap can surface either
/// with one error type.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum WellKnownInitError {
    /// GC body allocation failed.
    #[error(transparent)]
    OutOfMemory(#[from] otter_gc::OutOfMemory),
}

/// Global symbol registry backing `Symbol.for(key)` /
/// `Symbol.keyFor(sym)`. ECMA-262 §20.4.2.4 / §20.4.2.6.
///
/// Foundation choice: a flat `Vec<(String, JsSymbol)>`. The registry
/// is rarely used (the spec calls it the *GlobalSymbolRegistry* and
/// real engines back it with a hashmap, but conformance fixtures
/// touch it sparsely). The vector keeps insertion order so
/// `keyFor` returns the original key as-is.
///
/// # See also
/// - <https://tc39.es/ecma262/#sec-globalsymbolregistry>
#[derive(Debug, Default)]
pub struct SymbolRegistry {
    entries: RefCell<Vec<(String, JsSymbol)>>,
}

impl SymbolRegistry {
    /// Construct an empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Spec §20.4.2.4 `Symbol.for(key)`: return the registered symbol
    /// for `key`, or create + register a new one with description
    /// equal to `key`. `key` is a property-key spelling, so a lone
    /// surrogate in it is escaped rather than replaced. The freshly allocated symbol's body lives on
    /// the GC heap; root tracing visits registry entries so the body
    /// stays live as long as the registry retains it.
    ///
    /// # Errors
    /// Surfaces [`otter_gc::OutOfMemory`] from description interning
    /// and body allocation.
    pub fn for_key(
        &self,
        gc_heap: &mut otter_gc::GcHeap,
        key: &str,
    ) -> Result<JsSymbol, SymbolRegistryError> {
        if let Some(sym) = self.lookup(key) {
            return Ok(sym);
        }
        let desc = JsString::from_key_spelling(key, gc_heap)?;
        let sym = JsSymbol::registered(gc_heap, desc)?;
        self.entries.borrow_mut().push((key.to_string(), sym));
        Ok(sym)
    }

    /// Spec §20.4.2.6 `Symbol.keyFor(sym)`: return the registry key
    /// for the given symbol, or `None` if `sym` is not registered.
    /// Identity comparison via [`JsSymbol::ptr_eq`].
    #[must_use]
    pub fn key_for(&self, sym: JsSymbol) -> Option<String> {
        self.entries
            .borrow()
            .iter()
            .find(|(_, registered)| registered.ptr_eq(sym))
            .map(|(k, _)| k.clone())
    }

    /// Internal lookup by key. Returns the registered symbol if any.
    fn lookup(&self, key: &str) -> Option<JsSymbol> {
        self.entries
            .borrow()
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, s)| *s)
    }

    /// Run `f` against each registered symbol. Used by
    /// [`crate::gc_trace::GcTrace`] to keep registry entries live
    /// across collections.
    pub(crate) fn for_each_entry(&self, mut f: impl FnMut(&JsSymbol)) {
        for (_, sym) in self.entries.borrow().iter() {
            f(sym);
        }
    }

    /// Every registration as its key and the symbol's body handle, in
    /// registration order, for an isolate snapshot.
    pub(crate) fn snapshot_entries(&self) -> Vec<(Box<str>, otter_gc::raw::RawGc)> {
        self.entries
            .borrow()
            .iter()
            .map(|(key, sym)| (Box::from(key.as_str()), sym.handle().raw()))
            .collect()
    }

    /// Register a restored symbol under the key it was captured with, after
    /// every entry restored before it.
    pub(crate) fn restore_entry(&self, key: &str, sym: JsSymbol) {
        self.entries.borrow_mut().push((key.to_owned(), sym));
    }
}

/// Failure modes returned by [`SymbolRegistry::for_key`].
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum SymbolRegistryError {
    /// GC body allocation failed (description interning or body).
    #[error(transparent)]
    OutOfMemory(#[from] otter_gc::OutOfMemory),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fresh_gc_heap() -> otter_gc::GcHeap {
        otter_gc::GcHeap::new().expect("gc heap")
    }

    #[test]
    fn fresh_symbols_have_distinct_identity() {
        let mut gc = fresh_gc_heap();
        let a = JsSymbol::new(&mut gc, None).unwrap();
        let b = JsSymbol::new(&mut gc, None).unwrap();
        assert!(!a.ptr_eq(b));
        let c = a;
        assert!(a.ptr_eq(c));
    }

    #[test]
    fn registry_dedupes_by_key() {
        let mut gc = fresh_gc_heap();
        let reg = SymbolRegistry::new();
        let a = reg.for_key(&mut gc, "k").unwrap();
        let b = reg.for_key(&mut gc, "k").unwrap();
        assert!(a.ptr_eq(b));
        assert_eq!(reg.key_for(a).as_deref(), Some("k"));
    }

    #[test]
    fn well_known_table_returns_stable_singletons() {
        let mut gc = fresh_gc_heap();
        let table = WellKnownSymbols::new(&mut gc).unwrap();
        let a = table.get(WellKnown::Iterator);
        let b = table.get(WellKnown::Iterator);
        assert!(a.ptr_eq(b));
        assert_eq!(a.well_known_tag(), Some(WellKnown::Iterator));
        let other = table.get(WellKnown::ToPrimitive);
        assert!(!a.ptr_eq(other));
    }

    #[test]
    fn descriptive_string_format() {
        let mut gc = fresh_gc_heap();
        let desc = JsString::from_str("x", &mut gc).unwrap();
        let s = JsSymbol::new(&mut gc, Some(desc)).unwrap();
        assert_eq!(s.descriptive_string(&gc), "Symbol(x)");
        let none = JsSymbol::new(&mut gc, None).unwrap();
        assert_eq!(none.descriptive_string(&gc), "Symbol()");
    }

    #[test]
    fn old_symbol_description_survives_minor_and_full_gc() {
        let mut gc = fresh_gc_heap();
        let desc = JsString::from_str("rooted-description", &mut gc).unwrap();
        let symbol = JsSymbol::new(&mut gc, Some(desc)).unwrap();
        let mut root = symbol.handle();

        gc.collect_minor_with_roots(&mut |visitor| {
            visitor(&mut root as *mut SymbolHandle as *mut otter_gc::raw::RawGc);
        })
        .expect("minor GC");
        let symbol = JsSymbol::from_handle(&gc, root);
        assert_eq!(symbol.descriptive_string(&gc), "Symbol(rooted-description)");

        gc.collect_full(&mut |visitor| {
            visitor(&mut root as *mut SymbolHandle as *mut otter_gc::raw::RawGc);
        })
        .expect("full GC");
        let symbol = JsSymbol::from_handle(&gc, root);
        assert_eq!(symbol.descriptive_string(&gc), "Symbol(rooted-description)");
    }

    #[test]
    fn key_for_returns_none_for_well_known() {
        let mut gc = fresh_gc_heap();
        let reg = SymbolRegistry::new();
        let table = WellKnownSymbols::new(&mut gc).unwrap();
        let iter = table.get(WellKnown::Iterator);
        assert!(reg.key_for(iter).is_none());
    }
}

#[cfg(test)]
#[path = "symbol/allocation_tests.rs"]
mod allocation_tests;
