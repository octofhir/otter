//! GC-backed JavaScript string handle.
//!
//! The public [`JsString`] is a 16-byte `Copy` value pairing a 4-byte [`JsStringHandle`]
//! (`Gc<JsStringBody>`) with a `u32` cached length and a `u32`
//! truncated FNV-1a hash. All payload data — flat WTF-16, Latin-1,
//! cons-rope, sliced views — lives on the GC heap inside
//! [`JsStringBody`]; tracing reaches every body through the handle
//! stored on the wrapper.
//!
//! # Contents
//! - [`JsString`] — the public string handle (`Copy + Eq + Hash` by
//!   handle identity).
//! - [`MAX_ROPE_DEPTH`] — re-export of the body-level depth bound.
//! - [`Interrupted`] / [`INDEX_OF_INTERRUPT_BUDGET`] —
//!   interrupt-aware search primitives shared with the prototype.
//!
//! # Invariants
//! - `len()` is O(1) heap-free via the cached field; constructors
//!   prime it from the body at allocation time and never re-read the
//!   heap.
//! - Derived [`PartialEq`] / [`Hash`] are **handle identity**.
//!   Spec-shaped value equality flows through
//!   [`JsString::equals(other, heap)`] / [`gc_body::equals_string_bodies`].
//! - Reader methods (`to_utf16_vec`, `to_lossy_string`,
//!   `char_code_at`, `index_of`, …) require an explicit
//!   `&otter_gc::GcHeap` parameter; no thread-local heap.
//! - Ordinary string bodies start in moving young space; callers keep values
//!   live across allocation through scoped handles or traced slots.
//! - In-place flattening reads contiguous bodies without constructing roots;
//!   materialization retains the existing traced source and write barrier.
//! - Concatenation preserves the exact `u32` UTF-16 length contract. A wider
//!   sum returns [`StringConcatError::StringTooLong`] before allocation.
//! - The empty string and every one-unit Latin-1 string exist once per heap:
//!   once [`JsString::install_unit_strings`] has run, constructors return
//!   those shared bodies instead of allocating.
//!
//! # See also
//! - <https://tc39.es/ecma262/#sec-ecmascript-language-types-string-type>
//!
//! # Submodules
//! - [`dispatch`] — compile-time `String.<static>` dispatcher used by
//!   the `StringCall` opcode.
//! - [`exotic`] — String exotic object virtual own-property helpers.
//! - [`ops`] — lower-level VM string opcodes (concat, slice, etc.).
//! - [`prototype`] — `String.prototype.*` intrinsic implementations.
//! - [`statics`] — JS-visible static method specs installed on the
//!   `String` constructor object (`fromCharCode`, `fromCodePoint`).

mod code_units;
mod concat;
/// Shared native layout for the primitive concatenation cache.
#[doc(hidden)]
pub mod concat_cache;
pub mod dispatch;
pub(crate) mod exotic;
pub mod gc_body;
pub mod intrinsic;
pub mod number_strings;
pub mod ops;
pub mod prototype;
pub mod statics;

use otter_gc::{GcHeap, OutOfMemory};

pub(crate) use gc_body::eq_str_in;
pub use gc_body::{
    CodeUnits, JS_STRING_BODY_TYPE_TAG, JsStringBody, JsStringBodyRepr, JsStringHandle,
    MAX_ROPE_DEPTH as GC_MAX_ROPE_DEPTH, StringConcatError, alloc_flat_string_body_with_roots,
    alloc_latin1_string_body_with_roots, concat_string_bodies, eq_str, equals_string_bodies,
    flatten_string_body, hash_latin1, hash_utf16, peek_string_hash, slice_string_body, string_hash,
    to_utf16_vec,
};

/// Maximum depth of an unflattened cons rope. Re-export of
/// [`gc_body::MAX_ROPE_DEPTH`] cast to `usize` for callers that still
/// reason in `Vec::with_capacity` units.
pub const MAX_ROPE_DEPTH: usize = gc_body::MAX_ROPE_DEPTH as usize;

/// Stable JS-visible message for the engine's exact string-length ceiling.
pub(crate) const STRING_TOO_LONG_MESSAGE: &str = "Invalid string length";

/// Map the value-model concat outcome onto the interpreter's catchable error
/// contract without conflating a deterministic length overflow with heap OOM.
pub(crate) fn concat_error_to_vm(
    interp: &crate::Interpreter,
    error: StringConcatError,
) -> crate::VmError {
    match error {
        StringConcatError::StringTooLong { .. } => interp.err_range(STRING_TOO_LONG_MESSAGE.into()),
        StringConcatError::OutOfMemory(error) => crate::oom_to_vm(error),
    }
}

/// GC-backed JavaScript string handle.
///
/// A handle plus its `u32` length. `Copy`. Derived [`PartialEq`] /
/// [`Hash`] are handle identity — spec value equality goes through
/// [`Self::equals`]; [`Self::content_hash`] hashes the content.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Hash)]
pub struct JsString {
    /// Strong handle to the body. Traced through the wrapper at every
    /// GC root.
    handle: JsStringHandle,
    /// O(1) heap-free length in UTF-16 code units. Primed at
    /// construction from the body and never re-read.
    cached_len: u32,
}

fn no_extra_roots(_v: &mut dyn FnMut(*mut otter_gc::raw::RawGc)) {}

/// Heap embedder root slot holding the shared unit strings.
const UNIT_STRINGS_SLOT: usize = 1;
/// Slab index of the empty string, after the 256 Latin-1 code units.
/// Index of the shared empty string in the JIT's Latin-1 value table.
pub const EMPTY_STRING_INDEX: usize = 256;

fn latin1_bytes_from_utf16(units: &[u16]) -> Option<Vec<u8>> {
    let mut bytes = Vec::with_capacity(units.len());
    for &unit in units {
        if unit > u8::MAX as u16 {
            return None;
        }
        bytes.push(unit as u8);
    }
    Some(bytes)
}

fn latin1_bytes_from_str(s: &str) -> Option<Vec<u8>> {
    let mut bytes = Vec::with_capacity(s.len());
    for ch in s.chars() {
        let code = ch as u32;
        if code > u8::MAX as u32 {
            return None;
        }
        bytes.push(code as u8);
    }
    Some(bytes)
}

impl JsString {
    /// Wrap an existing string body, such as a hidden class's key, without
    /// allocating.
    pub(crate) fn from_handle(handle: JsStringHandle, heap: &GcHeap) -> Self {
        let cached_len = heap.read_payload(handle, |b| b.len);
        Self { handle, cached_len }
    }

    /// Strong handle to the underlying body. Used by GC tracing and by
    /// downstream collectors that need to compare strings by identity.
    #[must_use]
    pub fn handle(self) -> JsStringHandle {
        self.handle
    }

    /// Stream the string's exact UTF-16 units without flattening.
    pub(crate) fn code_units(self, heap: &GcHeap) -> impl Iterator<Item = u16> + '_ {
        code_units::CodeUnits::new(heap, self.handle)
    }

    /// Trace this wrapper's body handle as a GC slot so a moving collector
    /// rewrites it in place. `cached_len` is content-derived
    /// and never change under a move, so only the handle needs updating. Used
    /// where a `JsString` is stored in a collector-visited slot that is not a
    /// `Value` (e.g. `MapKey::String`).
    pub(crate) fn trace_handle_slot(&self, visitor: &mut otter_gc::raw::SlotVisitor<'_>) {
        if !self.handle.is_null() {
            let p = std::ptr::addr_of!(self.handle) as *mut otter_gc::raw::RawGc;
            visitor(p);
        }
    }
}

/// The single edge a stored string wrapper carries, so a write barrier can
/// remember it against whatever holds the wrapper. The mirror of
/// [`JsString::trace_handle_slot`].
impl otter_gc::GcStore for JsString {
    fn visit_gc_edges(&self, visitor: &mut dyn FnMut(otter_gc::GcEdge)) {
        self.handle.visit_gc_edges(visitor);
    }
}

impl JsString {
    /// Construct a flat WTF-16 string body.
    ///
    /// # Errors
    /// Surfaces [`OutOfMemory`] verbatim.
    pub fn from_utf16_units(units: &[u16], heap: &mut GcHeap) -> Result<Self, OutOfMemory> {
        let mut roots = no_extra_roots;
        Self::from_utf16_units_with_roots(units, heap, &mut roots)
    }

    /// Construct a flat WTF-16 string body while exposing caller roots.
    ///
    /// # Errors
    /// Surfaces [`OutOfMemory`] verbatim.
    pub(crate) fn from_utf16_units_with_roots(
        units: &[u16],
        heap: &mut GcHeap,
        external_visit: &mut otter_gc::heap::RootSlotVisitor<'_>,
    ) -> Result<Self, OutOfMemory> {
        if let Some(shared) = Self::shared_unit_string(units.len(), units.first().copied(), heap) {
            return Ok(shared);
        }
        if let Some(bytes) = latin1_bytes_from_utf16(units) {
            return Self::from_latin1_with_roots(&bytes, heap, external_visit);
        }
        let handle = gc_body::alloc_flat_string_body_with_roots(heap, units, external_visit)?;
        Ok(Self {
            handle,
            cached_len: units.len() as u32,
        })
    }

    /// Construct from a Rust `&str`.
    ///
    /// # Errors
    /// See [`Self::from_utf16_units`].
    pub fn from_str(s: &str, heap: &mut GcHeap) -> Result<Self, OutOfMemory> {
        // ASCII is valid Latin-1 verbatim: byte `i` equals UTF-16 code unit
        // `i`. Take the compact body directly from the UTF-8 bytes.
        if s.is_ascii() {
            return Self::from_latin1(s.as_bytes(), heap);
        }
        if let Some(bytes) = latin1_bytes_from_str(s) {
            return Self::from_latin1(&bytes, heap);
        }
        let units: Vec<u16> = s.encode_utf16().collect();
        Self::from_utf16_units(&units, heap)
    }

    /// Construct from a Rust `&str` while exposing caller roots.
    ///
    /// # Errors
    /// See [`Self::from_utf16_units_with_roots`].
    pub(crate) fn from_str_with_roots(
        s: &str,
        heap: &mut GcHeap,
        external_visit: &mut otter_gc::heap::RootSlotVisitor<'_>,
    ) -> Result<Self, OutOfMemory> {
        if s.is_ascii() {
            return Self::from_latin1_with_roots(s.as_bytes(), heap, external_visit);
        }
        if let Some(bytes) = latin1_bytes_from_str(s) {
            return Self::from_latin1_with_roots(&bytes, heap, external_visit);
        }
        let units: Vec<u16> = s.encode_utf16().collect();
        Self::from_utf16_units_with_roots(&units, heap, external_visit)
    }

    /// The string a property-key spelling stands for: the exact code units,
    /// unpaired surrogates included (see [`crate::wtf16_escape`]).
    ///
    /// # Errors
    /// See [`Self::from_utf16_units`].
    pub(crate) fn from_key_spelling(
        spelling: &str,
        heap: &mut GcHeap,
    ) -> Result<Self, OutOfMemory> {
        if !crate::wtf16_escape::is_escaped(spelling) {
            return Self::from_str(spelling, heap);
        }
        let units: Vec<u16> = crate::wtf16_escape::units(spelling).collect();
        Self::from_utf16_units(&units, heap)
    }

    /// Construct from a Latin-1 / ASCII byte slice. Each byte
    /// zero-extends to a `u16` on read.
    ///
    /// # Errors
    /// Surfaces [`OutOfMemory`] verbatim.
    pub fn from_latin1(bytes: &[u8], heap: &mut GcHeap) -> Result<Self, OutOfMemory> {
        let mut roots = no_extra_roots;
        Self::from_latin1_with_roots(bytes, heap, &mut roots)
    }

    /// Construct a Latin-1 string in old space without collecting or
    /// charging the heap cap (see
    /// [`gc_body::alloc_latin1_string_body_diagnostic`]).
    ///
    /// # Errors
    /// Surfaces [`OutOfMemory`] when old space has no room.
    pub(crate) fn from_latin1_diagnostic(
        bytes: &[u8],
        heap: &mut GcHeap,
    ) -> Result<Self, OutOfMemory> {
        let handle = gc_body::alloc_latin1_string_body_diagnostic(heap, bytes)?;
        Ok(Self {
            handle,
            cached_len: bytes.len() as u32,
        })
    }

    /// Construct from a Latin-1 / ASCII byte slice while exposing caller roots.
    ///
    /// # Errors
    /// Surfaces [`OutOfMemory`] verbatim.
    pub(crate) fn from_latin1_with_roots(
        bytes: &[u8],
        heap: &mut GcHeap,
        external_visit: &mut otter_gc::heap::RootSlotVisitor<'_>,
    ) -> Result<Self, OutOfMemory> {
        Self::from_latin1_at(
            bytes,
            heap,
            otter_gc::SitePlacement::Young(0),
            external_visit,
        )
    }

    /// [`Self::from_latin1_with_roots`] for an allocation site.
    ///
    /// # Errors
    /// Surfaces [`OutOfMemory`] verbatim.
    pub(crate) fn from_latin1_at(
        bytes: &[u8],
        heap: &mut GcHeap,
        placement: otter_gc::SitePlacement,
        external_visit: &mut otter_gc::heap::RootSlotVisitor<'_>,
    ) -> Result<Self, OutOfMemory> {
        let first = bytes.first().map(|&byte| u16::from(byte));
        if let Some(shared) = Self::shared_unit_string(bytes.len(), first, heap) {
            return Ok(shared);
        }
        let handle = gc_body::alloc_latin1_string_body_at(heap, bytes, placement, external_visit)?;
        Ok(Self {
            handle,
            cached_len: bytes.len() as u32,
        })
    }

    /// The shared body of an empty or one-unit Latin-1 string, once installed.
    pub(crate) fn shared_unit_string(
        len: usize,
        first: Option<u16>,
        heap: &GcHeap,
    ) -> Option<Self> {
        let index = match (len, first) {
            (0, _) => EMPTY_STRING_INDEX,
            (1, Some(unit)) if unit <= u16::from(u8::MAX) => usize::from(unit),
            _ => return None,
        };
        let raw = heap.embedder_root(UNIT_STRINGS_SLOT);
        if raw.is_null() {
            return None;
        }
        // SAFETY: only `install_unit_strings` fills this slot, with a value
        // slab whose first `len()` entries are published strings.
        let body = crate::value_slab::body_of(unsafe { raw.cast() })?;
        // SAFETY: `body_of` names the live slab payload.
        let value = unsafe {
            if index >= (*body).len() {
                return None;
            }
            *(*body).values_ptr().add(index)
        };
        value.as_string(heap)
    }

    /// Allocate the heap's shared empty and one-unit Latin-1 strings, once,
    /// each with its content's atom unless it is a digit. Each string is
    /// published into the rooted slab before the next allocation, so a
    /// collection meanwhile keeps every one.
    ///
    /// # Errors
    /// Surfaces [`OutOfMemory`] verbatim.
    /// The shared one-unit Latin-1 strings as `Value` words indexed by
    /// unit, once all are installed; null before. Their slab lives in old
    /// space, which never moves a body, and the collector rewrites its
    /// entries in place, so generated code may keep this address.
    #[must_use]
    pub(crate) fn unit_strings_addr(heap: &GcHeap) -> *const crate::Value {
        let raw = heap.embedder_root(UNIT_STRINGS_SLOT);
        if raw.is_null() {
            return std::ptr::null();
        }
        // SAFETY: only `install_unit_strings` fills this slot, with a value
        // slab of every unit string plus the empty one.
        let Some(body) = crate::value_slab::body_of(unsafe { raw.cast() }) else {
            return std::ptr::null();
        };
        // SAFETY: `body_of` names the live slab payload.
        unsafe {
            if (*body).len() <= EMPTY_STRING_INDEX {
                return std::ptr::null();
            }
            (*body).values_ptr()
        }
    }

    pub(crate) fn install_unit_strings(heap: &mut GcHeap) -> Result<(), OutOfMemory> {
        if !heap.embedder_root(UNIT_STRINGS_SLOT).is_null() {
            return Ok(());
        }
        let slab =
            crate::value_slab::alloc_value_slab(heap, EMPTY_STRING_INDEX + 1, &mut no_extra_roots)?;
        heap.set_embedder_root(UNIT_STRINGS_SLOT, slab.raw());
        for index in 0..=EMPTY_STRING_INDEX {
            let unit = [index as u8];
            let bytes: &[u8] = if index == EMPTY_STRING_INDEX {
                &[]
            } else {
                &unit
            };
            let string = Self::from_latin1(bytes, heap)?;
            // Each carries its content's atom, so strict equality against a
            // literal of the same spelling compares atoms. A digit is a
            // canonical array index, which is never a named key.
            if !bytes.first().is_some_and(u8::is_ascii_digit) {
                let text: String = bytes.iter().map(|&unit| char::from(unit)).collect();
                let atom = crate::isolate_names::names_mut(heap).intern(&text);
                heap.with_payload(string.handle(), |body| body.set_cached_atom(atom));
            }
            // SAFETY: the slot holds the slab installed above, rewritten by
            // any collection the allocation ran.
            let slab: crate::value_slab::ValueSlabHandle =
                unsafe { heap.embedder_root(UNIT_STRINGS_SLOT).cast() };
            let body = crate::value_slab::body_of(slab).expect("installed slab");
            let value = crate::Value::string(string);
            // SAFETY: `index` is below the slab's capacity, and the entry is
            // written before the length publishes it.
            unsafe {
                *(*body).values_ptr().add(index) = value;
                (*body).set_len(index + 1);
            }
            heap.record_write(slab, &value);
        }
        Ok(())
    }

    /// Empty string convenience constructor.
    ///
    /// # Errors
    /// See [`Self::from_utf16_units`].
    pub fn empty(heap: &mut GcHeap) -> Result<Self, OutOfMemory> {
        Self::from_utf16_units(&[], heap)
    }

    /// `"undefined"` convenience constructor. Used by every
    /// `ToString(undefined)` / missing-arg coercion site.
    ///
    /// # Errors
    /// See [`Self::from_latin1`].
    pub fn undefined_str(heap: &mut GcHeap) -> Result<Self, OutOfMemory> {
        Self::from_latin1(b"undefined", heap)
    }

    /// `"null"` convenience constructor. Used by `ToString(null)`.
    ///
    /// # Errors
    /// See [`Self::from_latin1`].
    pub fn null_str(heap: &mut GcHeap) -> Result<Self, OutOfMemory> {
        Self::from_latin1(b"null", heap)
    }

    /// Length in WTF-16 code units (O(1), heap-free).
    #[must_use]
    pub fn len(self) -> u32 {
        self.cached_len
    }

    /// `true` when [`Self::len`] is zero. Heap-free.
    #[must_use]
    pub fn is_empty(self) -> bool {
        self.cached_len == 0
    }

    /// Content hash truncated to 32 bits, computed on first request and
    /// cached in the body. Equal content always hashes equal; pair with
    /// [`Self::equals`] before concluding two strings are equal.
    pub fn content_hash(self, heap: &mut GcHeap) -> u32 {
        gc_body::string_hash(heap, self.handle)
    }

    /// [`Self::content_hash`] for a caller holding only a shared heap.
    #[must_use]
    pub fn peek_content_hash(self, heap: &GcHeap) -> u32 {
        gc_body::peek_string_hash(heap, self.handle)
    }

    /// Concatenate two strings; produces a cons-rope body unless one
    /// side is empty (then returns the other handle unchanged).
    ///
    /// # Errors
    /// Returns [`StringConcatError::StringTooLong`] before allocation when the
    /// exact UTF-16 length would exceed `u32::MAX`, or
    /// [`StringConcatError::OutOfMemory`] when the collector refuses the body.
    pub fn concat(
        left: JsString,
        right: JsString,
        heap: &mut GcHeap,
    ) -> Result<Self, StringConcatError> {
        Self::concat_at(left, right, heap, otter_gc::SitePlacement::Young(0))
    }

    /// [`Self::concat`] whose new body is placed for an allocation site.
    ///
    /// # Errors
    /// As [`Self::concat`].
    pub(crate) fn concat_at(
        left: JsString,
        right: JsString,
        heap: &mut GcHeap,
        placement: otter_gc::SitePlacement,
    ) -> Result<Self, StringConcatError> {
        if right.is_empty() {
            return Ok(left);
        }
        if left.is_empty() {
            return Ok(right);
        }
        let mut left_handle = left.handle;
        let mut right_handle = right.handle;
        let mut scope = otter_gc::RootScope::new(heap);
        // SAFETY: both handle slots precede the scope and remain stationary
        // through every flatten/allocation the rope builder may perform.
        unsafe {
            scope.add_raw_slot(
                (&mut left_handle as *mut JsStringHandle).cast::<otter_gc::raw::RawGc>(),
            );
            scope.add_raw_slot(
                (&mut right_handle as *mut JsStringHandle).cast::<otter_gc::raw::RawGc>(),
            );
        }
        let mut roots = no_extra_roots;
        let handle =
            gc_body::concat_string_bodies(heap, left_handle, right_handle, placement, &mut roots)?;
        let cached_len = heap.read_payload(handle, |b| b.len);
        Ok(Self { handle, cached_len })
    }

    /// O(1) substring view over either flat storage width. Cons sources
    /// materialise only the requested range; see [`gc_body::slice_string_body`].
    ///
    /// # Errors
    /// Surfaces [`OutOfMemory`] verbatim.
    pub fn slice(self, start: u32, length: u32, heap: &mut GcHeap) -> Result<Self, OutOfMemory> {
        // An empty or one-unit Latin-1 result is the heap's shared string:
        // a substring's identity is unobservable, so short tokens cost no
        // allocation.
        let start = start.min(self.cached_len);
        let length = length.min(self.cached_len - start);
        if length <= 1 {
            let first = (length == 1)
                .then(|| self.char_code_at(start, heap))
                .flatten();
            if let Some(shared) = Self::shared_unit_string(length as usize, first, heap) {
                return Ok(shared);
            }
        }
        let mut source = self.handle;
        let mut scope = otter_gc::RootScope::new(heap);
        // SAFETY: `source` precedes the scope and remains stationary through
        // the slice allocation.
        unsafe {
            scope.add_raw_slot((&mut source as *mut JsStringHandle).cast::<otter_gc::raw::RawGc>());
        }
        let mut roots = no_extra_roots;
        let handle = gc_body::slice_string_body(heap, source, start, length, &mut roots)?;
        let cached_len = heap.read_payload(handle, |b| b.len);
        Ok(Self { handle, cached_len })
    }

    /// Realise a rope into a flat body. Returns `self` unchanged when
    /// already flat.
    ///
    /// # Errors
    /// Surfaces [`OutOfMemory`] verbatim.
    pub fn flatten(self, heap: &mut GcHeap) -> Result<Self, OutOfMemory> {
        let mut source = self.handle;
        let mut scope = otter_gc::RootScope::new(heap);
        // SAFETY: `source` precedes the scope and remains stationary through
        // the flatten allocation.
        unsafe {
            scope.add_raw_slot((&mut source as *mut JsStringHandle).cast::<otter_gc::raw::RawGc>());
        }
        let mut roots = no_extra_roots;
        let handle = gc_body::flatten_string_body(heap, source, &mut roots)?;
        Ok(Self {
            handle,
            cached_len: self.cached_len,
        })
    }

    /// Whether the body already reads as one contiguous code-unit run, so
    /// [`Self::flatten_in_place`] would neither allocate nor change it.
    #[must_use]
    pub fn is_contiguous(self, heap: &GcHeap) -> bool {
        gc_body::is_contiguous(heap, self.handle)
    }

    /// Flatten a rope / slice body **in place** so this handle (and every other
    /// handle to the same body) reads as a flat string thereafter. A no-op for
    /// contiguous strings, including collapsed slices, without constructing a
    /// root scope. Used before repeated scans (`indexOf`, `includes`,
    /// `split`) so the body materializes once instead of on every call.
    ///
    /// # Errors
    /// Surfaces [`OutOfMemory`] verbatim.
    pub fn flatten_in_place(self, heap: &mut GcHeap) -> Result<(), OutOfMemory> {
        if self.is_contiguous(heap) {
            return Ok(());
        }
        let mut source = self.handle;
        let mut scope = otter_gc::RootScope::new(heap);
        // SAFETY: `source` precedes the scope and remains stationary through
        // cache/body allocation.
        unsafe {
            scope.add_raw_slot((&mut source as *mut JsStringHandle).cast::<otter_gc::raw::RawGc>());
        }
        let mut roots = no_extra_roots;
        gc_body::flatten_in_place(heap, source, &mut roots)
    }

    /// Body handle for the legacy bridge. Phase B: the wrapper *is*
    /// the handle, so this is a copy.
    ///
    /// # Errors
    /// Never fails today; the result type is preserved so callers can
    /// stay shaped like the Phase A bridge.
    pub fn to_gc_handle(self, _heap: &mut GcHeap) -> Result<JsStringHandle, OutOfMemory> {
        Ok(self.handle)
    }

    /// Build a wrapper around an existing GC body handle. Reads the
    /// body once to prime [`Self::cached_len`].
    ///
    /// # Errors
    /// Never fails today; the result type is preserved for legacy
    /// bridge callers.
    pub fn from_gc_handle(heap: &GcHeap, handle: JsStringHandle) -> Result<Self, OutOfMemory> {
        Ok(Self::from_handle(handle, heap))
    }

    /// Materialise the string into a freshly-allocated `Vec<u16>` of
    /// code units.
    #[must_use]
    pub fn to_utf16_vec(self, heap: &GcHeap) -> Vec<u16> {
        gc_body::to_utf16_vec(heap, self.handle)
    }

    /// Run `f` over a borrow of the string's widened UTF-16 code units,
    /// materialising them at most once onto the body (see
    /// [`gc_body::with_utf16`]). Use instead of [`Self::to_utf16_vec`] on
    /// hot paths that re-scan the same large subject repeatedly and only
    /// need a transient view — `f` must not allocate on the heap while
    /// holding the borrow.
    pub fn with_utf16<R>(self, heap: &GcHeap, f: impl FnOnce(&[u16]) -> R) -> R {
        gc_body::with_utf16(heap, self.handle, f)
    }

    /// Run `f` over the string's code units at their stored width (see
    /// [`gc_body::with_code_units`]): a one-byte string is read as bytes
    /// rather than widened. `f` must not allocate on the heap while holding
    /// the borrow.
    pub fn with_code_units<R>(
        self,
        heap: &GcHeap,
        f: impl FnOnce(gc_body::CodeUnits<'_>) -> R,
    ) -> R {
        gc_body::with_code_units(heap, self.handle, f)
    }

    /// The content as a property-key spelling: every code unit kept, an
    /// unpaired surrogate escaped rather than replaced (see
    /// [`crate::wtf16_escape`]). Distinct strings spell distinct keys, and
    /// [`Self::from_key_spelling`] restores the string.
    #[must_use]
    pub(crate) fn to_key_spelling(self, heap: &GcHeap) -> String {
        fn append_latin1(text: &mut String, bytes: &[u8]) {
            for chunk in bytes.chunks(256) {
                if chunk.is_ascii() {
                    // SAFETY: every byte in this chunk is ASCII.
                    text.push_str(unsafe { std::str::from_utf8_unchecked(chunk) });
                } else {
                    text.extend(chunk.iter().copied().map(char::from));
                }
            }
        }

        let mut text = String::with_capacity(self.cached_len as usize);
        let mut pending = None;
        gc_body::visit_chunks(heap, self.handle, 0, self.cached_len, |chunk| match chunk {
            gc_body::CodeUnits::Utf16(units) => {
                crate::wtf16_escape::append_chunk(&mut text, &mut pending, units)
            }
            gc_body::CodeUnits::Latin1(bytes) if !bytes.is_empty() => {
                if let Some(high) = pending.take() {
                    text.extend(crate::wtf16_escape::escaped_chars(&[high]));
                }
                append_latin1(&mut text, bytes);
            }
            gc_body::CodeUnits::Latin1(_) => {}
        });
        if let Some(high) = pending {
            text.extend(crate::wtf16_escape::escaped_chars(&[high]));
        }
        text
    }

    /// Render as a lossy Rust `String` for display / diagnostics.
    /// Lone surrogates round-trip via `String::from_utf16_lossy`.
    #[must_use]
    pub fn to_lossy_string(self, heap: &GcHeap) -> String {
        // A Latin-1 body maps one byte per code point, so it never carries a
        // surrogate: an all-ASCII body is already valid UTF-8 (a single memcpy),
        // and any other Latin-1 body widens byte→char directly. Both avoid the
        // general path's widen-to-`u16`-then-narrow-`char` round trip — the
        // dominant cost when, e.g., `JSON.parse` lifts a large ASCII input.
        if let Some(s) = self.with_latin1(heap, |bytes| {
            if bytes.is_ascii() {
                // SAFETY: ASCII bytes are valid UTF-8.
                unsafe { String::from_utf8_unchecked(bytes.to_vec()) }
            } else {
                bytes.iter().map(|&b| b as char).collect()
            }
        }) {
            return s;
        }
        let units = gc_body::to_utf16_vec(heap, self.handle);
        String::from_utf16_lossy(&units)
    }

    /// Borrow the underlying Latin-1 bytes when the body is the
    /// Latin-1 variant. The closure receives a borrow scoped to the
    /// payload read.
    #[must_use]
    pub fn with_latin1<F, R>(self, heap: &GcHeap, f: F) -> Option<R>
    where
        F: FnOnce(&[u8]) -> R,
    {
        gc_body::with_latin1(heap, self.handle, f)
    }

    /// `true` when content comparisons can read this body in place without
    /// materialising a temporary UTF-16 vector.
    #[must_use]
    pub fn is_flat_or_latin1(self, heap: &GcHeap) -> bool {
        gc_body::is_contiguous(heap, self.handle)
    }

    /// Code-unit at `index`, or `None` for out-of-range. Walks the
    /// body iteratively — no allocation.
    #[must_use]
    pub fn char_code_at(self, index: u32, heap: &GcHeap) -> Option<u16> {
        if index >= self.cached_len {
            return None;
        }
        enum Step {
            Found(u16),
            Descend(JsStringHandle, u32),
        }
        let mut handle = self.handle;
        let mut idx = index;
        loop {
            let step = heap.read_payload(handle, |body| match body.repr() {
                JsStringBodyRepr::SeqFlat => Step::Found(body.seq_flat_units()[idx as usize]),
                JsStringBodyRepr::SeqLatin1 => {
                    Step::Found(u16::from(body.seq_latin1_bytes()[idx as usize]))
                }
                JsStringBodyRepr::Sliced { parent, start } => Step::Descend(parent, start + idx),
                JsStringBodyRepr::Cons { left, right, .. } => {
                    let left_len = heap.read_payload(left, |b| b.len);
                    if idx < left_len {
                        Step::Descend(left, idx)
                    } else {
                        Step::Descend(right, idx - left_len)
                    }
                }
            });
            match step {
                Step::Found(unit) => return Some(unit),
                Step::Descend(h, i) => {
                    handle = h;
                    idx = i;
                }
            }
        }
    }

    /// Code point starting at a UTF-16 index, preserving lone surrogates.
    pub(crate) fn code_point_at(self, index: u32, heap: &GcHeap) -> Option<u32> {
        let first = self.char_code_at(index, heap)?;
        if (0xd800..0xdc00).contains(&first)
            && let Some(second) = self.char_code_at(index + 1, heap)
            && (0xdc00..0xe000).contains(&second)
        {
            return Some(
                0x1_0000 + ((u32::from(first) - 0xd800) << 10) + (u32::from(second) - 0xdc00),
            );
        }
        Some(u32::from(first))
    }

    /// Value equality on code units. Fast-paths handle identity and
    /// cached-length mismatch before delegating to
    /// [`gc_body::equals_string_bodies`].
    #[must_use]
    pub fn equals(self, other: JsString, heap: &GcHeap) -> bool {
        if self.handle == other.handle {
            return true;
        }
        if self.cached_len != other.cached_len {
            return false;
        }
        gc_body::equals_string_bodies(heap, self.handle, other.handle)
    }

    /// Content equality against a Rust string, without allocating.
    /// Code-unit comparison: `s` is transcoded to UTF-16 on the fly,
    /// so non-ASCII literals compare correctly too.
    #[must_use]
    pub fn eq_str(self, s: &str, heap: &GcHeap) -> bool {
        if (self.cached_len as usize) > s.len() {
            // A UTF-16 unit never encodes from more than one UTF-8
            // byte's worth of `s`, so more units than bytes can never
            // match. Cheap reject before the body walk.
            return false;
        }
        gc_body::eq_str(heap, self.handle, s)
    }

    /// Find `needle` starting at code-unit `from`. Returns the match
    /// position or `None`.
    ///
    /// `interrupt` is consulted every
    /// [`INDEX_OF_INTERRUPT_BUDGET`] iterations; a tripped flag
    /// produces an [`Interrupted`] sentinel.
    ///
    /// Spec: <https://tc39.es/ecma262/#sec-string.prototype.indexof>
    pub fn index_of(
        self,
        needle: JsString,
        from: u32,
        interrupt: Option<&crate::InterruptFlag>,
        heap: &GcHeap,
    ) -> Result<Option<u32>, Interrupted> {
        let n_len = needle.cached_len;
        if n_len == 0 {
            return Ok(Some(from.min(self.cached_len)));
        }
        let h_len = self.cached_len;
        if h_len < n_len {
            return Ok(None);
        }
        let last_start = h_len - n_len;
        if from > last_start {
            return Ok(None);
        }
        if let Some(result) = try_with_two_latin1(self, needle, heap, |h_bytes, n_bytes| {
            latin1_index_of(
                h_bytes,
                n_bytes,
                from as usize,
                last_start as usize,
                interrupt,
            )
        }) {
            return result;
        }
        let haystack = gc_body::to_utf16_vec(heap, self.handle);
        let needle_units = gc_body::to_utf16_vec(heap, needle.handle);
        utf16_index_of(
            &haystack,
            &needle_units,
            from as usize,
            last_start as usize,
            interrupt,
        )
    }

    /// Find the **last** occurrence of `needle` at or before
    /// `position`. Returns `None` when no match exists.
    ///
    /// Spec: <https://tc39.es/ecma262/#sec-string.prototype.lastindexof>
    pub fn last_index_of(
        self,
        needle: JsString,
        position: u32,
        interrupt: Option<&crate::InterruptFlag>,
        heap: &GcHeap,
    ) -> Result<Option<u32>, Interrupted> {
        let n_len = needle.cached_len;
        let h_len = self.cached_len;
        if n_len == 0 {
            return Ok(Some(position.min(h_len)));
        }
        if h_len < n_len {
            return Ok(None);
        }
        let max_start = h_len - n_len;
        let last_start = position.min(max_start);
        if let Some(result) = try_with_two_latin1(self, needle, heap, |h_bytes, n_bytes| {
            latin1_last_index_of(h_bytes, n_bytes, last_start as usize, interrupt)
        }) {
            return result;
        }
        let haystack = gc_body::to_utf16_vec(heap, self.handle);
        let needle_units = gc_body::to_utf16_vec(heap, needle.handle);
        utf16_last_index_of(&haystack, &needle_units, last_start as usize, interrupt)
    }

    /// `true` when this string starts with `prefix` at offset `from`.
    ///
    /// Spec: <https://tc39.es/ecma262/#sec-string.prototype.startswith>
    #[must_use]
    pub fn starts_with(self, prefix: JsString, from: u32, heap: &GcHeap) -> bool {
        let p_len = prefix.cached_len;
        if p_len == 0 {
            return true;
        }
        if from.saturating_add(p_len) > self.cached_len {
            return false;
        }
        if let Some(result) = try_with_two_latin1(self, prefix, heap, |h, p| {
            let from = from as usize;
            let p_len = p_len as usize;
            h[from..from + p_len] == *p
        }) {
            return result;
        }
        let haystack = gc_body::to_utf16_vec(heap, self.handle);
        let prefix_units = gc_body::to_utf16_vec(heap, prefix.handle);
        let from = from as usize;
        let p_len = p_len as usize;
        haystack[from..from + p_len] == prefix_units[..]
    }

    /// `true` when this string ends with `suffix`. `end_position`
    /// caps the haystack to the first `end_position` code units —
    /// matches `String.prototype.endsWith` semantics.
    #[must_use]
    pub fn ends_with(self, suffix: JsString, end_position: u32, heap: &GcHeap) -> bool {
        let total = self.cached_len.min(end_position);
        let s_len = suffix.cached_len;
        if s_len > total {
            return false;
        }
        self.starts_with(suffix, total - s_len, heap)
    }

    /// Lexicographic code-unit comparison used by `<`, `<=`, `>`,
    /// `>=` for two strings.
    #[must_use]
    pub fn compare_lex(self, other: JsString, heap: &GcHeap) -> std::cmp::Ordering {
        gc_body::compare_string_bodies(heap, self.handle, other.handle)
    }
}

fn try_with_two_latin1<F, R>(a: JsString, b: JsString, heap: &GcHeap, f: F) -> Option<R>
where
    F: FnOnce(&[u8], &[u8]) -> R,
{
    a.with_latin1(heap, |a_bytes| {
        b.with_latin1(heap, |b_bytes| f(a_bytes, b_bytes))
    })
    .flatten()
}

/// Loop-iteration budget at which `index_of` checks the interrupt
/// flag. Matches the foundation plan's "every 4096 iterations" rule
/// for native loops.
pub const INDEX_OF_INTERRUPT_BUDGET: u32 = 4096;

/// Latin-1 index_of fast path: SWAR scan for the needle's first
/// byte, then verify the candidate via slice equality.
fn latin1_index_of(
    haystack: &[u8],
    needle: &[u8],
    from: usize,
    last_start: usize,
    interrupt: Option<&crate::InterruptFlag>,
) -> Result<Option<u32>, Interrupted> {
    debug_assert!(!needle.is_empty());
    debug_assert!(last_start < haystack.len());
    debug_assert!(last_start + needle.len() <= haystack.len());
    let first = needle[0];
    let n_len = needle.len();
    let mut search_start = from;
    let mut steps: u32 = 0;
    while search_start <= last_start {
        let Some(rel) = crate::swar::find_byte(&haystack[search_start..=last_start], first, 0)
        else {
            return Ok(None);
        };
        let i = search_start + rel;
        if haystack[i..i + n_len] == *needle {
            return Ok(Some(i as u32));
        }
        steps = steps.saturating_add(rel as u32 + 1);
        if steps >= INDEX_OF_INTERRUPT_BUDGET {
            if let Some(flag) = interrupt
                && flag.is_set()
            {
                return Err(Interrupted);
            }
            steps = 0;
        }
        search_start = i + 1;
    }
    Ok(None)
}

/// Latin-1 last_index_of fast path: SWAR rfind for the needle's
/// first byte, then verify the candidate via slice equality.
fn latin1_last_index_of(
    haystack: &[u8],
    needle: &[u8],
    last_start: usize,
    interrupt: Option<&crate::InterruptFlag>,
) -> Result<Option<u32>, Interrupted> {
    debug_assert!(!needle.is_empty());
    debug_assert!(last_start + needle.len() <= haystack.len());
    let first = needle[0];
    let n_len = needle.len();
    let mut search_end = last_start + 1;
    let mut steps: u32 = 0;
    while search_end > 0 {
        let Some(i) = crate::swar::rfind_byte(&haystack[..search_end], first) else {
            return Ok(None);
        };
        if haystack[i..i + n_len] == *needle {
            return Ok(Some(i as u32));
        }
        steps = steps.saturating_add((search_end - i) as u32);
        if steps >= INDEX_OF_INTERRUPT_BUDGET {
            if let Some(flag) = interrupt
                && flag.is_set()
            {
                return Err(Interrupted);
            }
            steps = 0;
        }
        if i == 0 {
            return Ok(None);
        }
        search_end = i;
    }
    Ok(None)
}

/// UTF-16 last_index_of with SWAR-assisted reverse candidate scan.
fn utf16_last_index_of(
    haystack: &[u16],
    needle: &[u16],
    last_start: usize,
    interrupt: Option<&crate::InterruptFlag>,
) -> Result<Option<u32>, Interrupted> {
    debug_assert!(!needle.is_empty());
    debug_assert!(last_start + needle.len() <= haystack.len());
    let first = needle[0];
    let n_len = needle.len();
    let mut search_end = last_start + 1;
    let mut steps: u32 = 0;
    while search_end > 0 {
        let Some(i) = crate::swar::rfind_u16(&haystack[..search_end], first) else {
            return Ok(None);
        };
        if haystack[i..i + n_len] == *needle {
            return Ok(Some(i as u32));
        }
        steps = steps.saturating_add((search_end - i) as u32);
        if steps >= INDEX_OF_INTERRUPT_BUDGET {
            if let Some(flag) = interrupt
                && flag.is_set()
            {
                return Err(Interrupted);
            }
            steps = 0;
        }
        if i == 0 {
            return Ok(None);
        }
        search_end = i;
    }
    Ok(None)
}

/// UTF-16 index_of with SWAR-assisted candidate scan.
fn utf16_index_of(
    haystack: &[u16],
    needle: &[u16],
    from: usize,
    last_start: usize,
    interrupt: Option<&crate::InterruptFlag>,
) -> Result<Option<u32>, Interrupted> {
    debug_assert!(!needle.is_empty());
    debug_assert!(last_start < haystack.len());
    debug_assert!(last_start + needle.len() <= haystack.len());
    let first = needle[0];
    let n_len = needle.len();
    let mut search_start = from;
    let mut steps: u32 = 0;
    while search_start <= last_start {
        let Some(rel) = crate::swar::find_u16(&haystack[search_start..=last_start], first, 0)
        else {
            return Ok(None);
        };
        let i = search_start + rel;
        if haystack[i..i + n_len] == *needle {
            return Ok(Some(i as u32));
        }
        steps = steps.saturating_add(rel as u32 + 1);
        if steps >= INDEX_OF_INTERRUPT_BUDGET {
            if let Some(flag) = interrupt
                && flag.is_set()
            {
                return Err(Interrupted);
            }
            steps = 0;
        }
        search_start = i + 1;
    }
    Ok(None)
}

/// Sentinel returned by [`JsString::index_of`] when the runtime
/// interrupt flag was observed. Carries no payload — callers
/// translate it to `VmError::Interrupted`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Interrupted;

impl std::fmt::Display for Interrupted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("interrupted")
    }
}

impl std::error::Error for Interrupted {}

#[cfg(test)]
mod tests {
    use super::*;

    unsafe fn root_string(scope: &mut otter_gc::RootScope, string: &mut JsString) {
        // SAFETY: callers keep `string` stationary until `scope` drops.
        unsafe {
            scope.add_raw_slot(
                (&mut string.handle as *mut JsStringHandle).cast::<otter_gc::raw::RawGc>(),
            );
        }
    }

    fn h() -> GcHeap {
        GcHeap::new().expect("gc heap")
    }

    #[test]
    fn from_str_roundtrip() {
        let mut heap = h();
        let s = JsString::from_str("abc", &mut heap).unwrap();
        assert_eq!(s.len(), 3);
        assert_eq!(s.to_lossy_string(&heap), "abc");
    }

    #[test]
    fn from_str_latin1_supplement_uses_latin1_body() {
        let mut heap = h();
        let s = JsString::from_str("éÿ", &mut heap).unwrap();
        assert_eq!(s.len(), 2);
        assert_eq!(s.to_lossy_string(&heap), "éÿ");
        heap.read_payload(s.handle, |body| match body.repr() {
            JsStringBodyRepr::SeqLatin1 => assert_eq!(body.seq_latin1_bytes(), &[0xe9, 0xff]),
            other => panic!("expected a latin1 body, got {other:?}"),
        });
    }

    #[test]
    fn from_utf16_units_compacts_latin1_body() {
        let mut heap = h();
        let s = JsString::from_utf16_units(&[0x41, 0x00ff], &mut heap).unwrap();
        assert_eq!(s.to_utf16_vec(&heap), vec![0x41, 0x00ff]);
        heap.read_payload(s.handle, |body| match body.repr() {
            JsStringBodyRepr::SeqLatin1 => assert_eq!(body.seq_latin1_bytes(), &[0x41, 0xff]),
            other => panic!("expected a latin1 body, got {other:?}"),
        });
    }

    #[test]
    fn long_utf16_latin1_units_use_byte_storage() {
        let mut heap = h();
        let units = vec![0x00e9; 64];
        let s = JsString::from_utf16_units(&units, &mut heap).unwrap();
        assert_eq!(s.to_utf16_vec(&heap), units);
        heap.read_payload(s.handle, |body| match body.repr() {
            JsStringBodyRepr::SeqLatin1 => {
                let bytes = body.seq_latin1_bytes();
                assert_eq!(bytes.len(), 64);
                assert!(bytes.iter().all(|&b| b == 0xe9));
            }
            other => panic!("expected latin1 byte storage, got {other:?}"),
        });
    }

    #[test]
    fn to_gc_handle_round_trips_through_real_heap() {
        let mut gc = GcHeap::new().expect("gc heap");
        let original = JsString::from_str("hello world", &mut gc).unwrap();
        let handle = original.to_gc_handle(&mut gc).expect("to_gc_handle");
        let back = JsString::from_gc_handle(&gc, handle).expect("from_gc_handle");
        assert_eq!(back.len(), original.len());
        assert_eq!(back.to_lossy_string(&gc), original.to_lossy_string(&gc));
    }

    #[test]
    fn latin1_thin_roundtrip() {
        let mut heap = h();
        let thin = JsString::from_latin1(b"abc", &mut heap).unwrap();
        assert_eq!(thin.len(), 3);
        assert_eq!(thin.to_lossy_string(&heap), "abc");
        assert_eq!(thin.char_code_at(0, &heap), Some(b'a' as u16));
        assert_eq!(thin.char_code_at(1, &heap), Some(b'b' as u16));
        assert_eq!(thin.char_code_at(2, &heap), Some(b'c' as u16));
        assert_eq!(thin.char_code_at(3, &heap), None);
    }

    #[test]
    fn latin1_equals_flat_for_ascii() {
        let mut heap = h();
        let mut thin = JsString::from_latin1(b"hello", &mut heap).unwrap();
        let mut roots = otter_gc::RootScope::new(&mut heap);
        // SAFETY: `thin` remains stationary through the second allocation.
        unsafe { root_string(&mut roots, &mut thin) };
        let flat = JsString::from_str("hello", &mut heap).unwrap();
        assert!(thin.equals(flat, &heap));
        assert!(flat.equals(thin, &heap));
    }

    #[test]
    fn latin1_slice_stays_thin() {
        let mut heap = h();
        let thin = JsString::from_latin1(b"abcdef", &mut heap).unwrap();
        let mid = thin.slice(1, 3, &mut heap).unwrap();
        assert_eq!(mid.len(), 3);
        assert_eq!(mid.to_lossy_string(&heap), "bcd");
    }

    #[test]
    fn equality_on_flat() {
        let mut heap = h();
        let mut a = JsString::from_str("abc", &mut heap).unwrap();
        let mut roots = otter_gc::RootScope::new(&mut heap);
        // SAFETY: every registered string remains stationary.
        unsafe { root_string(&mut roots, &mut a) };
        let mut b = JsString::from_str("abc", &mut heap).unwrap();
        // SAFETY: `b` remains stationary through the next allocation.
        unsafe { root_string(&mut roots, &mut b) };
        let c = JsString::from_str("abd", &mut heap).unwrap();
        assert!(a.equals(b, &heap));
        assert!(!a.equals(c, &heap));
    }

    #[test]
    fn concat_produces_cons_node() {
        // Concatenations whose result fits the inline-latin1 cap flatten in
        // place; a `Cons` node is built only past it, so the operands here are
        // deliberately long enough to exceed it.
        let mut heap = h();
        let mut a = JsString::from_str("aaaaaaaaaaaaaaaa", &mut heap).unwrap();
        let mut roots = otter_gc::RootScope::new(&mut heap);
        // SAFETY: `a` remains stationary through the second allocation.
        unsafe { root_string(&mut roots, &mut a) };
        let b = JsString::from_str("bbbbbbbbbbbbbbbb", &mut heap).unwrap();
        let ab = JsString::concat(a, b, &mut heap).unwrap();
        assert_eq!(ab.len(), 32);
        assert_eq!(
            ab.to_lossy_string(&heap),
            "aaaaaaaaaaaaaaaabbbbbbbbbbbbbbbb"
        );
        heap.read_payload(ab.handle(), |body| {
            assert!(matches!(body.repr(), JsStringBodyRepr::Cons { .. }));
        });
    }

    #[test]
    fn concat_rejects_the_32nd_doubling_before_allocation() {
        let mut heap = h();
        let mut rope = JsString::from_str("a", &mut heap).unwrap();
        let mut roots = otter_gc::RootScope::new(&mut heap);
        // SAFETY: `rope` remains stationary and is updated in place by every
        // loop assignment.
        unsafe { root_string(&mut roots, &mut rope) };
        for _ in 0..31 {
            rope = JsString::concat(rope, rope, &mut heap).unwrap();
        }
        assert_eq!(rope.len(), 1_u32 << 31);

        let allocated_before = heap.gc_stats().alloc_bytes_total;
        let error = JsString::concat(rope, rope, &mut heap).unwrap_err();
        let allocated_after = heap.gc_stats().alloc_bytes_total;
        assert_eq!(
            error,
            StringConcatError::StringTooLong {
                left_len: 1_u32 << 31,
                right_len: 1_u32 << 31,
            }
        );
        assert_eq!(
            allocated_after, allocated_before,
            "length overflow must fail before allocating a rope node"
        );

        let mut reusable_left = JsString::from_str("still", &mut heap).unwrap();
        // SAFETY: the left operand remains stationary through right allocation.
        unsafe { root_string(&mut roots, &mut reusable_left) };
        let reusable_right = JsString::from_str("-usable", &mut heap).unwrap();
        let reusable = JsString::concat(reusable_left, reusable_right, &mut heap).unwrap();
        assert_eq!(reusable.to_lossy_string(&heap), "still-usable");
    }

    #[test]
    fn concat_loop_is_linear() {
        // Build s += "abcd" 1000 times. Each step is O(1) cons work.
        let mut heap = h();
        let mut s = JsString::empty(&mut heap).unwrap();
        let mut roots = otter_gc::RootScope::new(&mut heap);
        // SAFETY: both loop operands remain stationary while the scope lives.
        unsafe { root_string(&mut roots, &mut s) };
        let mut piece = JsString::from_str("abcd", &mut heap).unwrap();
        // SAFETY: `piece` remains stationary while the scope lives.
        unsafe { root_string(&mut roots, &mut piece) };
        for _ in 0..1_000 {
            s = JsString::concat(s, piece, &mut heap).unwrap();
        }
        assert_eq!(s.len(), 4_000);
        assert_eq!(s.to_lossy_string(&heap).len(), 4_000);
    }

    #[test]
    fn slice_returns_view_for_flat_parent() {
        let mut heap = h();
        // Include one non-Latin-1 code unit so the constructor must keep a
        // Flat UTF-16 parent; slicing Latin-1 collapses into a fresh compact
        // body and would not exercise the Sliced-over-Flat path.
        // A range longer than an inline body stays a view.
        let mut units = vec![0x0100];
        units.extend(b"abcdefghijklmnopqrst".iter().map(|&b| u16::from(b)));
        let mut s = JsString::from_utf16_units(&units, &mut heap).unwrap();
        let mut roots = otter_gc::RootScope::new(&mut heap);
        // SAFETY: `s` remains stationary through slice allocation.
        unsafe { root_string(&mut roots, &mut s) };
        let sliced = s.slice(1, 20, &mut heap).unwrap();
        assert_eq!(sliced.len(), 20);
        assert_eq!(sliced.to_lossy_string(&heap), "abcdefghijklmnopqrst");
        heap.read_payload(sliced.handle(), |body| {
            assert!(matches!(body.repr(), JsStringBodyRepr::Sliced { .. }));
        });
    }

    #[test]
    fn slice_of_cons_flattens() {
        let mut heap = h();
        let mut a = JsString::from_str("ab", &mut heap).unwrap();
        let mut roots = otter_gc::RootScope::new(&mut heap);
        // SAFETY: registered strings remain stationary.
        unsafe { root_string(&mut roots, &mut a) };
        let b = JsString::from_str("cd", &mut heap).unwrap();
        let mut cons = JsString::concat(a, b, &mut heap).unwrap();
        // SAFETY: `cons` remains stationary through slice allocation.
        unsafe { root_string(&mut roots, &mut cons) };
        let sliced = cons.slice(1, 2, &mut heap).unwrap();
        assert_eq!(sliced.to_lossy_string(&heap), "bc");
    }

    #[test]
    fn char_code_at_walks_rope() {
        let mut heap = h();
        let mut a = JsString::from_str("ab", &mut heap).unwrap();
        let mut roots = otter_gc::RootScope::new(&mut heap);
        // SAFETY: `a` remains stationary through the second allocation.
        unsafe { root_string(&mut roots, &mut a) };
        let b = JsString::from_str("cd", &mut heap).unwrap();
        let cons = JsString::concat(a, b, &mut heap).unwrap();
        assert_eq!(cons.char_code_at(0, &heap), Some(b'a' as u16));
        assert_eq!(cons.char_code_at(2, &heap), Some(b'c' as u16));
        assert_eq!(cons.char_code_at(4, &heap), None);
    }

    #[test]
    fn surrogate_round_trip() {
        let mut heap = h();
        let units: [u16; 2] = [0xD800, 0xDC00];
        let s = JsString::from_utf16_units(&units, &mut heap).unwrap();
        assert_eq!(s.len(), 2);
        assert_eq!(s.char_code_at(0, &heap), Some(0xD800));
        assert_eq!(s.char_code_at(1, &heap), Some(0xDC00));
        assert_eq!(s.to_utf16_vec(&heap), units);
    }

    #[test]
    fn flatten_is_iterative_on_deep_rope() {
        let mut heap = h();
        let mut leaf = JsString::from_str("ab", &mut heap).unwrap();
        let mut acc = leaf;
        let mut roots = otter_gc::RootScope::new(&mut heap);
        // SAFETY: both slots remain stationary and `acc` is updated in place.
        unsafe {
            root_string(&mut roots, &mut leaf);
            root_string(&mut roots, &mut acc);
        }
        for _ in 0..(MAX_ROPE_DEPTH * 2) {
            acc = JsString::concat(acc, leaf, &mut heap).unwrap();
        }
        let len = acc.len();
        let flat = acc.flatten(&mut heap).unwrap();
        assert_eq!(flat.len(), len);
    }

    #[test]
    fn joining_two_saturated_ropes_preserves_the_depth_bound() {
        let mut heap = h();
        let mut leaf =
            JsString::from_str("longer than the short concat cutoff", &mut heap).unwrap();
        let mut chain = leaf;
        let mut roots = otter_gc::RootScope::new(&mut heap);
        // SAFETY: these named slots remain stationary until the scope drops.
        unsafe {
            root_string(&mut roots, &mut leaf);
            root_string(&mut roots, &mut chain);
        }
        for _ in 0..MAX_ROPE_DEPTH {
            chain = JsString::concat(chain, leaf, &mut heap).unwrap();
        }
        let depth = |heap: &GcHeap, text: JsString| {
            heap.read_payload(text.handle(), |body| usize::from(body.depth()))
        };
        assert_eq!(depth(&heap, chain), MAX_ROPE_DEPTH);
        let joined = JsString::concat(chain, chain, &mut heap).unwrap();
        assert!(depth(&heap, joined) <= MAX_ROPE_DEPTH);
        assert_eq!(
            joined.to_utf16_vec(&heap),
            chain.to_utf16_vec(&heap).repeat(2)
        );
    }

    #[test]
    fn empty_concat_is_identity() {
        let mut heap = h();
        let mut a = JsString::from_str("abc", &mut heap).unwrap();
        let mut roots = otter_gc::RootScope::new(&mut heap);
        // SAFETY: `a` remains stationary through empty-string allocation and
        // both identity checks.
        unsafe { root_string(&mut roots, &mut a) };
        let empty = JsString::empty(&mut heap).unwrap();
        let r1 = JsString::concat(a, empty, &mut heap).unwrap();
        let r2 = JsString::concat(empty, a, &mut heap).unwrap();
        assert_eq!(r1.to_lossy_string(&heap), "abc");
        assert_eq!(r2.to_lossy_string(&heap), "abc");
    }
}
