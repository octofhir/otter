//! JavaScript `RegExp` value, backed by the configured matcher engine.
//!
//! `JsRegExp` is a GC-managed handle. The body references a typed matcher,
//! original pattern, parsed flags, and `lastIndex`. The matcher is a GC leaf:
//! it owns external allocations that are not traced and are not counted against
//! the Otter heap cap.
//!
//! The matcher does not model the JavaScript `g` (global) or `y` (sticky)
//! flags — those are stateful and live above the engine per spec. We model both
//! flags here through [`JsRegExp::flag_global`] / [`JsRegExp::flag_sticky`] and
//! the `lastIndex` cell plus descriptor flags; method implementations consult
//! these during pattern execution.
//!
//! # Contents
//! - [`JsRegExp`] — the cheap-to-clone handle used in [`crate::Value`].
//! - [`JsRegExpBody`] — GC-managed compiled regex payload.
//! - [`RegExpFlags`] — parsed flag bits.
//! - [`RegexCompileCache`] keeps pinned programs in the heap root set.
//! - [`compile`] — pattern + flag-string → engine, surfaced as
//!   [`RegExpError`] on failure.
//!
//! # Invariants
//! - One pinned pattern cell owns each matcher. Its image starts empty
//!   and the snapshot record restores the program before JS can observe it.
//! - The flag string is restricted to the ASCII subset `"dgimsuvy"` —
//!   the compiler validates this at intern time.
//! - `last_index` is interior-mutable but never stashed across
//!   reentrant calls; native methods refresh it before returning.
//! - Every operation that reads or mutates the body receives an
//!   explicit [`otter_gc::GcHeap`].
//! - Snapshot restores share immutable matcher data and start with fresh
//!   native tier state. The copied GC body owns its own last index.
//! - Generated literals and heap images use the same typed record writer.
//! - A null expando edge and a hole prototype denote absent overrides. The
//!   JavaScript null and undefined values remain distinct from the hole.
//! - Cloning a [`JsRegExp`] shares the compiled engine and the
//!   `last_index` cell through the same GC body.
//!
//! # See also
//! - <https://tc39.es/ecma262/#sec-regexp-regular-expression-objects>

impl crate::heap_read::RootData for RegExpFlags {}

use crate::heap_read::CurrentMutation as _;
use crate::heap_read::CurrentPayload as _;
use crate::heap_read::RootCurrent as _;
use std::cell::Cell;

use engine::Regex;
use otter_gc::BodyTracer;
use otter_gc::raw::RawGc;

/// VM-agnostic matching with owned result batches and exact work accounting.
pub(crate) mod engine;

/// What one RegExp search takes from its isolate: the backtrack points it may
/// explore and the matcher buffers every search of the isolate reuses.
///
/// The buffers sit in a cell the search empties while it runs and refills
/// when it ends, so a search needs only a shared borrow next to the heap's.
pub(crate) struct RegexSearch<'a> {
    step_limit: u64,
    scratch: &'a std::cell::Cell<otter_regex::MatchScratch>,
}

impl<'a> RegexSearch<'a> {
    pub(crate) fn new(
        step_limit: u64,
        scratch: &'a std::cell::Cell<otter_regex::MatchScratch>,
    ) -> Self {
        Self {
            step_limit,
            scratch,
        }
    }
}

/// Per-isolate cache of compiled regex programs.
///
/// Owned by the [`crate::Interpreter`] (one per isolate) — **not** a
/// process- or thread-global, so it never bleeds compiled state across
/// isolates that share a worker thread, and it is dropped with its
/// isolate. The same regex literal re-evaluated in a hot loop (or
/// `new RegExp(samePattern)`) is the common case; recompiling a large
/// pattern (e.g. the multi-kilobyte Unicode-property classes test262's
/// `nativeFunctionMatcher` rebuilds on every call) dominated runtime. A
/// cache hit shares the compiled pattern's cell instead of re-parsing and
/// re-lowering it.
///
/// # Invariants
/// - A [`RegExpPatternBody`] is a pure function of `(pattern, engine-relevant
///   flags)` and carries no isolate-specific state, so sharing it between
///   RegExp objects is always sound.
/// - The cached cells are roots ([`Self::cells_for_trace`]) until the cache
///   drops them; a RegExp keeps its own cell alive through its body.
/// - Bounded: once [`Self::CAP`] distinct programs are cached the table
///   is cleared wholesale, so a generator of unique patterns cannot grow
///   it without bound while the hot-loop fast path stays intact.
#[derive(Debug, Default)]
pub(crate) struct RegexCompileCache {
    len: usize,
    /// Keyed by the five engine-relevant flag bits, then pattern code units.
    by_flags:
        rustc_hash::FxHashMap<CompileKey, rustc_hash::FxHashMap<Box<[u16]>, RegExpPatternHandle>>,
}

/// Engine-relevant flag bits that select a distinct compiled program.
/// `g`/`y`/`d` never reach the matcher, so two patterns sharing these
/// five bits compile to the identical program.
type CompileKey = (bool, bool, bool, bool, bool);

impl RegexCompileCache {
    /// Maximum distinct cached programs before the cache is cleared.
    const CAP: usize = 1024;

    /// The cell of the compiled program for `(source, flags)`, compiling
    /// and caching it on a miss.
    pub(crate) fn get_or_compile(
        heap: &mut otter_gc::GcHeap,
        pattern_utf16: &[u16],
        flags: RegExpFlags,
    ) -> Result<RegExpPatternHandle, RegExpError> {
        let key: CompileKey = (
            flags.ignore_case,
            flags.multiline,
            flags.dot_all,
            flags.unicode,
            flags.unicode_sets,
        );
        if let Some(hit) = crate::gc_trace::HeapRoots::of(heap)
            .cached
            .regex_compile_cache
            .by_flags
            .get(&key)
            .and_then(|by_source| by_source.get(pattern_utf16))
        {
            return Ok(*hit);
        }
        let cell = RegExpPatternBody::compile(heap, pattern_utf16, flags)?;
        // Compilation may collect. Reborrow the cache only once the cell exists.
        let cache = &mut heap
            .isolate_roots_mut::<crate::gc_trace::HeapRoots>()
            .cached
            .regex_compile_cache;
        if cache.len >= Self::CAP {
            cache.by_flags.clear();
            cache.len = 0;
        }
        cache.len += 1;
        cache
            .by_flags
            .entry(key)
            .or_default()
            .insert(pattern_utf16.into(), cell);
        Ok(cell)
    }

    /// Root-tracing view of the cached cells.
    pub(crate) fn cells_for_trace(&self) -> impl Iterator<Item = &RegExpPatternHandle> {
        self.by_flags
            .values()
            .flat_map(|by_source| by_source.values())
    }
}

/// The engine-relevant flags of a compiled program as one byte, for the
/// snapshot's pattern records.
pub(crate) fn engine_flag_bits(flags: otter_regex::Flags) -> u8 {
    u8::from(flags.ignore_case)
        | u8::from(flags.multiline) << 1
        | u8::from(flags.dot_all) << 2
        | u8::from(flags.unicode) << 3
        | u8::from(flags.unicode_sets) << 4
}

/// The flags [`engine_flag_bits`] encoded.
pub(crate) fn engine_flags_from_bits(bits: u8) -> otter_regex::Flags {
    otter_regex::Flags {
        ignore_case: bits & 1 != 0,
        multiline: bits & 2 != 0,
        dot_all: bits & 4 != 0,
        unicode: bits & 8 != 0,
        unicode_sets: bits & 16 != 0,
    }
}

/// Reserved [`otter_gc::SafeTraceable::TYPE_TAG`] for [`RegExpPatternBody`].
pub const REGEXP_PATTERN_TYPE_TAG: u8 = 0x32;

/// GC handle to a compiled pattern's cell.
pub type RegExpPatternHandle = otter_gc::Gc<RegExpPatternBody>;

/// What one regex literal site resolved once: its program cell, its flags
/// and whether its RegExps keep the legacy statics (an engine-hosted
/// module's do not). Every later evaluation of the site is one young birth.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RegExpLiteralSite {
    pub(crate) pattern: RegExpPatternHandle,
    pub(crate) flags: RegExpFlags,
    pub(crate) legacy_features_enabled: bool,
}

/// The cell that owns one compiled program and its pattern text, shared by
/// every RegExp of that pattern and engine-relevant flags.
///
/// A pinned cell owns a generation-checked key. Only the isolate can
/// borrow or destroy the matcher, including during old-space sweep.
#[derive(Debug)]
pub struct RegExpPatternBody {
    pattern: u32,
}

impl otter_gc::trace::ReleaseHostRefs for RegExpPatternBody {
    fn release_host_refs(&mut self, table: otter_gc::host_refs::HostSlots<'_>) {
        table.release::<RegExpPattern>(self.pattern);
    }
}

impl otter_gc::SafeTraceable for RegExpPatternBody {
    // Restore installs fresh keys from the source and flags records.
    const IMAGE_WRITER: Option<otter_gc::trace::ImagePayloadWriter<Self>> =
        Some(|_, dst| dst.fill(0));
    const TYPE_TAG: u8 = REGEXP_PATTERN_TYPE_TAG;

    fn trace_slots_safe(&mut self, _visitor: &mut BodyTracer<'_>) {}
}

impl RegExpPatternBody {
    /// Compile `pattern_utf16` under the engine-relevant bits of `flags`
    /// into a fresh old cell.
    pub(crate) fn compile(
        heap: &mut otter_gc::GcHeap,
        pattern_utf16: &[u16],
        flags: RegExpFlags,
    ) -> Result<RegExpPatternHandle, RegExpError> {
        // `g`, `y`, and `d` are spec-level state above the matcher and are
        // not part of the compiled pattern. `.source` keeps a lossy UTF-8
        // reading for display; the engine compiles from the raw code units
        // so lone surrogates survive.
        let regex = engine::compile(
            pattern_utf16,
            flags.ignore_case,
            flags.multiline,
            flags.dot_all,
            flags.unicode,
            flags.unicode_sets,
        )
        .map_err(|message| RegExpError::InvalidPattern { message })?;
        let pattern = heap.intern_host_ref::<Self>(RegExpPattern::new(regex, pattern_utf16));
        Ok(heap.alloc_old(Self { pattern }).inspect_err(|_| {
            heap.host_refs_mut().release::<RegExpPattern>(pattern);
        })?)
    }

    pub(crate) fn rebuild_after_restore(&mut self, key: u32) {
        assert_eq!(self.pattern, 0);
        self.pattern = key;
    }

    #[inline]
    pub(crate) fn pattern<'a>(&self, heap: &'a otter_gc::GcHeap) -> &'a RegExpPattern {
        heap.host_refs()
            .get(self.pattern)
            .expect("installed regexp program")
    }
}

/// A compiled program with the pattern text it came from.
///
/// One instance is shared by every RegExp object a literal evaluation or a
/// repeated pattern produces: the compiled program and the text are pure
/// functions of the pattern and its engine-relevant flags, so a fresh RegExp
/// takes a reference instead of copying either.
#[derive(Debug, Clone)]
pub struct RegExpPattern {
    /// Compiled matcher.
    pub regex: Regex,
    /// Pattern source code-units (the body between the slashes).
    pub pattern_utf16: std::sync::Arc<[u16]>,
    /// Pattern source as a Rust string (lossy WTF-16 → UTF-8), read by the
    /// `.source` getter.
    pub source: std::sync::Arc<str>,
}

impl RegExpPattern {
    pub(crate) fn new(regex: Regex, pattern_utf16: &[u16]) -> Self {
        Self {
            regex,
            pattern_utf16: pattern_utf16.into(),
            source: String::from_utf16_lossy(pattern_utf16).into(),
        }
    }
}

use crate::Value;
use crate::number::NumberValue;

/// Charge one matcher execution to the runtime ledger; a search the work
/// budget cut short is the VM's structural resource error.
pub(crate) fn finish_execution<T>(
    ctx: &mut crate::NativeCtx<'_>,
    execution: engine::Execution<T>,
) -> Result<T, crate::NativeError> {
    ctx.charge_regex_backtrack_steps(execution.steps)?;
    execution
        .result
        .map_err(|_| crate::NativeError::BudgetExceeded {
            reason: "work budget exceeded in a regular expression search".to_string(),
        })
}

/// Reserved [`otter_gc::SafeTraceable::TYPE_TAG`] for [`JsRegExpBody`].
pub const REGEXP_BODY_TYPE_TAG: u8 = 0x1e;

/// [`JsRegExpBody::jit_guard_flags`] bit: an expando bag exists.
pub(crate) const REGEXP_JIT_FLAG_EXPANDO: u32 = 1;
/// [`JsRegExpBody::jit_guard_flags`] bit: the `[[Prototype]]` is overridden.
pub(crate) const REGEXP_JIT_FLAG_PROTO_OVERRIDE: u32 = 2;

/// Outcome of a fallible regex compile.
#[derive(Debug, Clone, thiserror::Error)]
#[non_exhaustive]
pub enum RegExpError {
    /// The matcher rejected the pattern.
    #[error("invalid regular expression: {message}")]
    InvalidPattern {
        /// Matcher diagnostic.
        message: String,
    },
    /// Flag string held a character outside `"dgimsuvy"`, repeated a
    /// flag, or combined the mutually exclusive `u` and `v`. All three
    /// are one message in JS engines, which name the whole flag string
    /// rather than the offending character.
    #[error("Invalid flags supplied to RegExp constructor '{flags}'")]
    InvalidFlags {
        /// The flag string as written.
        flags: String,
    },
    /// The GC heap refused the regex body allocation.
    #[error("regular expression allocation failed")]
    OutOfMemory,
}

impl From<otter_gc::OutOfMemory> for RegExpError {
    fn from(_: otter_gc::OutOfMemory) -> Self {
        Self::OutOfMemory
    }
}

/// The state [`JsRegExp::exec_state`] reads for one exec.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RegExpExecState {
    /// The `lastIndex` data property's value.
    pub(crate) last_index: Value,
    /// Whether `lastIndex` is writable.
    pub(crate) last_index_writable: bool,
    /// The parsed flags.
    pub(crate) flags: RegExpFlags,
    /// `[[LegacyFeaturesEnabled]]`.
    pub(crate) legacy_features_enabled: bool,
    /// [`JsRegExpBody::jit_guard_flags`]: zero while no own property beside
    /// `lastIndex` and no `[[Prototype]]` override can shadow the realm's
    /// `%RegExp.prototype%`.
    pub(crate) jit_guard_flags: u32,
}

/// Foundation flag bits.
///
/// We keep this tiny so `JsRegExp` stays cheap to clone. The struct
/// is `Copy`; the bool fields map to the JS-visible accessors.
///
/// # See also
/// - <https://tc39.es/ecma262/#sec-get-regexp.prototype.flags>
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[repr(C)]
pub struct RegExpFlags {
    /// `d` — hasIndices. Adds `result.indices` on `exec` matches.
    pub has_indices: bool,
    /// `g` — global. Stateful; honoured by [`crate::regexp_prototype`]
    /// and the pattern-arg `String.prototype.*` methods.
    pub global: bool,
    /// `i` — case-insensitive.
    pub ignore_case: bool,
    /// `m` — multiline.
    pub multiline: bool,
    /// `s` — dot-all.
    pub dot_all: bool,
    /// `u` — unicode.
    pub unicode: bool,
    /// `y` — sticky. Match anchored at `lastIndex`.
    pub sticky: bool,
    /// `v` — unicode-sets. ES2024 set-notation character classes
    /// and string properties; mutually exclusive with `u`.
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-patterns-static-semantics-early-errors>
    pub unicode_sets: bool,
}

otter_gc::image_record!(
    RegExpFlags,
    has_indices,
    global,
    ignore_case,
    multiline,
    dot_all,
    unicode,
    sticky,
    unicode_sets
);

impl RegExpFlags {
    /// Parse the canonical ASCII flag string. Order does not matter;
    /// duplicate flags raise [`RegExpError::InvalidFlags`].
    ///
    /// Supported flags: `d g i m s u v y`. Per §22.2.4
    /// [`RegExp Pattern Flags`](https://tc39.es/ecma262/#sec-patterns-static-semantics-early-errors)
    /// `u` and `v` are mutually exclusive; combining them raises a
    /// SyntaxError at construction time.
    pub fn parse(flags: &str) -> Result<Self, RegExpError> {
        let mut out = Self::default();
        for c in flags.chars() {
            let slot = match c {
                'd' => &mut out.has_indices,
                'g' => &mut out.global,
                'i' => &mut out.ignore_case,
                'm' => &mut out.multiline,
                's' => &mut out.dot_all,
                'u' => &mut out.unicode,
                'v' => &mut out.unicode_sets,
                'y' => &mut out.sticky,
                _ => {
                    return Err(RegExpError::InvalidFlags {
                        flags: flags.to_string(),
                    });
                }
            };
            if *slot {
                return Err(RegExpError::InvalidFlags {
                    flags: flags.to_string(),
                });
            }
            *slot = true;
        }
        if out.unicode && out.unicode_sets {
            return Err(RegExpError::InvalidFlags {
                flags: flags.to_string(),
            });
        }
        Ok(out)
    }

    /// Render as the canonical JS spelling (`dgimsuvy` order — see
    /// §22.2.6.4 [`get RegExp.prototype.flags`](https://tc39.es/ecma262/#sec-get-regexp.prototype.flags)).
    #[must_use]
    pub fn to_js_string(self) -> String {
        let mut s = String::with_capacity(7);
        if self.has_indices {
            s.push('d');
        }
        if self.global {
            s.push('g');
        }
        if self.ignore_case {
            s.push('i');
        }
        if self.multiline {
            s.push('m');
        }
        if self.dot_all {
            s.push('s');
        }
        if self.unicode {
            s.push('u');
        }
        if self.unicode_sets {
            s.push('v');
        }
        if self.sticky {
            s.push('y');
        }
        s
    }
}

/// Inner state shared by every clone of a [`JsRegExp`].
#[derive(Debug, otter_macros::Pelt)]
#[pelt(tag = REGEXP_BODY_TYPE_TAG, value_cell, image_scalars)]
#[repr(C)]
pub struct JsRegExpBody {
    /// Map word: this value cell's type, at body offset 0.
    pub(crate) map: otter_gc::cell_map::TypeMap<REGEXP_BODY_TYPE_TAG>,
    /// The cell of the compiled matcher and pattern text, shared with every
    /// other RegExp of the same pattern and engine-relevant flags. Always
    /// present after construction — errors surface during compilation before
    /// the body is built.
    pub pattern: RegExpPatternHandle,
    /// Parsed flag bits.
    #[pelt(skip)]
    pub flags: RegExpFlags,
    /// `RegExp.prototype.lastIndex` — a writable own data property.
    /// RegExp execution coerces it numerically, but ordinary JS
    /// reads/writes observe the exact stored value. A plain cell, so
    /// generated code reads and writes it at
    /// [`REGEXP_BODY_LAST_INDEX_OFFSET`].
    pub last_index: Cell<Value>,
    /// Writable bit for the `lastIndex` own data property. Its
    /// enumerable/configurable bits are spec-fixed at `false`.
    #[pelt(skip)]
    pub last_index_writable: bool,
    /// Per-instance `[[Extensible]]` slot for RegExp exotic objects.
    /// `Object.preventExtensions` flips this flag while existing
    /// own slots such as `lastIndex` remain writable.
    #[pelt(skip)]
    pub extensible: bool,
    /// §B.2.4 `[[LegacyFeaturesEnabled]]` — set when `RegExpAlloc` ran
    /// with `%RegExp%` itself as `new.target`, which is every literal
    /// and every plain `new RegExp(…)`. A subclass instance leaves the
    /// realm's `RegExp.lastMatch` and friends untouched.
    #[pelt(skip)]
    pub legacy_features_enabled: bool,
    /// Lazy expando bag for non-spec own properties — user
    /// installations such as `re.global = false` /
    /// `re.exec = fn` per the §22.2.6 spec-observable hook tests.
    /// Published from a root after disabling direct property hits.
    pub(crate) expando: crate::object::JsObject,
    /// Per-instance `[[Prototype]]` override for RegExp subclass
    /// construction.
    prototype_override: Value,
    /// Machine-readable lookup flags for generated property reads:
    /// [`REGEXP_JIT_FLAG_EXPANDO`] once an expando bag may shadow a
    /// prototype property, [`REGEXP_JIT_FLAG_PROTO_OVERRIDE`] while the
    /// `[[Prototype]]` is overridden. Zero means every name but `lastIndex`
    /// resolves on the realm's `%RegExp.prototype%`.
    #[pelt(skip)]
    pub(crate) jit_guard_flags: u32,
}

/// Payload words of a [`JsRegExpBody`].
pub const REGEXP_BODY_IMAGE_WORDS: usize = std::mem::size_of::<JsRegExpBody>().div_ceil(8);
const _: () = assert!(std::mem::align_of::<JsRegExpBody>() <= 8);

/// Byte offset of [`JsRegExpBody::jit_guard_flags`] in the payload.
pub(crate) const REGEXP_BODY_JIT_GUARD_FLAGS_OFFSET: usize =
    std::mem::offset_of!(JsRegExpBody, jit_guard_flags);

/// Byte offset of the [`JsRegExpBody::last_index`] value in the payload.
pub(crate) const REGEXP_BODY_LAST_INDEX_OFFSET: usize =
    std::mem::offset_of!(JsRegExpBody, last_index);

/// Byte offset of [`JsRegExpBody::last_index_writable`] in the payload.
pub(crate) const REGEXP_BODY_LAST_INDEX_WRITABLE_OFFSET: usize =
    std::mem::offset_of!(JsRegExpBody, last_index_writable);

const _: () = assert!(REGEXP_BODY_JIT_GUARD_FLAGS_OFFSET.is_multiple_of(4));
const _: () = assert!(REGEXP_BODY_LAST_INDEX_OFFSET.is_multiple_of(8));
const _: () = assert!(std::mem::size_of::<Cell<Value>>() == 8);

impl JsRegExpBody {
    pub(crate) fn visit_function_ids(&self, visitor: &mut dyn FnMut(u32)) {
        crate::code_liveness::visit_value(&self.last_index.get(), visitor);
        crate::code_liveness::visit_value(&self.prototype_override, visitor);
    }
}

/// Cheap-to-clone JS regex handle.
#[repr(transparent)]
#[derive(Debug, Clone, Copy)]
pub struct JsRegExp {
    inner: otter_gc::Gc<JsRegExpBody>,
}

impl JsRegExp {
    /// Compile a pattern + flag string into a runtime regex value: a young
    /// body over a fresh program cell.
    pub fn compile(
        heap: &mut otter_gc::GcHeap,
        pattern_utf16: &[u16],
        flag_str: &str,
    ) -> Result<Self, RegExpError> {
        let flags = RegExpFlags::parse(flag_str)?;
        let pattern = RegExpPatternBody::compile(heap, pattern_utf16, flags)?;
        Self::fresh(heap, pattern, flags, true)
    }

    /// Like [`Self::compile`] but resolves the program through a
    /// per-isolate [`RegexCompileCache`], so a regex literal evaluated
    /// repeatedly (or `new RegExp` over a repeated pattern) re-parses the
    /// pattern only once per isolate.
    pub(crate) fn compile_cached(
        heap: &mut otter_gc::GcHeap,
        pattern_utf16: &[u16],
        flag_str: &str,
    ) -> Result<Self, RegExpError> {
        let flags = RegExpFlags::parse(flag_str)?;
        let pattern = RegexCompileCache::get_or_compile(heap, pattern_utf16, flags)?;
        Self::fresh(heap, pattern, flags, true)
    }

    /// The body of a fresh RegExp over the program cell `pattern` with
    /// `flags`, as `RegExpAlloc` + `RegExpInitialize` leave it: `lastIndex`
    /// zero and writable, no own properties, the realm's prototype.
    fn fresh_body(
        pattern: RegExpPatternHandle,
        flags: RegExpFlags,
        legacy_features_enabled: bool,
    ) -> JsRegExpBody {
        JsRegExpBody {
            map: otter_gc::cell_map::TypeMap::NEW,
            pattern,
            flags,
            last_index: Cell::new(Value::number_i32(0)),
            last_index_writable: true,
            expando: crate::object::JsObject::null(),
            extensible: true,
            prototype_override: Value::hole(),
            jit_guard_flags: 0,
            legacy_features_enabled,
        }
    }

    /// A fresh RegExp ([`Self::fresh_body`]). The body owns nothing outside
    /// the heap, so it is born young.
    pub(crate) fn fresh(
        heap: &mut otter_gc::GcHeap,
        pattern: RegExpPatternHandle,
        flags: RegExpFlags,
        legacy_features_enabled: bool,
    ) -> Result<Self, RegExpError> {
        // The one edge is the cell, old and kept by the caller or its
        // cache: a collection here moves nothing the body names.
        Ok(Self {
            inner: heap.alloc_with_roots(
                Self::fresh_body(pattern, flags, legacy_features_enabled),
                &mut |_| {},
            )?,
        })
    }

    /// The payload words of [`Self::fresh_body`], padding zero: what
    /// generated code copies into a young cell to birth the literal.
    #[must_use]
    pub(crate) fn fresh_image(
        pattern: RegExpPatternHandle,
        flags: RegExpFlags,
        legacy_features_enabled: bool,
    ) -> [u64; REGEXP_BODY_IMAGE_WORDS] {
        use otter_gc::trace::ImageScalar as _;
        let mut words = [[0; 8]; REGEXP_BODY_IMAGE_WORDS];
        let body = Self::fresh_body(pattern, flags, legacy_features_enabled);
        body.write_image_at(words.as_flattened_mut(), 0);
        words.map(u64::from_ne_bytes)
    }

    /// Re-initialize this regex with a new pattern and flags in
    /// place. Mirrors the `RegExpInitialize` abstract operation that
    /// `RegExp.prototype.compile` (§B.2.4.1) routes through. Resets
    /// `lastIndex` to 0 per step 12 of `RegExpInitialize` (§22.2.3.2).
    /// <https://tc39.es/ecma262/#sec-regexpinitialize>
    pub fn reinitialize(
        &self,
        heap: &mut otter_gc::GcHeap,
        pattern_utf16: &[u16],
        flag_str: &str,
    ) -> Result<(), RegExpError> {
        let flags = RegExpFlags::parse(flag_str)?;
        use crate::heap_read::CurrentEdit as _;
        let scope = otter_gc::HandleScope::new(heap.handle_stack());
        let owner = scope.local(self.inner, heap);
        let pattern = RegExpPatternBody::compile(heap, pattern_utf16, flags)?;
        let pattern = scope.local(pattern, heap);
        owner
            .borrow_mut(heap)
            .publish_root(&pattern, flags, (), |body, flags, ()| {
                body.flags = flags;
                body.last_index.set(Value::number(NumberValue::from_i32(0)));
                body.prototype_override = Value::hole();
                body.jit_guard_flags &= !REGEXP_JIT_FLAG_PROTO_OVERRIDE;
                &mut body.pattern
            });
        Ok(())
    }

    pub(crate) fn handle(self) -> otter_gc::Gc<JsRegExpBody> {
        self.inner
    }

    /// Raw handle used by root tracing and write barriers.
    #[must_use]
    pub(crate) fn raw(&self) -> RawGc {
        self.inner.raw()
    }

    /// Reinterpret a body handle as the public [`JsRegExp`] wrapper.
    /// Used by [`crate::value::Value::as_regexp`] after a
    /// `GcHeader::type_tag` check has confirmed the body is a
    /// [`JsRegExpBody`].
    #[inline]
    #[must_use]
    pub fn from_gc(inner: otter_gc::Gc<JsRegExpBody>) -> Self {
        Self { inner }
    }

    /// Find only the **first** match from a code-unit offset, without
    /// collecting the rest. `RegExp.prototype.exec`/`test` returns a single
    /// match and advances `lastIndex`, so a `/g` loop calls this once per
    /// match; using the collecting [`Self::find_batch`] there is quadratic (each
    /// call would re-find every remaining match and discard all but the
    /// first). A sticky RegExp tries `start` alone. Step-limit aborts remain
    /// explicit so the runtime can surface one resource error.
    pub(crate) fn find_one(
        &self,
        heap: &otter_gc::GcHeap,
        text_units: crate::string::CodeUnits<'_>,
        start: usize,
        search: &RegexSearch<'_>,
    ) -> engine::Execution<Option<engine::MatchRecord>> {
        let (pattern, sticky) =
            heap.read_payload(self.inner, |body| (body.pattern, body.flags.sticky));
        heap.read_payload(pattern, |body| {
            engine::find_one(&body.pattern(heap).regex, text_units, start, sticky, search)
        })
    }

    /// [`Self::find_one`] writing the match's group offsets into `out`.
    pub(crate) fn find_first_offsets(
        &self,
        heap: &otter_gc::GcHeap,
        text_units: crate::string::CodeUnits<'_>,
        start: usize,
        search: &RegexSearch<'_>,
        out: &mut Vec<u32>,
    ) -> engine::Execution<bool> {
        let (pattern, sticky) =
            heap.read_payload(self.inner, |body| (body.pattern, body.flags.sticky));
        heap.read_payload(pattern, |body| {
            engine::find_first_offsets(
                &body.pattern(heap).regex,
                text_units,
                start,
                sticky,
                search,
                out,
            )
        })
    }

    /// Borrow the program directly from its owning arena for the search.
    pub(crate) fn regex<'a>(&self, heap: &'a otter_gc::GcHeap) -> &'a Regex {
        let pattern = heap.read_payload(self.inner, |body| body.pattern);
        heap.read_payload(pattern, |body| &body.pattern(heap).regex)
    }

    /// Whether some capture group of the pattern has a name.
    pub(crate) fn has_named_groups(&self, heap: &otter_gc::GcHeap) -> bool {
        let pattern = heap.read_payload(self.inner, |body| body.pattern);
        heap.read_payload(pattern, |body| body.pattern(heap).regex.has_named_groups())
    }

    /// The owned record of a match [`Self::find_first_offsets`] found.
    pub(crate) fn match_record(
        &self,
        heap: &otter_gc::GcHeap,
        offsets: &engine::MatchOffsets,
    ) -> engine::MatchRecord {
        let pattern = heap.read_payload(self.inner, |body| body.pattern);
        heap.read_payload(pattern, |body| {
            engine::MatchRecord::from_offsets(&offsets.0, body.pattern(heap).regex.group_names())
        })
    }

    /// Run the compiled engine from a code-unit offset and collect owned
    /// matches, exploring at most the search's step limit of backtrack
    /// points; the returned work count is charged at the runtime boundary.
    pub(crate) fn find_batch(
        &self,
        heap: &otter_gc::GcHeap,
        text_units: crate::string::CodeUnits<'_>,
        start: usize,
        max_matches: usize,
        search: &RegexSearch<'_>,
    ) -> engine::Execution<engine::MatchBatch> {
        let (pattern, sticky) =
            heap.read_payload(self.inner, |body| (body.pattern, body.flags.sticky));
        heap.read_payload(pattern, |body| {
            engine::find_batch(
                &body.pattern(heap).regex,
                text_units,
                start,
                sticky,
                max_matches,
                search,
            )
        })
    }

    /// Read the lazy expando bag, if any user installations
    /// (`re.global = false`, `re.exec = fn`) created one.
    #[must_use]
    pub fn expando(&self, heap: &otter_gc::GcHeap) -> Option<crate::object::JsObject> {
        heap.read_payload(self.inner, |body| {
            (!body.expando.is_null()).then_some(body.expando)
        })
    }

    /// `RegExp` exotic `[[IsExtensible]]`.
    #[must_use]
    pub fn is_extensible(&self, heap: &otter_gc::GcHeap) -> bool {
        heap.read_payload(self.inner, |body| body.extensible)
    }

    pub(crate) fn prototype_override(&self, heap: &otter_gc::GcHeap) -> Option<Value> {
        heap.read_payload(self.inner, |body| {
            (!body.prototype_override.is_hole()).then_some(body.prototype_override)
        })
    }

    /// §B.2.4 `[[LegacyFeaturesEnabled]]`.
    pub(crate) fn legacy_features_enabled(&self, heap: &otter_gc::GcHeap) -> bool {
        heap.read_payload(self.inner, |body| body.legacy_features_enabled)
    }

    /// Clear `[[LegacyFeaturesEnabled]]` — `RegExpAlloc` ran with a
    /// `new.target` other than the realm's own `%RegExp%`.
    pub(crate) fn disable_legacy_features(&self, heap: &mut otter_gc::GcHeap) {
        heap.set_scalar(
            self.inner,
            otter_gc::gc_field!(JsRegExpBody, legacy_features_enabled),
            false,
        );
    }

    pub(crate) fn set_prototype_override(&self, heap: &mut otter_gc::GcHeap, proto: Option<Value>) {
        heap.store_with(
            self.inner,
            proto.unwrap_or_else(Value::hole),
            (),
            |body, proto, ()| {
                if !proto.is_hole() {
                    body.jit_guard_flags |= REGEXP_JIT_FLAG_PROTO_OVERRIDE;
                } else {
                    body.jit_guard_flags &= !REGEXP_JIT_FLAG_PROTO_OVERRIDE;
                }
                body.prototype_override = proto;
            },
        );
    }

    /// `RegExp` exotic `[[PreventExtensions]]`.
    pub fn prevent_extensions(
        &self,
        heap: &mut otter_gc::GcHeap,
    ) -> Result<(), otter_gc::OutOfMemory> {
        let roots = otter_gc::HandleScope::new(heap.handle_stack());
        let owner = roots.local(self.inner, heap);
        let mut expando = owner.read(heap, |body| body.expando);
        if !expando.is_null() {
            crate::object::prevent_extensions(&mut expando, heap)?;
        }
        owner.update(
            heap,
            otter_gc::gc_field!(JsRegExpBody, extensible),
            |flag| *flag = false,
        );
        Ok(())
    }

    /// Parsed flag bits.
    #[must_use]
    pub fn flags(&self, heap: &otter_gc::GcHeap) -> RegExpFlags {
        heap.read_payload(self.inner, |body| body.flags)
    }

    /// `RegExp.prototype.source` view (UTF-8). Note this is lossy
    /// for surrogate-bearing patterns; the canonical body is
    /// [`Self::pattern_utf16`].
    #[must_use]
    pub fn source(&self, heap: &otter_gc::GcHeap) -> String {
        let pattern = heap.read_payload(self.inner, |body| body.pattern);
        heap.read_payload(pattern, |body| body.pattern(heap).source.to_string())
    }

    /// Original WTF-16 pattern body.
    #[must_use]
    pub fn pattern_utf16(&self, heap: &otter_gc::GcHeap) -> Vec<u16> {
        let pattern = heap.read_payload(self.inner, |body| body.pattern);
        heap.read_payload(pattern, |body| body.pattern(heap).pattern_utf16.to_vec())
    }

    /// Read `lastIndex`.
    #[must_use]
    pub fn last_index(&self, heap: &otter_gc::GcHeap) -> u32 {
        // `read_payload` holds a shared borrow on the heap for the
        // duration of the closure; route the helper through it so the
        // nested `to_lossy_string(heap)` reborrows shared.
        let raw = heap.read_payload(self.inner, |body| body.last_index.get());
        last_index_to_u32(&raw, heap)
    }

    /// What one `RegExpBuiltinExec` reads of this RegExp, in one body read:
    /// `lastIndex`, its writable bit, the flags and `[[LegacyFeaturesEnabled]]`.
    #[inline]
    #[must_use]
    pub(crate) fn exec_state(&self, heap: &otter_gc::GcHeap) -> RegExpExecState {
        heap.read_payload(self.inner, |body| RegExpExecState {
            last_index: body.last_index.get(),
            last_index_writable: body.last_index_writable,
            flags: body.flags,
            legacy_features_enabled: body.legacy_features_enabled,
            jit_guard_flags: body.jit_guard_flags,
        })
    }

    /// Read the JS-visible `lastIndex` data-property value.
    #[must_use]
    pub fn last_index_value(&self, heap: &otter_gc::GcHeap) -> Value {
        heap.read_payload(self.inner, |body| body.last_index.get())
    }

    /// Read the writable bit of the JS-visible `lastIndex` data property.
    #[must_use]
    pub fn last_index_writable(&self, heap: &otter_gc::GcHeap) -> bool {
        heap.read_payload(self.inner, |body| body.last_index_writable)
    }

    /// Update the writable bit of the JS-visible `lastIndex` data property.
    pub fn set_last_index_writable(&self, heap: &mut otter_gc::GcHeap, writable: bool) {
        heap.set_scalar(
            self.inner,
            otter_gc::gc_field!(JsRegExpBody, last_index_writable),
            writable,
        );
    }

    /// Update `lastIndex`. Pattern-arg methods use this to step
    /// through successive `g` / `y` matches.
    pub fn set_last_index(&self, heap: &otter_gc::GcHeap, value: u32) {
        heap.read_payload(self.inner, |body| {
            body.last_index
                .set(Value::number(NumberValue::from_f64(value as f64)));
        });
    }

    /// Store the JS-visible `lastIndex` data-property value.
    pub fn set_last_index_value(&self, heap: &mut otter_gc::GcHeap, value: Value) {
        heap.store_with(self.inner, value, (), |body, value, ()| {
            body.last_index.set(value)
        });
    }

    /// Identity comparison — two handles are equal iff they share
    /// the same body. `RegExp` is a reference type in JS so `===`
    /// follows handle identity.
    #[must_use]
    pub fn ptr_eq(&self, other: &Self) -> bool {
        self.inner == other.inner
    }

    /// Raw `Rc`-data pointer for use as a hash / map key in
    /// identity-keyed collections (`WeakMap` / `WeakSet`). Anchor
    /// the originating handle for the lifetime of the pointer.
    #[must_use]
    pub fn identity_addr(&self) -> *const () {
        self.inner.as_header_ptr() as *const ()
    }
}

fn last_index_to_u32(value: &Value, heap: &otter_gc::GcHeap) -> u32 {
    let raw = if let Some(n) = value.as_number() {
        n.as_f64()
    } else if let Some(s) = value.as_string(heap) {
        s.to_lossy_string(heap)
            .trim()
            .parse::<f64>()
            .unwrap_or(f64::NAN)
    } else if let Some(b) = value.as_boolean() {
        if b { 1.0 } else { 0.0 }
    } else if value.is_null() {
        0.0
    } else {
        f64::NAN
    };
    if raw.is_nan() || raw <= 0.0 {
        0
    } else if raw > u32::MAX as f64 {
        u32::MAX
    } else {
        raw.trunc() as u32
    }
}

impl PartialEq for JsRegExp {
    fn eq(&self, other: &Self) -> bool {
        self.ptr_eq(other)
    }
}

impl Eq for JsRegExp {}

#[cfg(test)]
mod tests {
    use super::*;

    fn compile_simple(pattern: &str, flags: &str) -> Result<JsRegExp, RegExpError> {
        let mut heap = otter_gc::GcHeap::new().expect("gc heap");
        let units: Vec<u16> = pattern.encode_utf16().collect();
        JsRegExp::compile(&mut heap, &units, flags)
    }

    #[test]
    fn image_keeps_literal_flags_and_prototype_across_jit_and_snapshot() {
        use otter_gc::SafeTraceable;
        let mut heap = otter_gc::GcHeap::new().unwrap();
        let regexp = JsRegExp::compile(&mut heap, &[u16::from(b'a')], "dgimsuy").unwrap();
        assert!(regexp.expando(&heap).is_none());
        assert!(regexp.prototype_override(&heap).is_none());
        heap.read_resident(regexp.handle(), |body| {
            let mut image = [0; size_of::<JsRegExpBody>()];
            JsRegExpBody::IMAGE_WRITER.unwrap()(body, &mut image);
            let literal = JsRegExp::fresh_image(body.pattern, body.flags, true);
            assert_eq!(&image, literal.map(u64::to_ne_bytes).as_flattened());
            let start = std::mem::offset_of!(JsRegExpBody, flags);
            assert_eq!(image[start..start + 8], [1, 1, 1, 1, 1, 1, 1, 0]);
        });
        for proto in [Some(Value::null()), Some(Value::undefined()), None] {
            regexp.set_prototype_override(&mut heap, proto);
            assert_eq!(regexp.prototype_override(&heap), proto);
        }
    }

    #[test]
    fn flags_parse_canonical() {
        let f = RegExpFlags::parse("gim").unwrap();
        assert!(f.global && f.ignore_case && f.multiline);
        assert!(!f.dot_all && !f.unicode && !f.sticky);
        assert_eq!(f.to_js_string(), "gim");
    }

    #[test]
    fn flags_reject_duplicate() {
        assert!(matches!(
            RegExpFlags::parse("gg"),
            Err(RegExpError::InvalidFlags { ref flags }) if flags == "gg"
        ));
    }

    #[test]
    fn flags_reject_unknown() {
        assert!(matches!(
            RegExpFlags::parse("z"),
            Err(RegExpError::InvalidFlags { ref flags }) if flags == "z"
        ));
    }

    #[test]
    fn bare_heap_sweep_releases_program_and_rejects_the_previous_key() {
        let mut heap = otter_gc::GcHeap::new().unwrap();
        let compile = |heap: &mut otter_gc::GcHeap| {
            let handle =
                RegExpPatternBody::compile(heap, &[97], RegExpFlags::parse("").unwrap()).unwrap();
            heap.read_payload(handle, |body| body.pattern)
        };
        let first = compile(&mut heap);
        assert_eq!(heap.host_refs().len(), 1);
        heap.collect_full(&mut |_| {}).unwrap();
        assert!(heap.host_refs().is_empty());
        let second = compile(&mut heap);
        assert_ne!(first, second);
        assert!(heap.host_refs().get::<RegExpPattern>(first).is_none());
        assert!(heap.host_refs().get::<RegExpPattern>(second).is_some());
    }

    #[test]
    fn compile_smoke() {
        let mut heap = otter_gc::GcHeap::new().expect("gc heap");
        let units: Vec<u16> = "ab+c".encode_utf16().collect();
        let r = JsRegExp::compile(&mut heap, &units, "i").unwrap();
        assert_eq!(r.source(&heap), "ab+c");
        assert!(r.flags(&heap).ignore_case);
        let utf16: Vec<u16> = "abbbcXabbbbc".encode_utf16().collect();
        let matches = r
            .find_batch(
                &heap,
                crate::string::CodeUnits::Utf16(&utf16),
                0,
                usize::MAX,
                &RegexSearch::new(u64::MAX, &std::cell::Cell::default()),
            )
            .result
            .expect("within matcher budget");
        let m = matches.first().unwrap();
        assert_eq!(m.range, 0..5);
    }

    #[test]
    fn compile_rejects_bad_pattern() {
        let err = compile_simple("[", "").unwrap_err();
        assert!(matches!(err, RegExpError::InvalidPattern { .. }));
    }

    #[test]
    fn last_index_round_trips() {
        let mut heap = otter_gc::GcHeap::new().expect("gc heap");
        let units: Vec<u16> = "a".encode_utf16().collect();
        let r = JsRegExp::compile(&mut heap, &units, "g").unwrap();
        assert_eq!(r.last_index(&heap), 0);
        r.set_last_index(&heap, 7);
        assert_eq!(r.last_index(&heap), 7);
        // Cloning shares the cell.
        let r2 = r;
        r2.set_last_index(&heap, 11);
        assert_eq!(r.last_index(&heap), 11);
    }
}
