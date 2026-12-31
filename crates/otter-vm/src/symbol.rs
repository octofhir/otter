//! JavaScript `Symbol` primitive — identity-shared values with an
//! optional description.
//!
//! Two `Symbol(desc)` calls always produce **distinct** values even
//! when the description matches; identity is the per-symbol GC body
//! ([`SymbolBody`]) reachable through a [`SymbolHandle`]. The shared
//! global registry that backs `Symbol.for(key)` / `Symbol.keyFor(sym)`
//! belongs to the heap so symbols stay scoped to one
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
//!   [`crate::Interpreter::new`]. Stable across the interpreter's lifetime.
//! - [`crate::Interpreter::symbol_load`] resolves internal well-known symbols.
//! - [`SymbolRegistry`] — registry that `Symbol.for` / `keyFor`
//!   walk in registration order.
//!
//! # Invariants
//! - Every allocating constructor initializes its wrapper cache and barrier
//!   from the completed body, whose pending description may have moved during
//!   the old-space allocation. Copied preallocation operands are not reused.
//! - `JsSymbol::ptr_eq` is the only correctness-bearing equality —
//!   description text is informational, never compared for identity.
//! - Singleton handles are stored in tag order. Snapshot restore fills those
//!   cells before rebuilding the cache of old-space descriptions.
//! - Well-known symbols are NOT placed in the [`SymbolRegistry`];
//!   `Symbol.keyFor(Symbol.iterator)` returns `undefined` per spec.
//! - The registry's keys are arbitrary user strings ("foo", "@k",
//!   …); descriptions on registered symbols are forced to match the
//!   key per §20.4.2.4 step 9.
//! - The heap marks registry and singleton bodies directly. Both are
//!   allocated old. A registered description may be young and is forwarded
//!   through its owning body, never through a second cached copy.
//!
//! # See also
//! - <https://tc39.es/ecma262/#sec-symbol-objects>
//! - <https://tc39.es/ecma262/#sec-well-known-symbols>
//! - <https://tc39.es/ecma262/#sec-symbol.for>
//! - <https://tc39.es/ecma262/#sec-symbol.keyfor>

#![forbid(unsafe_code)]

use crate::gc_trace::RootCell;
use crate::heap_read::CurrentMutation as _;
use crate::heap_read::CurrentPayload as _;
use crate::heap_read::RootCurrent as _;

use otter_macros::Pelt;

use crate::string::{JsString, JsStringHandle};

pub use otter_bytecode::WellKnown;

/// Reserved [`otter_gc::SafeTraceable::TYPE_TAG`] for [`SymbolBody`].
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
    install_symbol(heap, description, well_known, registered, false)
}

/// Allocate a Private Name carrier — same identity semantics as an
/// ordinary symbol, plus the `private_name` marker the MOP fast
/// paths consult.
pub fn alloc_private_name_symbol(
    heap: &mut otter_gc::GcHeap,
    description: Option<JsString>,
) -> Result<SymbolHandle, otter_gc::OutOfMemory> {
    install_symbol(heap, description, None, false, true)
}

fn install_symbol(
    heap: &mut otter_gc::GcHeap,
    description: Option<JsString>,
    well_known: Option<WellKnown>,
    registered: bool,
    private_name: bool,
) -> Result<SymbolHandle, otter_gc::OutOfMemory> {
    let inner = heap.alloc_old(SymbolBody {
        map: otter_gc::cell_map::TypeMap::NEW,
        description: description.map_or(JsStringHandle::null(), |s| s.handle()),
        well_known: well_known.map_or(u8::MAX, |tag| tag as u8),
        registered,
        private_name,
        atom: crate::property_atom::AtomId::NONE.raw(),
    })?;
    // The collecting old allocation may rewrite the pending body's young
    // description. Its completed body owns the current barrier operand.
    let description = heap.read_payload(inner, |body| body.description);
    if !description.is_null() {
        heap.record_write(inner, &description);
    }
    Ok(inner)
}

/// One `Symbol` body — the GC-allocated identity bearer plus the
/// per-symbol descriptor fields. Allocation is always through
/// [`alloc_symbol`]; cloning a [`JsSymbol`] copies the handle but
/// keeps the same body, so `ptr_eq` is the truth-bearer for `===`.
#[derive(Debug, Pelt)]
#[pelt(tag = SYMBOL_BODY_TYPE_TAG, value_cell, image_scalars)]
#[repr(C)]
pub struct SymbolBody {
    /// Map word: this value cell's type, at body offset 0.
    pub(crate) map: otter_gc::cell_map::TypeMap<SYMBOL_BODY_TYPE_TAG>,
    /// Optional human-readable description, exposed through
    /// [`Symbol.prototype.description`] and the `toString` form
    /// `Symbol(<desc>)`. A null handle means "no description", distinct
    /// from a description that is the empty string.
    //
    // Symbol bodies are identity-stable old-space cells. The description is a
    // moving string handle, so the derive traces it and constructors record
    // the old-to-young edge immediately after allocation.
    description: JsStringHandle,
    /// Stable tag identifying which well-known slot this symbol
    /// belongs to. Ordinary and registered symbols use u8::MAX. Other
    /// values index the singletons populated by
    /// [`WellKnownSymbols::new`]. The tag is informational —
    /// identity is still handle equality — but it lets the runtime
    /// fast-path well-known checks (e.g. `Symbol.iterator`,
    /// `Symbol.toPrimitive`) without walking a comparison table.
    #[pelt(skip)]
    well_known: u8,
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

const _: () = assert!(size_of::<SymbolBody>() == 16);

impl SymbolBody {
    fn description(&self, heap: &otter_gc::GcHeap) -> Option<JsString> {
        (!self.description.is_null()).then(|| JsString::from_handle(self.description, heap))
    }

    fn well_known(&self) -> Option<WellKnown> {
        WellKnown::from_index(u32::from(self.well_known))
    }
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
        heap.set_scalar(
            self.inner,
            otter_gc::gc_field!(SymbolBody, atom),
            atom.raw(),
        );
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
                    body.description(heap),
                    body.well_known(),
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
}

/// A stored symbol carries both the body and its cached description edge.
impl otter_gc::GcStore for JsSymbol {
    fn visit_gc_edges(&self, visitor: &mut (impl FnMut(otter_gc::GcEdge) + ?Sized)) {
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

/// One snapshot slot per singleton. Descriptions are allocated old, owned
/// by the symbol body and cached here for heap-free access.
#[derive(Debug, Clone)]
struct Singleton {
    handle: RootCell<SymbolHandle>,
    description: RootCell<Option<JsString>>,
}

/// Per-interpreter table in the declaration order of [`WellKnown`].
#[derive(Debug)]
pub struct WellKnownSymbols {
    entries: [Singleton; WellKnown::all().len()],
}

impl WellKnownSymbols {
    /// A fixed root slot per tag, also used as the restore destination.
    pub(crate) fn restored_shell() -> Self {
        Self {
            entries: std::array::from_fn(|_| Singleton {
                handle: RootCell::new(SymbolHandle::null()),
                description: RootCell::new(None),
            }),
        }
    }

    /// Installers can allocate through the heap. Lend a stack copy of the
    /// old, immovable symbols and descriptions while the heap keeps them live.
    pub(crate) fn for_install(&self) -> Self {
        Self {
            entries: self.entries.clone(),
        }
    }

    pub(crate) fn refresh_from_bodies(&self, heap: &otter_gc::GcHeap) {
        for entry in &self.entries {
            if let Some(handle) = entry.handle.get_handle() {
                entry
                    .description
                    .set(heap.read_payload(handle, |body| body.description(heap)));
            }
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
        let table = Self::restored_shell();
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
            scope.local(symbol.handle(), gc_heap);
            let slot = &table.entries[*tag as usize];
            slot.handle.set(symbol.handle());
            slot.description.set(symbol.description);
        }
        Ok(table)
    }

    /// Keep every singleton reachable for the rest of the caller's scope.
    pub(crate) fn root_in(&self, scope: &otter_gc::HandleScope, heap: &otter_gc::GcHeap) {
        for symbol in &self.entries {
            scope.local(symbol.handle.get(), heap);
        }
    }

    /// Resolve a tag to its singleton symbol.
    #[must_use]
    pub fn get(&self, tag: WellKnown) -> JsSymbol {
        let entry = &self.entries[tag as usize];
        JsSymbol {
            inner: entry.handle.get(),
            description: entry.description.get(),
            well_known: Some(tag),
            registered: false,
            private_name: false,
        }
    }

    pub(crate) fn visit_handles(&self, visitor: &mut impl crate::gc_trace::HandlePass) {
        for entry in &self.entries {
            entry.handle.trace_handle(visitor);
        }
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
/// Each entry owns one key and one old-space identity. The body owns its
/// description, so no second description slot needs forwarding on a minor GC.
#[derive(Debug, Default)]
pub struct SymbolRegistry {
    entries: Vec<(Box<str>, SymbolHandle)>,
}

impl SymbolRegistry {
    /// Resolve a registered symbol by identity in registration order.
    #[must_use]
    pub fn key_for(&self, sym: JsSymbol) -> Option<String> {
        self.entries
            .iter()
            .find(|(_, registered)| registered.offset() == sym.handle().offset())
            .map(|(key, _)| key.to_string())
    }

    pub(crate) fn lookup(&self, key: &str) -> Option<SymbolHandle> {
        self.entries
            .iter()
            .find(|(k, _)| &**k == key)
            .map(|(_, handle)| *handle)
    }

    pub(crate) fn mark(&self, visit: &mut dyn FnMut(otter_gc::GcEdge)) {
        for (_, handle) in &self.entries {
            otter_gc::RootStorage::mark(handle, visit);
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    /// Every registered symbol in snapshot order.
    pub(crate) fn snapshot_entries(&self) -> Vec<(Box<str>, otter_gc::ImageOffset)> {
        self.entries
            .iter()
            .map(|(key, handle)| (key.clone(), handle.raw().into()))
            .collect()
    }

    pub(crate) fn insert(&mut self, key: &str, handle: SymbolHandle) {
        self.entries.push((Box::from(key), handle));
    }
}

/// Failure modes returned by [`crate::Interpreter::symbol_for_key`].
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
        let mut vm = crate::Interpreter::new().unwrap();
        let a = vm.symbol_for_key("registered key").unwrap();
        let b = vm.symbol_for_key("registered key").unwrap();
        assert!(a.ptr_eq(b));
        assert_eq!(vm.symbol_registry().len(), 1);
        let iterator = vm.well_known_symbols().get(WellKnown::Iterator).handle();
        assert!(!vm.gc_heap.has_extra_roots());
        vm.gc_heap.collect_minor(otter_gc::EmptyRoots).unwrap();
        vm.gc_heap.collect_full(&mut |_| {}).unwrap();
        let current = vm.symbol_for_key("registered key").unwrap();
        assert_eq!(current.handle().offset(), a.handle().offset());
        assert_eq!(
            vm.symbol_registry().key_for(current).as_deref(),
            Some("registered key")
        );
        assert_eq!(
            current.descriptive_string(&vm.gc_heap),
            "Symbol(registered key)"
        );
        let restored = JsSymbol::from_handle(&vm.gc_heap, iterator);
        assert_eq!(restored.well_known_tag(), Some(WellKnown::Iterator));
    }

    #[test]
    fn well_known_table_returns_stable_singletons() {
        let mut gc = fresh_gc_heap();
        let table = WellKnownSymbols::new(&mut gc).unwrap();
        for (index, &tag) in WellKnown::all().iter().enumerate() {
            assert_eq!(tag as usize, index);
            let symbol = table.get(tag);
            assert_eq!(
                gc.read_payload(symbol.handle(), |body| body.well_known()),
                Some(tag)
            );
            assert_eq!(
                symbol.description().unwrap().to_lossy_string(&gc),
                tag.description_text()
            );
        }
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
            visitor.handle(&mut root);
        })
        .expect("minor GC");
        let symbol = JsSymbol::from_handle(&gc, root);
        assert_eq!(symbol.descriptive_string(&gc), "Symbol(rooted-description)");

        gc.collect_full(&mut |visitor| {
            visitor.handle(&mut root);
        })
        .expect("full GC");
        let symbol = JsSymbol::from_handle(&gc, root);
        assert_eq!(symbol.descriptive_string(&gc), "Symbol(rooted-description)");
    }

    #[test]
    fn key_for_returns_none_for_well_known() {
        let mut gc = fresh_gc_heap();
        let reg = SymbolRegistry::default();
        let table = WellKnownSymbols::new(&mut gc).unwrap();
        let iter = table.get(WellKnown::Iterator);
        assert!(reg.key_for(iter).is_none());
    }
}

#[cfg(test)]
#[path = "symbol/allocation_tests.rs"]
mod allocation_tests;
