//! GC-managed strings with fixed typed edges and scalar suffixes.
//!
//! Ropes store two children. Slices keep a parent and a scalar start.
//! Sequential cells have null children and inline Latin-1 or WTF-16 units.
//! The marker never interprets text or an index as an edge.
//!
//! # Contents
//! - [`JsStringBody`] — the 28-byte fixed part: map word, recorded atom,
//!   length, hash, representation kind and two nullable children.
//! - [`JsStringBodyRepr`] — the by-value view of a body's representation.
//! - Stable representation tags and payload offsets consumed by generated
//!   code for contiguous string operations.
//! - `alloc_*` helpers and heap-level
//!   [`concat`] / [`slice`] / [`flatten`] / [`equals`] / [`to_utf16_vec`].
//! - The same two fixed handles serve for birth barriers,
//!   moving collection, image relocation and concurrent marking.
//! - Heap images retain the visible sequential units or both typed pair words.
//! - Ordinary joins install both children in the pending body before admission.
//! - Rope flattening and slicing initialize the destination from a rooted
//!   range of the original tree.
//! - One resident pin checks the cell extent for the body and tail.
//!   CodeUnits lends the original width for direct and sliced content.
//!   Key comparisons stream rope chunks and stop at the first mismatch.
//! - Array join can copy several rooted sources into one sequential body.
//! - Latin-1 append tails share storage while each rope retains its own
//!   visible range.
//! - [`splice_string_body`] — one sequential string of runs taken from
//!   contiguous sources: one allocation, one copy per run.
//!
//! # Invariants
//! - String bytes/code units live in the cell's trailing storage. No `Rc` /
//!   `Arc` / `Box` / `Cell` / `RefCell` inside the body, and nothing outside
//!   the heap.
//! - Host strings and unit slices fill exactly the declared number of
//!   Latin-1 bytes or WTF-16 units before the collector publishes the cell.
//! - A body's capacity is fixed at allocation: byte or WTF-16 storage for
//!   sequential strings and a scalar index for a cons or slice. Flattening can
//!   rewrite a cons into a sliced view at the same size. A JIT append with
//!   exclusive ownership can extend a young Latin-1 value within its cell.
//! - Ordinary bodies start in the moving young generation. Every handle
//!   held across an allocation is exposed through a traced slot or scoped VM
//!   handle. Only compaction needs to root the sibling before building a pair.
//! - `len` is precomputed at construction and is O(1) heap-free at
//!   the body level (callers read it via `heap.read_payload`).
//! - A body length is always exact in `u32`. Concatenation rejects a sum beyond
//!   that representation before flattening or allocation; it never saturates
//!   or truncates a rope's logical length.
//! - `hash` is zero until first requested; then it is the exact FNV-1a hash
//!   of the code units for every representation, so equal content always has
//!   equal hashes. Allocation, slicing, concatenation and flattening never
//!   hash; rope equality and ordering stream the visible code units. A
//!   private append clears the old hash before exposing the new value.
//! - A short slice is copied into a sequential body: no parent retention.
//! - A splice is Latin-1 exactly when every unit of every run fits a byte.
//! - Cons depth never exceeds [`MAX_ROPE_DEPTH`]; concatenations
//!   at the limit compact their deep operands before allocating a parent.
//! - A shared Latin-1 tail only receives bytes beyond every extant view.
//!   A branch from an older prefix gets private storage.
//! - Slicing a flat body is O(1) for either storage width. Slicing a `Cons`
//!   materialises only the requested span; slicing a `Sliced` collapses into a
//!   single view (no `Sliced(Sliced(...))`). A view tag records its
//!   sequential parent's storage width, which never changes.
//! - The fixed part's field offsets and the representation tags are an
//!   explicit generated-code contract ([`jit_layout`]). Changing either
//!   requires updating the baked JIT layout and its machine-code consumers
//!   together.
//!
//! # See also
//! - <https://tc39.es/ecma262/#sec-ecmascript-language-types-string-type>

use crate::heap_read::CurrentEdit as _;
use crate::heap_read::CurrentMutation as _;
use crate::heap_read::CurrentPayload as _;
use crate::heap_read::RootCurrent as _;
use crate::heap_read::string_tail;
use otter_gc::BodyTracer;
use otter_gc::GcHeap;
use otter_gc::heap::PendingRoots;
use otter_gc::raw::LocalTransfer as _;

mod splice;

pub(crate) use splice::{SpliceRun, SpliceRuns, splice_string_body};

/// Reserved [`otter_gc::SafeTraceable::TYPE_TAG`] for [`JsStringBody`].
pub const JS_STRING_BODY_TYPE_TAG: u8 = 0x20;

/// Maximum depth of an unflattened cons rope. Concatenations that
/// would exceed this compact their operands before allocating the parent.
pub const MAX_ROPE_DEPTH: u8 = 254;
/// Longest concatenation of two flat Latin-1 strings that copies into a
/// sequential result instead of building a rope.
pub const SHORT_CONCAT_LATIN1: usize = 24;
/// Longest concatenation of two flat strings, one of them wide, that copies
/// into a sequential result.
pub const SHORT_CONCAT_FLAT: usize = 12;

/// Sequential UTF-16 representation tag exposed to generated code.
pub const STRING_REPR_SEQ_FLAT: u8 = 1;
/// Sequential Latin-1 representation tag exposed to generated code.
pub const STRING_REPR_SEQ_LATIN1: u8 = 3;
/// Rope representation tag; generated code must use the cold path.
pub const STRING_REPR_CONS: u8 = 4;
/// Slice over a sequential UTF-16 parent.
const STRING_REPR_SLICED_FLAT: u8 = 5;
/// A cons whose right child includes unexposed Latin-1 capacity.
const STRING_REPR_BUFFERED: u8 = 6;
/// Slice over a sequential Latin-1 parent.
const STRING_REPR_SLICED_LATIN1: u8 = 7;
const _: () = {
    use crate::jit::JitStringLayout;
    let direct = 1 << JitStringLayout::DIRECT_REPR_BIT;
    let latin1 = 1 << JitStringLayout::LATIN1_REPR_BIT;
    let slice = 1 << JitStringLayout::SLICE_REPR_BIT;
    assert!(STRING_REPR_SEQ_FLAT == direct);
    assert!(STRING_REPR_SEQ_LATIN1 == direct | latin1);
    assert!(STRING_REPR_SLICED_FLAT == direct | slice);
    assert!(STRING_REPR_SLICED_LATIN1 == direct | latin1 | slice);
    assert!((STRING_REPR_CONS | STRING_REPR_BUFFERED) & direct == 0);
};
// Leave room to amortize the next wrapper and slab while keeping the
// per-version visible byte count in the existing single-byte field.
const LATIN1_TAIL_CAPACITY: u8 = 224;
const LATIN1_TAIL_DEPTH: u8 = 8;

/// A rope reserves the same index word as a slice so flattening never grows it.
const INDEX_BYTES: usize = size_of::<u32>();

/// GC handle to a JavaScript string body. `Copy`. Packs into
/// [`crate::Value`] under `TAG_PTR_STRING`.
pub type JsStringHandle = otter_gc::Gc<JsStringBody>;

/// Failure modes specific to joining two already-coerced strings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum StringConcatError {
    /// The exact UTF-16 length cannot be represented by [`JsStringBody::len`].
    #[error("string length overflow: {left_len} + {right_len} UTF-16 code units exceeds u32::MAX")]
    StringTooLong {
        /// Left operand's exact UTF-16 length.
        left_len: u32,
        /// Right operand's exact UTF-16 length.
        right_len: u32,
    },
    /// The collector refused the result body allocation.
    #[error(transparent)]
    OutOfMemory(#[from] otter_gc::OutOfMemory),
}

/// The representation of a [`JsStringBody`], read by value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JsStringBodyRepr {
    /// Flat WTF-16 code units in the body's trailing storage; the live length
    /// is [`JsStringBody::len`].
    SeqFlat,
    /// Latin-1 code units in the body's trailing storage. Each byte
    /// zero-extends to a `u16` on read.
    SeqLatin1,
    /// Rope concatenation node. Tracing visits both children.
    Cons {
        /// Left child.
        left: JsStringHandle,
        /// Right child.
        right: JsStringHandle,
        /// Maximum depth of either child plus one. Bounded by
        /// [`MAX_ROPE_DEPTH`].
        depth: u8,
        /// Visible units of a buffered right child, or zero for a full child.
        right_prefix: u8,
    },
    /// Slice view over a parent string. Tracing visits the parent.
    Sliced {
        /// Parent body.
        parent: JsStringHandle,
        /// Start offset (code units) into the parent.
        start: u32,
    },
}

/// GC-managed JavaScript string body: the fixed part, followed in its cell
/// by the trailing payload its kind sizes.
///
/// `repr(C)` because the trailing payload starts one body past the body, in
/// the same GC cell, and that only has a defined address with a fixed layout.
#[derive(Debug)]
#[repr(C)]
pub struct JsStringBody {
    /// Map word: this value cell's type, at body offset 0.
    pub(crate) map: otter_gc::cell_map::TypeMap<JS_STRING_BODY_TYPE_TAG>,
    /// The interned atom of this string's content plus one, recorded the
    /// first time a property key or shape transition interned it; zero until
    /// then. Private writes refuse atomized cells, so a recorded atom stays exact.
    atom: u32,
    /// Code-unit length (UTF-16). O(1) heap-free at the body level.
    pub len: u32,
    /// FNV-1a hash of the code units, folded to 32 bits, once
    /// [`string_hash`] computed it; zero until then.
    pub hash: u32,
    /// One of the `STRING_REPR_*` tags.
    kind: u8,
    /// A cons's rope depth; zero for every other kind.
    depth: u8,
    /// Visible right units for a buffered cons, written units for its slab.
    tail_len: u8,
    /// Marks a sequential cell with spare tail space owned by the JIT only
    /// when its corresponding accumulator SSA version has no aliases.
    private_tail: u8,
    first: JsStringHandle,
    second: JsStringHandle,
}

const _: () = assert!(std::mem::offset_of!(JsStringBody, map) == 0);
const _: () = assert!(std::mem::size_of::<JsStringBody>() == 28);
const _: () = assert!(std::mem::align_of::<JsStringBody>() == 4);

/// Measure native read/allocation geometry from the sole current VM body.
/// No engine object allocation or GC occurs while constructing this scalar plan.
pub(crate) fn jit_layout() -> crate::jit::JitStringLayout {
    let header = otter_gc::header::HEADER_SIZE as u32;
    let payload = const {
        let latin = otter_gc::page::inline_offset::<JsStringBody, u8>();
        assert!(latin == otter_gc::page::inline_offset::<JsStringBody, u16>());
        assert!(latin == otter_gc::page::inline_offset::<JsStringBody, u32>());
        latin
    };
    let pair_cell_bytes = GcHeap::cell_bytes::<JsStringBody>(INDEX_BYTES) as u32;
    crate::jit::JitStringLayout {
        string_type_tag: JS_STRING_BODY_TYPE_TAG,
        string_len_byte: header + std::mem::offset_of!(JsStringBody, len) as u32,
        string_repr_byte: header + std::mem::offset_of!(JsStringBody, kind) as u32,
        tail_byte: payload,
        pair_cell_bytes,
        young_header_word: u64::from(JS_STRING_BODY_TYPE_TAG)
            | (u64::from(crate::jit::JIT_GC_YOUNG_FLAG)
                << (8 * otter_gc::header::HEADER_FLAGS_BYTE_OFFSET)),
        cell_size_shift: (8 * otter_gc::header::HEADER_SIZE_BYTES_OFFSET) as u8,
        map_atom_word: u64::from(
            otter_gc::cell_map::CellMap::of_type(JS_STRING_BODY_TYPE_TAG).word(),
        ),
        private_tail_byte: header + std::mem::offset_of!(JsStringBody, private_tail) as u32,
        atom_byte: header + std::mem::offset_of!(JsStringBody, atom) as u32,
        hash_byte: header + std::mem::offset_of!(JsStringBody, hash) as u32,
        cons_left_byte: header + std::mem::offset_of!(JsStringBody, first) as u32,
        cons_right_byte: header + std::mem::offset_of!(JsStringBody, second) as u32,
        cons_depth_byte: header + std::mem::offset_of!(JsStringBody, depth) as u32,
        tail_len_byte: header + std::mem::offset_of!(JsStringBody, tail_len) as u32,
        sliced_parent_byte: header + std::mem::offset_of!(JsStringBody, first) as u32,
        short_concat_flat: SHORT_CONCAT_FLAT as u8,
        short_concat_latin1: SHORT_CONCAT_LATIN1 as u8,
        max_rope_depth: MAX_ROPE_DEPTH,
        seq_flat_tag: STRING_REPR_SEQ_FLAT,
        seq_latin1_tag: STRING_REPR_SEQ_LATIN1,
        cons_tag: STRING_REPR_CONS,
        sliced_flat_tag: STRING_REPR_SLICED_FLAT,
        sliced_latin1_tag: STRING_REPR_SLICED_LATIN1,
        buffered_tag: STRING_REPR_BUFFERED,
        latin1_tail_capacity: LATIN1_TAIL_CAPACITY,
        latin1_tail_depth: LATIN1_TAIL_DEPTH,
    }
}

impl JsStringBody {
    /// The fixed part of a sequential body of `len` code units.
    pub(crate) const fn seq(latin1: bool, len: u32) -> Self {
        Self {
            map: otter_gc::cell_map::TypeMap::NEW,
            atom: 0,
            len,
            hash: 0,
            kind: if latin1 {
                STRING_REPR_SEQ_LATIN1
            } else {
                STRING_REPR_SEQ_FLAT
            },
            depth: 0,
            tail_len: 0,
            private_tail: 0,
            first: JsStringHandle::null(),
            second: JsStringHandle::null(),
        }
    }

    #[inline(always)]
    pub(crate) fn children(&self) -> [JsStringHandle; 2] {
        [self.first, self.second]
    }

    const fn pair(kind: u8, len: u32, depth: u8) -> Self {
        Self {
            map: otter_gc::cell_map::TypeMap::NEW,
            atom: 0,
            len,
            hash: 0,
            kind,
            depth,
            tail_len: 0,
            private_tail: 0,
            first: JsStringHandle::null(),
            second: JsStringHandle::null(),
        }
    }

    const fn slice_kind(latin1: bool) -> u8 {
        if latin1 {
            STRING_REPR_SLICED_LATIN1
        } else {
            STRING_REPR_SLICED_FLAT
        }
    }

    /// The representation, read by value.
    #[must_use]
    pub fn repr(body: &otter_gc::raw::Resident<'_, Self>) -> JsStringBodyRepr {
        match body.kind {
            STRING_REPR_SEQ_FLAT => JsStringBodyRepr::SeqFlat,
            STRING_REPR_SEQ_LATIN1 => JsStringBodyRepr::SeqLatin1,
            STRING_REPR_CONS | STRING_REPR_BUFFERED => {
                let [left, right] = string_tail::children(body);
                JsStringBodyRepr::Cons {
                    left,
                    right,
                    depth: body.depth,
                    right_prefix: body.tail_len,
                }
            }
            STRING_REPR_SLICED_FLAT | STRING_REPR_SLICED_LATIN1 => {
                let (parent, start) = string_tail::view(body);
                JsStringBodyRepr::Sliced { parent, start }
            }
            kind => unreachable!("string body kind {kind}"),
        }
    }

    /// Whether the body is a cons rope.
    #[must_use]
    pub fn is_cons(&self) -> bool {
        matches!(self.kind, STRING_REPR_CONS | STRING_REPR_BUFFERED)
    }

    #[inline(always)]
    pub(crate) fn repr_tag(&self) -> u8 {
        self.kind
    }

    #[inline(always)]
    pub(crate) fn is_slice(&self) -> bool {
        matches!(
            self.kind,
            STRING_REPR_SLICED_FLAT | STRING_REPR_SLICED_LATIN1
        )
    }

    /// Prepare a slice under the layout lock. The heap fills its parent
    /// directly from a rooted flat copy before releasing the lock.
    fn prepare_slice(&mut self, latin1: bool, parent: JsStringHandle) {
        self.first = parent;
        self.second = JsStringHandle::null();
        debug_assert!(self.is_cons());
        self.depth = 0;
        self.tail_len = 0;
        self.kind = Self::slice_kind(latin1);
    }

    /// The interned atom of this string's content, when one was recorded.
    #[must_use]
    pub(crate) fn cached_atom(&self) -> Option<crate::property_atom::AtomId> {
        self.atom
            .checked_sub(1)
            .map(crate::property_atom::AtomId::from_global)
    }

    /// String length in UTF-16 code units.
    #[must_use]
    pub const fn len(&self) -> u32 {
        self.len
    }

    /// `true` when the string has zero UTF-16 code units.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Trailing bytes a sequential body of `len` code units needs.
    #[must_use]
    pub fn trailing_bytes(latin1: bool, len: usize) -> usize {
        if latin1 { len } else { len * 2 }
    }

    /// Rope depth: `0` for flat / latin1 / sliced, `1..=MAX_ROPE_DEPTH`
    /// for cons.
    #[must_use]
    pub fn depth(&self) -> u8 {
        self.depth
    }
}

impl otter_gc::SafeTraceable for JsStringBody {
    const INLINE_RECORD: bool = true;
    otter_gc::image_scalars!(map, atom, len, hash, kind, depth, tail_len, private_tail, first, second; |body, tail| {
        match Self::repr(body) {
            JsStringBodyRepr::SeqLatin1 => {
                let bytes = string_tail::latin1(body);
                tail[..bytes.len()].copy_from_slice(bytes);
            }
            JsStringBodyRepr::SeqFlat => {
                let units = string_tail::wide(body);
                let output = &mut tail.as_chunks_mut::<2>().0[..units.len()];
                for (dst, unit) in output.iter_mut().zip(units) {
                    *dst = unit.to_ne_bytes();
                }
            }
            JsStringBodyRepr::Cons { .. } => tail[..INDEX_BYTES].fill(0),
            JsStringBodyRepr::Sliced { start, .. } => {
                tail[..INDEX_BYTES].copy_from_slice(&start.to_ne_bytes());
            }
        }
    });
    const IMAGE_TRACE_ONCE: bool = true;
    const MAP: otter_gc::cell_map::MapLayout<Self> = otter_gc::cell_map::MapLayout::new(
        otter_gc::cell_map::MapWord::of_type(JS_STRING_BODY_TYPE_TAG),
        std::mem::offset_of!(Self, map),
        |body: &Self| body.map.word(),
    );
    const TYPE_TAG: u8 = JS_STRING_BODY_TYPE_TAG;

    fn trace_slots_safe(&mut self, visitor: &mut BodyTracer<'_>) {
        visitor.handle(&mut self.first);
        visitor.handle(&mut self.second);
    }

    const SNAPSHOT_HANDLES: bool = true;

    /// Visited concurrently under the layout lock: flattening rewrites a
    /// rope's pointer words in place through
    /// [`crate::heap_read::CurrentEdit::publish_layout`], which holds the same lock.
    const CONCURRENT_MARKING: bool = true;
    const LAYOUT_LOCKED: bool = true;

    fn trace_concurrent_snapshot(
        snapshot: otter_gc::trace::ConcurrentSnapshot<'_, Self>,
        visit: &mut otter_gc::raw::ConcurrentSlotVisitor<'_>,
    ) -> bool {
        visit(snapshot.handle(otter_gc::gc_field!(JsStringBody, first)));
        visit(snapshot.handle(otter_gc::gc_field!(JsStringBody, second)));
        true
    }
}

/// Encode a valid UTF-8 source directly into the final sequential cell.
/// The collector sees the caller's roots before the initializer runs.
pub(super) fn alloc_utf8_string_with_roots(
    heap: &mut GcHeap,
    text: &str,
    external_visit: &mut PendingRoots<'_>,
) -> Result<(JsStringHandle, u32), otter_gc::OutOfMemory> {
    // Continuations and Latin-1 leading bytes are all below 0xC4.
    // Supplementary scalars have one leading byte >= 0xF0 and need two units.
    let latin1 = text.bytes().all(|byte| byte < 0xc4);
    let mut units = text.chars().count();
    if !latin1 {
        units += text.bytes().filter(|&byte| byte >= 0xf0).count();
    }
    let len = u32::try_from(units).map_err(|_| otter_gc::OutOfMemory::AllocationTooLarge {
        requested_bytes: units as u64 * if latin1 { 1 } else { 2 },
        max_bytes: u64::from(u32::MAX) * if latin1 { 1 } else { 2 },
    })?;
    let body = JsStringBody::seq(latin1, len);
    let placement = otter_gc::SitePlacement::Young(0);
    let handle = if latin1 {
        heap.alloc_inline_words(
            body,
            units,
            placement,
            external_visit,
            text.chars().map(|c| c as u8),
        )?
    } else {
        heap.alloc_inline_words(body, units, placement, external_visit, text.encode_utf16())?
    };
    Ok((handle, len))
}

/// Allocate a flat WTF-16 string body.
///
/// # Errors
/// Surfaces [`otter_gc::OutOfMemory`] verbatim.
pub fn alloc_flat_string_body_with_roots(
    heap: &mut GcHeap,
    units: &[u16],
    external_visit: &mut PendingRoots<'_>,
) -> Result<JsStringHandle, otter_gc::OutOfMemory> {
    alloc_flat_string_body_at(
        heap,
        units,
        otter_gc::SitePlacement::Young(0),
        external_visit,
    )
}

/// Allocate a sequential string body of `units` directly in old space, for
/// a string that lives as long as the isolate: no scavenge copies it, and a
/// root naming it need not be visited by one. It is Latin-1 when every unit
/// fits a byte, as every other sequential string is.
///
/// # Errors
/// Surfaces [`otter_gc::OutOfMemory`] verbatim.
pub(crate) fn alloc_old_string_body_with_roots(
    heap: &mut GcHeap,
    units: &[u16],
    external_visit: &mut PendingRoots<'_>,
) -> Result<JsStringHandle, otter_gc::OutOfMemory> {
    if units.iter().all(|&unit| unit <= 0xFF) {
        heap.alloc_inline_words(
            JsStringBody::seq(true, units.len() as u32),
            units.len(),
            otter_gc::SitePlacement::Old,
            external_visit,
            units.iter().map(|&unit| unit as u8),
        )
    } else {
        alloc_flat_string_body_at(heap, units, otter_gc::SitePlacement::Old, external_visit)
    }
}

/// Allocate a Latin-1 string body.
///
/// # Errors
/// Surfaces [`otter_gc::OutOfMemory`] verbatim.
pub fn alloc_latin1_string_body_with_roots(
    heap: &mut GcHeap,
    bytes: &[u8],
    external_visit: &mut PendingRoots<'_>,
) -> Result<JsStringHandle, otter_gc::OutOfMemory> {
    alloc_latin1_string_body_at(
        heap,
        bytes,
        otter_gc::SitePlacement::Young(0),
        external_visit,
    )
}

/// [`alloc_latin1_string_body_with_roots`] for an allocation site.
///
/// # Errors
/// Surfaces [`otter_gc::OutOfMemory`] verbatim.
pub(crate) fn alloc_latin1_string_body_at(
    heap: &mut GcHeap,
    bytes: &[u8],
    placement: otter_gc::SitePlacement,
    external_visit: &mut PendingRoots<'_>,
) -> Result<JsStringHandle, otter_gc::OutOfMemory> {
    heap.alloc_inline_words(
        JsStringBody::seq(true, bytes.len() as u32),
        bytes.len(),
        placement,
        external_visit,
        bytes.iter().copied(),
    )
}

/// An inline Latin-1 cell in an existing, noncollecting nursery reservation.
pub(crate) fn place_latin1(carve: &mut otter_gc::CellCarve<'_>, bytes: &[u8]) -> JsStringHandle {
    carve.place_inline_words(
        JsStringBody::seq(true, bytes.len() as u32),
        bytes.len(),
        bytes.iter().copied(),
    )
}

/// Allocate a flat WTF-16 string body for an allocation site.
///
/// # Errors
/// Surfaces [`otter_gc::OutOfMemory`] verbatim.
pub(crate) fn alloc_flat_string_body_at(
    heap: &mut GcHeap,
    units: &[u16],
    placement: otter_gc::SitePlacement,
    external_visit: &mut PendingRoots<'_>,
) -> Result<JsStringHandle, otter_gc::OutOfMemory> {
    heap.alloc_inline_words(
        JsStringBody::seq(false, units.len() as u32),
        units.len(),
        placement,
        external_visit,
        units.iter().copied(),
    )
}

/// Allocate a cons (`kind` [`STRING_REPR_CONS`], `second` the right child)
/// or sliced body (`second` the start) whose children the allocation keeps
/// rooted until its initializer writes them.
fn alloc_pair_body(
    heap: &mut GcHeap,
    body: JsStringBody,
    first: otter_gc::Local<'_, JsStringBody>,
    second: PairSecond<'_>,
    placement: otter_gc::SitePlacement,
) -> Result<JsStringHandle, otter_gc::OutOfMemory> {
    let mut body = body;
    let read = heap.init_read();
    body.first = read.load_local(&first);
    let start = match second {
        PairSecond::Handle(right) => {
            body.second = read.load_local(&right);
            0
        }
        PairSecond::Word(start) => start,
    };
    heap.alloc_inline_words(body, 1, placement, &mut |_| {}, std::iter::once(start))
}

/// A pending pair never carries an unrooted second child.
enum PairSecond<'a> {
    Handle(otter_gc::Local<'a, JsStringBody>),
    Word(u32),
}

/// Allocate a Latin-1 string body directly in old space through the heap's
/// diagnostic allocator, which neither collects nor charges the heap cap:
/// the message of an out-of-memory error is built while the nursery and
/// the cap are exhausted, beside its [`crate::object::alloc_diagnostic_object`]
/// instance.
///
/// # Errors
/// Surfaces [`otter_gc::OutOfMemory`] when old space has no room either.
pub(crate) fn alloc_latin1_string_body_diagnostic(
    heap: &mut GcHeap,
    bytes: &[u8],
) -> Result<JsStringHandle, otter_gc::OutOfMemory> {
    heap.alloc_old_diagnostic_inline_words(
        JsStringBody::seq(true, bytes.len() as u32),
        bytes.len(),
        bytes.iter().copied(),
    )
}

/// The ordinary pair needs no child conversion or rebalancing. Keep its
/// scalar suffix for a later in-place flatten to a slice.
fn direct_cons(
    left: JsStringHandle,
    right: JsStringHandle,
    len: u32,
    left_depth: u8,
    right_depth: u8,
    right_len: u32,
) -> Option<JsStringBody> {
    let depth = left_depth.max(right_depth);
    if len as usize <= SHORT_CONCAT_LATIN1
        || depth >= MAX_ROPE_DEPTH
        || (left_depth >= LATIN1_TAIL_DEPTH && right_len <= 4)
    {
        return None;
    }
    let mut body = JsStringBody::pair(STRING_REPR_CONS, len, depth + 1);
    body.first = left;
    body.second = right;
    Some(body)
}

/// Concatenate two GC string bodies into a `Cons` rope node.
///
/// A normal join allocates one node. At the depth limit, compact each
/// saturated operand, retaining a large prefix or suffix when possible.
///
/// # Errors
/// Returns [`StringConcatError::StringTooLong`] before flattening or allocation
/// when the exact UTF-16 length would exceed `u32::MAX`, or wraps the
/// collector's allocation failure in [`StringConcatError::OutOfMemory`].
pub fn concat_string_bodies(
    heap: &mut GcHeap,
    left: JsStringHandle,
    right: JsStringHandle,
    placement: otter_gc::SitePlacement,
) -> Result<JsStringHandle, StringConcatError> {
    let (left_len, left_depth) = heap.read_payload(left, |b| (b.len, b.depth()));
    let (right_len, right_depth) = heap.read_payload(right, |b| (b.len, b.depth()));

    if right_len == 0 {
        return Ok(left);
    }
    if left_len == 0 {
        return Ok(right);
    }

    let new_len = left_len
        .checked_add(right_len)
        .ok_or(StringConcatError::StringTooLong {
            left_len,
            right_len,
        })?;

    if let Some(body) = direct_cons(left, right, new_len, left_depth, right_depth, right_len) {
        return Ok(heap.alloc_inline_words(
            body,
            1,
            placement,
            &mut |_| {},
            std::iter::once(0u32),
        )?);
    }

    // Short-result fast path: when the concatenation is short and both sides
    // are already materialised (non-cons/non-sliced), build the flat result
    // directly. A `Cons` node for a tiny result (`"k" + i` keys, small
    // id/label joins) is pure overhead — it retains both children and forces
    // a rope walk on every later hash/compare and an eventual flatten. The
    // sequential result is no larger than the rope and is read in O(1).
    if (new_len as usize) <= SHORT_CONCAT_LATIN1 {
        let mut units = [0u16; SHORT_CONCAT_LATIN1];
        let mut n = 0usize;
        let mut all_latin1 = true;
        let mut both_flat = true;
        for handle in [left, right] {
            let flat = heap.read_resident(handle, |b| match string_tail::flat(b) {
                Some(CodeUnits::Latin1(bytes)) => {
                    for &byte in bytes {
                        units[n] = u16::from(byte);
                        n += 1;
                    }
                    true
                }
                Some(CodeUnits::Utf16(wide)) => {
                    all_latin1 = false;
                    for &unit in wide {
                        units[n] = unit;
                        n += 1;
                    }
                    true
                }
                None => false,
            });
            if !flat {
                both_flat = false;
                break;
            }
        }
        if both_flat && (all_latin1 || n <= SHORT_CONCAT_FLAT) {
            return Ok(if all_latin1 {
                let mut bytes = [0u8; SHORT_CONCAT_LATIN1];
                for (dst, &unit) in bytes.iter_mut().zip(units[..n].iter()) {
                    *dst = unit as u8;
                }
                alloc_latin1_string_body_at(heap, &bytes[..n], placement, &mut |_| {})?
            } else {
                alloc_flat_string_body_at(heap, &units[..n], placement, &mut |_| {})?
            });
        }
    }

    if left_depth >= LATIN1_TAIL_DEPTH
        && (1..=4).contains(&right_len)
        && let Some(packet) = heap.read_resident(right, |body| match string_tail::flat(body) {
            Some(CodeUnits::Latin1(bytes)) => {
                let mut packet = [0; 4];
                packet[..bytes.len()].copy_from_slice(bytes);
                Some(packet)
            }
            _ => None,
        })
        && let Some(result) = latin1_tail::append(
            heap,
            left,
            left_depth,
            new_len,
            &packet[..right_len as usize],
            placement,
        )?
    {
        return Ok(result);
    }

    if (left_depth == MAX_ROPE_DEPTH) != (right_depth == MAX_ROPE_DEPTH) {
        let prefix = left_depth == MAX_ROPE_DEPTH;
        let (root, extra, extra_len, extra_depth) = if prefix {
            (left, right, right_len, right_depth)
        } else {
            (right, left, left_len, left_depth)
        };
        if extra_depth == 0
            && extra_len <= if prefix { left_len } else { right_len }
            && let Some(result) = extend_saturated_rope(heap, root, extra, prefix, placement)?
        {
            return Ok(result);
        }
    }

    // Open one scope for both the compaction and the final pair. Compacting
    // the left operand may move the right, and vice versa. Reload the right
    // only when it needs compaction.
    let scope = otter_gc::HandleScope::new(heap.handle_stack());
    let (left, left_depth, right) = if left_depth == MAX_ROPE_DEPTH {
        let sibling = scope.local(right, heap);
        let (result, depth) = compact_deep_rope(heap, left, placement)?;
        (scope.local(result, heap), depth, sibling)
    } else {
        (
            scope.local(left, heap),
            left_depth,
            scope.local(right, heap),
        )
    };
    let (right, right_depth) = if right_depth == MAX_ROPE_DEPTH {
        let source = heap.init_read().load_local(&right);
        let (result, depth) = compact_deep_rope(heap, source, placement)?;
        (scope.local(result, heap), depth)
    } else {
        (right, right_depth)
    };

    let final_depth = left_depth.max(right_depth).saturating_add(1);

    Ok(alloc_pair_body(
        heap,
        JsStringBody::pair(STRING_REPR_CONS, new_len, final_depth),
        left,
        PairSecond::Handle(right),
        placement,
    )?)
}

/// Append already packed Latin-1 units without materializing a temporary
/// operand. Packed producers give this function at most one tail's capacity.
pub(crate) fn append_latin1_span(
    heap: &mut GcHeap,
    left: JsStringHandle,
    packet: &[u8],
) -> Result<JsStringHandle, StringConcatError> {
    assert!(packet.len() <= usize::from(LATIN1_TAIL_CAPACITY));
    if packet.is_empty() {
        return Ok(left);
    }
    let (left_len, depth) = heap.read_payload(left, |body| (body.len, body.depth()));
    let right_len = packet.len() as u32;
    let new_len = left_len
        .checked_add(right_len)
        .ok_or(StringConcatError::StringTooLong {
            left_len,
            right_len,
        })?;
    let placement = otter_gc::SitePlacement::Young(0);
    if left_len == 0 {
        return Ok(alloc_latin1_string_body_at(
            heap,
            packet,
            placement,
            &mut |_| {},
        )?);
    }
    if new_len as usize <= SHORT_CONCAT_LATIN1 {
        let mut bytes = [0; SHORT_CONCAT_LATIN1];
        let copied = with_latin1(heap, left, |prefix| {
            bytes[..prefix.len()].copy_from_slice(prefix)
        });
        if copied.is_some() {
            bytes[left_len as usize..new_len as usize].copy_from_slice(packet);
            return Ok(alloc_latin1_string_body_at(
                heap,
                &bytes[..new_len as usize],
                placement,
                &mut |_| {},
            )?);
        }
    }
    if let Some(result) = latin1_tail::append(heap, left, depth, new_len, packet, placement)? {
        return Ok(result);
    }
    let (prefix, depth) = compact_deep_rope(heap, left, placement)?;
    let result = latin1_tail::append(heap, prefix, depth, new_len, packet, placement)?;
    Ok(result.expect("compaction leaves room for a Latin-1 tail"))
}

#[path = "rope_compaction.rs"]
mod rope_compaction;
use rope_compaction::{compact_deep_rope, extend_saturated_rope};
#[path = "latin1_tail.rs"]
mod latin1_tail;
#[path = "rope_materialize.rs"]
mod rope_materialize;
pub(crate) use rope_materialize::{alloc_string_parts, copy_to_utf16, fits_latin1};

/// Take an O(1) substring view over a contiguous parent. Cons sources
/// materialise only the requested range. Bounds are clamped to `[0, len()]`.
///
/// # Errors
/// Surfaces [`otter_gc::OutOfMemory`] verbatim.
pub fn slice_string_body(
    heap: &mut GcHeap,
    string: JsStringHandle,
    start: u32,
    length: u32,
) -> Result<JsStringHandle, otter_gc::OutOfMemory> {
    let total = heap.read_payload(string, |b| b.len);
    let start = start.min(total);
    let length = length.min(total.saturating_sub(start));
    if length == 0 {
        return alloc_flat_string_body_with_roots(heap, &[], &mut |_| {});
    }
    // Inspect the source variant once; for Sliced / Cons we may
    // need to allocate, so we collect the inputs first and avoid
    // holding a payload borrow across the alloc.
    enum SliceSource {
        Flat,
        SlicedCollapse {
            parent: JsStringHandle,
            abs_start: u32,
        },
        Cons,
    }
    let src = heap.read_resident(string, |b| match JsStringBody::repr(b) {
        JsStringBodyRepr::SeqFlat | JsStringBodyRepr::SeqLatin1 => SliceSource::Flat,
        JsStringBodyRepr::Sliced {
            parent,
            start: pstart,
        } => SliceSource::SlicedCollapse {
            parent,
            abs_start: pstart + start,
        },
        JsStringBodyRepr::Cons { .. } => SliceSource::Cons,
    });
    match src {
        SliceSource::Flat => slice_view(heap, string, start, length),
        // Compose into a single view over the original parent; never
        // produce Sliced(Sliced(...)).
        SliceSource::SlicedCollapse { parent, abs_start } => {
            slice_view(heap, parent, abs_start, length)
        }
        SliceSource::Cons => {
            // Avoid flattening the whole rope for small substrings. Parsers
            // commonly slice thousands of short fields out of one large
            // concatenated input string; materialising the full source for
            // each field turns that workload into quadratic heap pressure.
            let scope = otter_gc::HandleScope::new(heap.handle_stack());
            rope_materialize::materialize(heap, &scope.local(string, heap), start, length)
        }
    }
}

/// How a substring of a contiguous parent is built.
enum SubstringBody<'a> {
    /// Copied into a sequential body: short, so it retains no parent.
    Latin1(&'a [u8]),
    /// Copied wide units.
    Wide(&'a [u16]),
    /// A view sharing the parent.
    View,
}

/// The body a substring of `length` units of `content` takes.
fn substring_body(content: CodeUnits<'_>) -> SubstringBody<'_> {
    match content {
        CodeUnits::Latin1(bytes) if bytes.len() <= SHORT_CONCAT_LATIN1 => {
            SubstringBody::Latin1(bytes)
        }
        CodeUnits::Utf16(units) if units.len() <= SHORT_CONCAT_FLAT => SubstringBody::Wide(units),
        _ => SubstringBody::View,
    }
}

/// An immutable span of a sequential parent's units. This contains no
/// interior address: allocation owners can retain it by rooting its parent.
#[derive(Clone, Copy)]
pub(crate) struct ContiguousString {
    parent: JsStringHandle,
    base: u32,
    len: u32,
    latin1: bool,
}

/// A contiguous substring source for a noncollecting reservation.
/// A plan records only offsets. The parent is read under the heap borrow
/// when a shared unit is requested or a short copy is placed.
pub(crate) struct SubstringSource {
    span: ContiguousString,
}

/// One substring of a [`SubstringSource`], decided before any cell is
/// placed: the heap's shared string, a short copy, or a view of the parent.
#[derive(Clone, Copy)]
pub(crate) enum SubstringCell {
    Shared(JsStringHandle),
    Latin1 { start: u32, length: u32 },
    Wide { start: u32, length: u32 },
    View { start: u32, length: u32 },
}

impl SubstringSource {
    /// The source of `string`'s substrings, when it reads contiguously.
    pub(crate) fn of(heap: &GcHeap, string: JsStringHandle) -> Option<Self> {
        Self::with_units(heap, string, |source, _| source)
    }

    /// Lend the original width and range only for the pinned body visit.
    /// Plans can leave this callback, borrowed code units cannot.
    #[inline]
    pub(crate) fn with_units<R>(
        heap: &GcHeap,
        string: JsStringHandle,
        visit: impl FnOnce(Self, CodeUnits<'_>) -> R,
    ) -> Option<R> {
        heap.read_resident(string, |original| {
            with_contiguous(heap, string, original, |span, units| {
                visit(Self { span }, units)
            })
        })
    }

    /// An address-free view of the same units, for callers that root the parent.
    pub(crate) fn span(&self) -> ContiguousString {
        self.span
    }

    /// The cell the substring at `range` takes and its bytes from the
    /// allocation buffer: zero for a shared string.
    pub(crate) fn plan(
        &self,
        heap: &GcHeap,
        subject: JsStringHandle,
        range: std::ops::Range<usize>,
    ) -> (SubstringCell, usize) {
        if range.start == 0 && range.end == self.span.len as usize {
            return (SubstringCell::Shared(subject), 0);
        }
        let length = range.len() as u32;
        let start = self.span.base + range.start as u32;
        if range.len() <= 1 {
            let unit = (range.len() == 1).then(|| {
                heap.read_resident(self.span.parent, |body| {
                    if self.span.latin1 {
                        u16::from(string_tail::latin1(body)[start as usize])
                    } else {
                        string_tail::wide(body)[start as usize]
                    }
                })
            });
            if let Some(shared) =
                crate::string::JsString::shared_unit_string(range.len(), unit, heap)
            {
                return (SubstringCell::Shared(shared.handle()), 0);
            }
        }
        if self.span.latin1 && range.len() <= SHORT_CONCAT_LATIN1 {
            (
                SubstringCell::Latin1 { start, length },
                GcHeap::cell_bytes::<JsStringBody>(range.len()),
            )
        } else if !self.span.latin1 && range.len() <= SHORT_CONCAT_FLAT {
            (
                SubstringCell::Wide { start, length },
                GcHeap::cell_bytes::<JsStringBody>(range.len() * 2),
            )
        } else {
            (
                SubstringCell::View { start, length },
                GcHeap::cell_bytes::<JsStringBody>(INDEX_BYTES),
            )
        }
    }

    /// Place the planned cell. Stage at most 24 bytes under the shared
    /// borrow before borrowing the carve exclusively for publication.
    pub(crate) fn place(
        &self,
        carve: &mut otter_gc::CellCarve<'_>,
        cell: SubstringCell,
    ) -> JsStringHandle {
        match cell {
            SubstringCell::Shared(handle) => handle,
            SubstringCell::Latin1 { start, length } => {
                let mut bytes = [0; SHORT_CONCAT_LATIN1];
                let dst = &mut bytes[..length as usize];
                carve.heap().read_resident(self.span.parent, |body| {
                    dst.copy_from_slice(
                        &string_tail::latin1(body)[start as usize..][..length as usize],
                    );
                });
                place_latin1(carve, dst)
            }
            SubstringCell::Wide { start, length } => {
                let mut units = [0; SHORT_CONCAT_FLAT];
                let dst = &mut units[..length as usize];
                carve.heap().read_resident(self.span.parent, |body| {
                    dst.copy_from_slice(
                        &string_tail::wide(body)[start as usize..][..length as usize],
                    );
                });
                carve.place_inline_words(
                    JsStringBody::seq(false, length),
                    dst.len(),
                    dst.iter().copied(),
                )
            }
            SubstringCell::View { start, length } => {
                let mut body =
                    JsStringBody::pair(JsStringBody::slice_kind(self.span.latin1), length, 0);
                body.first = self.span.parent;
                carve.place_inline_words(body, 1, std::iter::once(start))
            }
        }
    }
}

/// `length` units at `start` of the contiguous `parent`: copied into a
/// sequential body when short, otherwise a view sharing the parent.
fn slice_view(
    heap: &mut GcHeap,
    parent: JsStringHandle,
    start: u32,
    length: u32,
) -> Result<JsStringHandle, otter_gc::OutOfMemory> {
    let mut latin1 = [0u8; SHORT_CONCAT_LATIN1];
    let mut wide = [0u16; SHORT_CONCAT_FLAT];
    let (built, parent_is_latin1) = heap.read_resident(parent, |body| {
        let built = match substring_body(
            flat_content_range(body, start, length).expect("slice parent has contiguous content"),
        ) {
            SubstringBody::Latin1(bytes) => {
                latin1[..bytes.len()].copy_from_slice(bytes);
                Some((true, bytes.len()))
            }
            SubstringBody::Wide(units) => {
                wide[..units.len()].copy_from_slice(units);
                Some((false, units.len()))
            }
            SubstringBody::View => None,
        };
        (built, body.kind == STRING_REPR_SEQ_LATIN1)
    });
    match built {
        Some((true, len)) => alloc_latin1_string_body_with_roots(heap, &latin1[..len], &mut |_| {}),
        Some((false, len)) => alloc_flat_string_body_with_roots(heap, &wide[..len], &mut |_| {}),
        None => {
            let scope = otter_gc::HandleScope::new(heap.handle_stack());
            alloc_pair_body(
                heap,
                JsStringBody::pair(JsStringBody::slice_kind(parent_is_latin1), length, 0),
                scope.local(parent, heap),
                PairSecond::Word(start),
                otter_gc::SitePlacement::Young(0),
            )
        }
    }
}

/// Realise a rope or sliced body into a fresh sequential body by
/// visiting its ranges. An existing sequential body is returned directly.
///
/// # Errors
/// Surfaces [`otter_gc::OutOfMemory`] verbatim.
pub fn flatten_string_body(
    heap: &mut GcHeap,
    string: JsStringHandle,
) -> Result<JsStringHandle, otter_gc::OutOfMemory> {
    // Fast path — already flat.
    let (length, is_flat) = heap.read_payload(string, |body| {
        (
            body.len,
            matches!(body.kind, STRING_REPR_SEQ_FLAT | STRING_REPR_SEQ_LATIN1),
        )
    });
    if is_flat {
        return Ok(string);
    }
    let scope = otter_gc::HandleScope::new(heap.handle_stack());
    rope_materialize::materialize(heap, &scope.local(string, heap), 0, length)
}

/// Flatten a cons rope / slice view **in place**: materialize its contents once
/// and rewrite the body's `repr` to a flat body (Latin-1 when every unit fits in
/// a byte, else WTF-16). A no-op for already-flat bodies.
///
/// Ropes are flattened on first content access: a string built incrementally
/// (`s += chunk`) is a rope, and every scan over it (`indexOf`, `includes`,
/// `split`, …) would otherwise re-walk and re-materialize the whole rope.
/// Flattening the shared body once makes every later access — and every later
/// call on the same handle — hit the O(1) flat / Latin-1 fast paths with no
/// allocation. The body keeps its `id`, `len`, and `hash` (content is
/// unchanged). Return the relocated source handle. Only rooted copies
/// remain valid across the allocation.
pub fn flatten_in_place(
    heap: &mut GcHeap,
    string: JsStringHandle,
) -> Result<JsStringHandle, otter_gc::OutOfMemory> {
    // "Already flat" means the units can be read contiguously, which a slice
    // over a sequential parent can. Testing the variant instead would call a
    // flattened rope indirect — it is rewritten into exactly such a view — and
    // re-flatten it, allocating a fresh copy of the whole string on every
    // read. That is quadratic for the `/g` loop this exists to speed up.
    if is_contiguous(heap, string) {
        return Ok(string);
    }
    // Keep `string` rooted: allocating the flattened body can scavenge, and
    // the handle we are about to rewrite must be the forwarded one.
    let scope = otter_gc::HandleScope::new(heap.handle_stack());
    let rooted = scope.local(string, heap);
    let length = rooted.read(heap, JsStringBody::len);
    // A sequential body sizes its storage at allocation, so the rope cannot
    // become one in place. Allocate the flat string and turn the rope node
    // into a view over it: same length, same hash, same identity, the same
    // fixed children and index, and every later access takes the flat fast path
    // through one hop. The content is unchanged, so a hash computed earlier
    // stays exact.
    let flat = scope.local(
        rope_materialize::materialize(heap, &rooted, 0, length)?,
        heap,
    );
    let latin1 = flat.read(heap, |body| body.kind == STRING_REPR_SEQ_LATIN1);
    rooted
        .borrow_mut(heap)
        .publish_layout(&flat, latin1, JsStringBody::prepare_slice);
    let mut result = JsStringHandle::null();
    rooted.store_into(heap, &mut result);
    Ok(result)
}

/// Compare a JS string with a property key encoded by [`otter_bytecode::wtf16`].
/// Direct and sliced strings compare in place. A rope streams its leaves
/// in order, without allocating a widened copy of the string.
#[must_use]
#[inline]
pub fn eq_str(heap: &otter_gc::GcHeap, string: JsStringHandle, key: &str) -> bool {
    eq_str_in(heap, string, key)
}

/// [`eq_str`] over any heap reader.
#[inline]
pub(crate) fn eq_str_in(
    heap: &impl crate::heap_read::HeapRead,
    string: JsStringHandle,
    key: &str,
) -> bool {
    let ascii = key.is_ascii();
    heap.read_resident(string, |body| {
        if ascii && body.len as usize != key.len() {
            return false;
        }
        if let Some(equal) = with_contiguous(heap, string, body, |_, content| {
            if ascii && let CodeUnits::Latin1(bytes) = content {
                return bytes == key.as_bytes();
            }
            content.eq_spelling(key)
        }) {
            return equal;
        }
        rope_eq_key(heap, string, body.len, key)
    })
}

#[inline(never)]
fn rope_eq_key(
    heap: &impl crate::heap_read::HeapRead,
    string: JsStringHandle,
    len: u32,
    key: &str,
) -> bool {
    let mut expected = otter_bytecode::wtf16::units(key);
    try_visit_leaf_chunks(heap, string, 0, len, |_, _, chunk| {
        chunk.consume_prefix(&mut expected)
    }) && expected.next().is_none()
}

/// Copy all UTF-16 units into an owned vector, widening Latin-1 leaves in place.
#[must_use]
pub fn to_utf16_vec(heap: &otter_gc::GcHeap, string: JsStringHandle) -> Vec<u16> {
    to_utf16_vec_in(heap, string)
}

/// [`to_utf16_vec`] over any heap reader.
#[inline]
pub(crate) fn to_utf16_vec_in(
    heap: &impl crate::heap_read::HeapRead,
    string: JsStringHandle,
) -> Vec<u16> {
    materialize_utf16_vec(heap, string)
}

/// Borrow contiguous wide units directly. Widen Latin-1 or assemble
/// non-contiguous leaves only for the duration of the callback.
pub fn with_utf16<R>(heap: &GcHeap, string: JsStringHandle, f: impl FnOnce(&[u16]) -> R) -> R {
    with_code_units(heap, string, |content| match content {
        CodeUnits::Utf16(units) => f(units),
        CodeUnits::Latin1(bytes) => {
            let wide: Vec<_> = bytes.iter().copied().map(u16::from).collect();
            f(&wide)
        }
    })
}

/// A string's code units borrowed at the width they are stored in.
#[derive(Debug, Clone, Copy)]
pub enum CodeUnits<'a> {
    /// One byte per code unit; every unit is below `0x100`.
    Latin1(&'a [u8]),
    /// UTF-16 code units.
    Utf16(&'a [u16]),
}

impl CodeUnits<'_> {
    /// Number of code units.
    #[must_use]
    pub fn len(&self) -> usize {
        match self {
            Self::Latin1(bytes) => bytes.len(),
            Self::Utf16(units) => units.len(),
        }
    }

    /// Whether there are no code units.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The code unit at `index`, widened to UTF-16.
    #[must_use]
    pub fn get(&self, index: usize) -> Option<u16> {
        match self {
            Self::Latin1(bytes) => bytes.get(index).map(|&byte| u16::from(byte)),
            Self::Utf16(units) => units.get(index).copied(),
        }
    }

    /// Whether some unit equals `unit`.
    #[must_use]
    pub fn contains(&self, unit: u16) -> bool {
        match self {
            Self::Latin1(bytes) => u8::try_from(unit).is_ok_and(|byte| bytes.contains(&byte)),
            Self::Utf16(units) => units.contains(&unit),
        }
    }

    /// The units in `range`, at the same width.
    #[must_use]
    pub fn slice(&self, range: std::ops::Range<usize>) -> Self {
        match self {
            Self::Latin1(bytes) => CodeUnits::Latin1(&bytes[range]),
            Self::Utf16(units) => CodeUnits::Utf16(&units[range]),
        }
    }
}

/// Run `f` over the string's code units at their stored width.
///
/// Direct strings and slices lend their original storage. Only a rope
/// requires a temporary UTF-16 buffer.
pub fn with_code_units<R>(
    heap: &GcHeap,
    string: JsStringHandle,
    f: impl FnOnce(CodeUnits<'_>) -> R,
) -> R {
    let mut f = Some(f);
    if let Some(result) = SubstringSource::with_units(heap, string, |_, units| {
        (f.take().expect("unused reader"))(units)
    }) {
        return result;
    }
    let units = materialize_utf16_vec(heap, string);
    (f.take().expect("unused reader"))(CodeUnits::Utf16(&units))
}

/// Run `f` over a contiguous Latin-1 view, following one collapsed slice hop.
///
/// Direct and sliced Latin-1 bodies therefore share the same allocation-free
/// reader path. Wide bodies and cons ropes return `None`.
pub fn with_latin1<R>(
    heap: &GcHeap,
    string: JsStringHandle,
    f: impl FnOnce(&[u8]) -> R,
) -> Option<R> {
    SubstringSource::with_units(heap, string, |_, units| match units {
        CodeUnits::Latin1(bytes) => Some(f(bytes)),
        CodeUnits::Utf16(_) => None,
    })?
}

/// The atom interned for the string's content, looked up from its units in
/// place. `None` when the content is a rope no read has flattened, whose
/// units would first have to be materialised.
#[must_use]
pub(crate) fn lookup_atom_in_place(
    heap: &GcHeap,
    string: JsStringHandle,
    names: &crate::property_atom::NameInterner,
) -> Option<crate::property_atom::AtomId> {
    use crate::property_atom::NameUnits;
    SubstringSource::with_units(heap, string, |_, units| {
        names.lookup_units(match units {
            CodeUnits::Latin1(bytes) => NameUnits::Latin1(bytes),
            CodeUnits::Utf16(units) => NameUnits::Utf16(units),
        })
    })
}

/// Whether the string's code units can be borrowed through a direct body or a
/// collapsed slice view, without materialising a rope.
#[must_use]
pub fn is_contiguous(heap: &GcHeap, string: JsStringHandle) -> bool {
    // A slice is collapsed to a sequential parent at construction.
    heap.read_payload(string, |body| !body.is_cons())
}

/// Resolve the original width and visible range under one borrow per
/// owner. A rope never enters the visitor.
#[inline(always)]
fn with_contiguous<R>(
    heap: &impl crate::heap_read::HeapRead,
    string: JsStringHandle,
    original: &otter_gc::raw::Resident<'_, JsStringBody>,
    visit: impl FnOnce(ContiguousString, CodeUnits<'_>) -> R,
) -> Option<R> {
    let len = original.len;
    let read = |parent, base, units: CodeUnits<'_>| {
        let span = ContiguousString {
            parent,
            base,
            len,
            latin1: matches!(units, CodeUnits::Latin1(_)),
        };
        visit(span, units)
    };
    if let Some(units) = string_tail::flat(original) {
        return Some(read(string, 0, units));
    }
    if original.is_slice() {
        let (parent, base) = string_tail::view(original);
        return heap.read_resident(parent, |body| {
            flat_content_range(body, base, len).map(|units| read(parent, base, units))
        });
    }
    None
}

/// Borrow `body`'s contiguous units narrowed to `start..start + len`.
fn flat_content_range<'a>(
    body: &'a otter_gc::raw::Resident<'_, JsStringBody>,
    start: u32,
    len: u32,
) -> Option<CodeUnits<'a>> {
    let start = start as usize;
    Some(string_tail::flat(body)?.slice(start..start + len as usize))
}

/// Copy a string's UTF-16 units in source order.
fn materialize_utf16_vec(
    heap: &impl crate::heap_read::HeapRead,
    string: JsStringHandle,
) -> Vec<u16> {
    let len = heap.read_payload(string, |body| body.len);
    to_utf16_vec_slice(heap, string, 0, len)
}

fn to_utf16_vec_slice(
    heap: &impl crate::heap_read::HeapRead,
    string: JsStringHandle,
    start: u32,
    length: u32,
) -> Vec<u16> {
    let mut out = Vec::with_capacity(length as usize);
    visit_chunks(heap, string, start, length, |chunk| match chunk {
        CodeUnits::Utf16(units) => out.extend_from_slice(units),
        CodeUnits::Latin1(bytes) => out.extend(bytes.iter().copied().map(u16::from)),
    });
    out
}

/// Visit borrowed ranges of leaves, at their stored width, without flattening
/// or collecting. A caller that decodes UTF-16 must carry a trailing high
/// surrogate across adjacent leaves.
pub(crate) fn visit_chunks(
    heap: &impl crate::heap_read::HeapRead,
    string: JsStringHandle,
    start: u32,
    length: u32,
    mut visit: impl FnMut(CodeUnits<'_>),
) {
    visit_leaf_chunks(heap, string, start, length, |_, _, chunk| visit(chunk));
}

/// Visit the same borrowed chunks together with their sequential owner and
/// starting unit. A planner may retain and root those owners across allocation.
fn visit_leaf_chunks(
    heap: &impl crate::heap_read::HeapRead,
    string: JsStringHandle,
    start: u32,
    length: u32,
    mut visit: impl FnMut(JsStringHandle, u32, CodeUnits<'_>),
) {
    try_visit_leaf_chunks(heap, string, start, length, |owner, start, units| {
        visit(owner, start, units);
        true
    });
}

fn try_visit_leaf_chunks(
    heap: &impl crate::heap_read::HeapRead,
    string: JsStringHandle,
    start: u32,
    length: u32,
    mut visit: impl FnMut(JsStringHandle, u32, CodeUnits<'_>) -> bool,
) -> bool {
    let mut stack = smallvec::SmallVec::<[_; 8]>::new();
    stack.push((string, start, length));
    while let Some((node, start, length)) = stack.pop() {
        enum Resolved {
            Done(bool),
            Sliced {
                parent: JsStringHandle,
                abs_start: u32,
            },
            Cons {
                left: JsStringHandle,
                right: JsStringHandle,
                left_len: u32,
            },
        }
        let resolved = heap.read_resident(node, |b| match JsStringBody::repr(b) {
            JsStringBodyRepr::SeqFlat | JsStringBodyRepr::SeqLatin1 => {
                let units = string_tail::flat(b).expect("sequential leaf");
                let s = (start as usize).min(units.len());
                let e = s.saturating_add(length as usize).min(units.len());
                Resolved::Done(visit(node, s as u32, units.slice(s..e)))
            }
            JsStringBodyRepr::Sliced {
                parent,
                start: pstart,
            } => Resolved::Sliced {
                parent,
                abs_start: pstart + start,
            },
            JsStringBodyRepr::Cons { left, right, .. } => Resolved::Cons {
                left,
                right,
                left_len: heap.read_payload(left, |lb| lb.len),
            },
        });
        match resolved {
            Resolved::Done(false) => return false,
            Resolved::Done(true) => {}
            Resolved::Sliced { parent, abs_start } => {
                stack.push((parent, abs_start, length));
            }
            Resolved::Cons {
                left,
                right,
                left_len,
            } => {
                // Compute how `[start, start+length)` splits across
                // the left / right children. Push right then left
                // so the left is processed first (LIFO).
                let split = left_len.min(start.saturating_add(length));
                let left_take = split.saturating_sub(start);
                let right_take = length.saturating_sub(left_take);
                let right_start = start.saturating_sub(left_len);
                if right_take > 0 {
                    stack.push((right, right_start, right_take));
                }
                if left_take > 0 {
                    stack.push((left, start, left_take));
                }
            }
        }
    }
    true
}

impl CodeUnits<'_> {
    #[inline(never)]
    fn eq_spelling(self, key: &str) -> bool {
        let mut expected = otter_bytecode::wtf16::units(key);
        self.consume_prefix(&mut expected) && expected.next().is_none()
    }

    /// A spelling can cross leaf boundaries, including between the two
    /// halves of a supplementary code point.
    fn consume_prefix(self, expected: &mut impl Iterator<Item = u16>) -> bool {
        match self {
            Self::Latin1(bytes) => bytes.iter().all(|&b| expected.next() == Some(u16::from(b))),
            Self::Utf16(units) => units.iter().all(|&u| expected.next() == Some(u)),
        }
    }

    /// Lexicographic code-unit ordering across any pairing of Latin-1 /
    /// WTF-16 storage. Latin-1 bytes zero-extend to their code units, so
    /// byte order and code-unit order agree and the two-byte case compares
    /// the raw slices directly.
    fn content_cmp(&self, other: &CodeUnits<'_>) -> std::cmp::Ordering {
        match (self, other) {
            (CodeUnits::Latin1(a), CodeUnits::Latin1(b)) => a.cmp(b),
            (CodeUnits::Utf16(a), CodeUnits::Utf16(b)) => a.cmp(b),
            (CodeUnits::Latin1(bytes), CodeUnits::Utf16(units)) => bytes
                .iter()
                .map(|&b| u16::from(b))
                .cmp(units.iter().copied()),
            (CodeUnits::Utf16(units), CodeUnits::Latin1(bytes)) => units
                .iter()
                .copied()
                .cmp(bytes.iter().map(|&b| u16::from(b))),
        }
    }

    /// Code-unit equality across any pairing of Latin-1 / WTF-16 storage. A
    /// Latin-1 byte zero-extends to its `u16` code unit.
    fn content_eq(&self, other: &CodeUnits<'_>) -> bool {
        match (self, other) {
            (CodeUnits::Latin1(a), CodeUnits::Latin1(b)) => a == b,
            (CodeUnits::Utf16(a), CodeUnits::Utf16(b)) => a == b,
            (CodeUnits::Latin1(bytes), CodeUnits::Utf16(units))
            | (CodeUnits::Utf16(units), CodeUnits::Latin1(bytes)) => {
                bytes.len() == units.len()
                    && bytes
                        .iter()
                        .zip(units.iter())
                        .all(|(&byte, &unit)| u16::from(byte) == unit)
            }
        }
    }
}

/// Two-string equality on UTF-16 code units. Fast paths:
/// - identity (`Gc::eq`);
/// - length mismatch returns `false` immediately;
/// - hash mismatch returns `false` immediately;
/// - both sides flat: direct in-place content compare (no materialisation).
#[must_use]
pub fn equals_string_bodies(heap: &GcHeap, a: JsStringHandle, b: JsStringHandle) -> bool {
    if a == b {
        return true;
    }
    // Length, recorded atoms and, when both are computed, hash decide first;
    // a `Cons` / `Sliced` body falls through to the in-place or streaming
    // compare.
    if let Some(answer) = heap.read_resident(a, |ba| {
        heap.read_resident(b, |bb| {
            if ba.len != bb.len {
                return Some(false);
            }
            if ba.len == 0 {
                return Some(true);
            }
            if ba.atom != 0 && bb.atom != 0 {
                return Some(ba.atom == bb.atom);
            }
            if ba.hash != 0 && bb.hash != 0 && ba.hash != bb.hash {
                return Some(false);
            }
            with_contiguous(heap, a, ba, |_, left| {
                with_contiguous(heap, b, bb, |_, right| left.content_eq(&right))
            })?
        })
    }) {
        return answer;
    }
    super::code_units::CodeUnits::new(heap, a).eq(super::code_units::CodeUnits::new(heap, b))
}

/// Lexicographic code-unit ordering of two string bodies. Both sides flat
/// (inline or side storage, either width) compare in place; a `Cons` /
/// `Sliced` operand streams the immutable rope content with a bounded frontier.
#[must_use]
pub fn compare_string_bodies(
    heap: &GcHeap,
    a: JsStringHandle,
    b: JsStringHandle,
) -> std::cmp::Ordering {
    if a == b {
        return std::cmp::Ordering::Equal;
    }
    if let Some(result) = SubstringSource::with_units(heap, a, |_, left| {
        SubstringSource::with_units(heap, b, |_, right| left.content_cmp(&right))
    })
    .flatten()
    {
        return result;
    }
    super::code_units::CodeUnits::new(heap, a).cmp(super::code_units::CodeUnits::new(heap, b))
}

/// Copy a short Latin-1 string or slice into a fixed concatenation buffer.
pub fn read_short_flat_latin1(
    heap: &GcHeap,
    handle: JsStringHandle,
    out: &mut [u8; 32],
) -> Option<usize> {
    with_latin1(heap, handle, |bytes| {
        out.get_mut(..bytes.len())?.copy_from_slice(bytes);
        Some(bytes.len())
    })?
}

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

/// FNV-1a over UTF-16 code units, one code unit per step.
#[must_use]
pub fn hash_utf16(units: &[u16]) -> u64 {
    units.iter().fold(FNV_OFFSET, |hash, &unit| {
        (hash ^ u64::from(unit)).wrapping_mul(FNV_PRIME)
    })
}

/// [`hash_utf16`] of the zero-extended Latin-1 bytes.
#[must_use]
pub fn hash_latin1(bytes: &[u8]) -> u64 {
    bytes.iter().fold(FNV_OFFSET, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(FNV_PRIME)
    })
}

/// Content hash of `string`, computed on first request and cached in the
/// body.
pub fn string_hash(heap: &mut GcHeap, string: JsStringHandle) -> u32 {
    let cached = heap.read_payload(string, |body| body.hash);
    if cached != 0 {
        return cached;
    }
    let hash = content_hash(heap, string);
    heap.set_scalar(string, otter_gc::gc_field!(JsStringBody, hash), hash);
    hash
}

/// [`string_hash`] for a caller holding only a shared heap: the cached hash
/// when present, otherwise computed without caching.
#[must_use]
pub fn peek_string_hash(heap: &GcHeap, string: JsStringHandle) -> u32 {
    let cached = heap.read_payload(string, |body| body.hash);
    if cached != 0 {
        cached
    } else {
        content_hash(heap, string)
    }
}

/// Exact hash of the code units of any representation, folded to 32 bits;
/// never zero, which marks a hash not yet computed.
fn content_hash(heap: &GcHeap, string: JsStringHandle) -> u32 {
    let hash = SubstringSource::with_units(heap, string, |_, units| match units {
        CodeUnits::Latin1(bytes) => hash_latin1(bytes),
        CodeUnits::Utf16(units) => hash_utf16(units),
    })
    .unwrap_or_else(|| {
        super::code_units::CodeUnits::new(heap, string).fold(FNV_OFFSET, |hash, unit| {
            (hash ^ u64::from(unit)).wrapping_mul(FNV_PRIME)
        })
    });
    fold_hash(hash)
}

/// A 64-bit code-unit hash folded to the nonzero 32-bit cached form.
#[must_use]
pub(crate) const fn fold_hash(hash: u64) -> u32 {
    let folded = ((hash ^ (hash >> 32)) & 0xFFFF_FFFF) as u32;
    if folded == 0 { 1 } else { folded }
}

/// Only the encoded scalar cache is writable during atom publication.
pub(crate) fn cache_atom(
    heap: &mut GcHeap,
    string: JsStringHandle,
    atom: crate::property_atom::AtomId,
) {
    use crate::heap_read::CurrentMutation as _;
    heap.set_scalar(
        string,
        otter_gc::gc_field!(JsStringBody, atom),
        atom.raw().wrapping_add(1),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_roots(_v: &mut otter_gc::BodyTracer<'_>) {}

    #[test]
    fn image_preserves_string_width_and_pair_words_without_copying_reserve() {
        let mut heap = GcHeap::new().unwrap();
        const PAIR_BYTES: usize = 8;
        let write_tail = |heap: &GcHeap, handle| {
            heap.read_resident(handle, |body| {
                let mut bytes = [0; size_of::<JsStringBody>() + PAIR_BYTES];
                let write = <JsStringBody as otter_gc::SafeTraceable>::IMAGE_WRITER.unwrap();
                write(body, &mut bytes);
                let edges = std::mem::offset_of!(JsStringBody, first);
                let start = size_of::<JsStringBody>();
                let words = std::array::from_fn::<_, 2, _>(|i| {
                    let at = edges + 4 * i;
                    u32::from_ne_bytes(bytes[at..at + 4].try_into().unwrap())
                });
                (words, *bytes[start..].first_chunk::<PAIR_BYTES>().unwrap())
            })
        };
        let old = otter_gc::SitePlacement::Old;
        let scope = otter_gc::HandleScope::new(heap.handle_stack());
        let latin1 = heap
            .alloc_inline_words(
                JsStringBody::seq(true, 3),
                PAIR_BYTES,
                old,
                &mut empty_roots,
                [0xff_u8, 1, 2, 9, 9, 9, 9, 9].into_iter(),
            )
            .unwrap();
        assert_eq!(
            write_tail(&heap, latin1),
            ([0; 2], [0xff, 1, 2, 0, 0, 0, 0, 0])
        );

        let right = scope.local(latin1, &heap);
        let units = [0xd800_u16, 0x1200, 0xdfff, 1];
        let flat = alloc_flat_string_body_at(&mut heap, &units, old, &mut empty_roots).unwrap();
        assert_eq!(
            write_tail(&heap, flat),
            (
                [0; 2],
                units
                    .map(u16::to_ne_bytes)
                    .as_flattened()
                    .try_into()
                    .unwrap()
            )
        );

        let left = scope.local(flat, &heap);
        let parent = scope.local(flat, &heap);
        let rope = alloc_pair_body(
            &mut heap,
            JsStringBody::pair(STRING_REPR_CONS, 7, 1),
            left,
            PairSecond::Handle(right),
            old,
        )
        .unwrap();
        assert_eq!(
            write_tail(&heap, rope),
            ([flat.offset(), latin1.offset()], [0; 8])
        );
        let slice = alloc_pair_body(
            &mut heap,
            JsStringBody::pair(STRING_REPR_SLICED_FLAT, 2, 0),
            parent,
            PairSecond::Word(1),
            old,
        )
        .unwrap();
        assert_eq!(
            write_tail(&heap, slice),
            (
                [flat.offset(), 0],
                [1u32, 0]
                    .map(u32::to_ne_bytes)
                    .as_flattened()
                    .try_into()
                    .unwrap()
            )
        );
    }

    #[test]
    fn sequential_string_allocations_preserve_width_and_placement() {
        let mut heap = GcHeap::new().expect("heap");
        let mut roots = empty_roots;
        let inline = alloc_flat_string_body_with_roots(&mut heap, &[0x1234], &mut roots)
            .expect("inline flat");
        assert!(heap.is_young(inline));

        let sequential_units = vec![0x1234; SHORT_CONCAT_FLAT + 1];
        let sequential =
            alloc_flat_string_body_with_roots(&mut heap, &sequential_units, &mut roots)
                .expect("sequential flat");
        assert!(heap.is_young(sequential));

        let latin1 = alloc_latin1_string_body_with_roots(&mut heap, b"latin1", &mut roots)
            .expect("inline latin1");
        assert!(heap.is_young(latin1));

        let sequential_bytes = vec![b'x'; SHORT_CONCAT_LATIN1 + 1];
        let sequential_latin1 =
            alloc_latin1_string_body_with_roots(&mut heap, &sequential_bytes, &mut roots)
                .expect("sequential latin1");
        assert!(heap.is_young(sequential_latin1));

        for text in ["", "a\0ÿ", "Ā", "a🦦ÿ"] {
            let units: Vec<_> = text.encode_utf16().collect();
            let (young, len) = alloc_utf8_string_with_roots(&mut heap, text, &mut roots).unwrap();
            assert_eq!(len as usize, units.len());
            assert!(heap.is_young(young));
            let check = |body: &otter_gc::raw::Resident<'_, JsStringBody>| {
                if units.iter().all(|&unit| unit <= 0xff) {
                    assert!(
                        string_tail::latin1(body)
                            .iter()
                            .copied()
                            .map(u16::from)
                            .eq(units.iter().copied())
                    );
                } else {
                    assert_eq!(string_tail::wide(body), units);
                }
            };
            heap.read_resident(young, check);
            let old = alloc_old_string_body_with_roots(&mut heap, &units, &mut roots).unwrap();
            assert!(!heap.is_young(old));
            heap.read_resident(old, check);
        }
    }

    #[test]
    fn rooted_string_representations_survive_a_minor_collection() {
        let mut heap = GcHeap::new().expect("heap");
        let mut roots = empty_roots;
        let scope = otter_gc::HandleScope::new(heap.handle_stack());

        let inline_wide = scope.local(
            alloc_flat_string_body_with_roots(&mut heap, &[0x1234], &mut roots)
                .expect("inline wide"),
            &heap,
        );
        let wide_units = vec![0x2345; SHORT_CONCAT_FLAT + 1];
        let sequential_wide = scope.local(
            alloc_flat_string_body_with_roots(&mut heap, &wide_units, &mut roots)
                .expect("sequential wide"),
            &heap,
        );
        let inline_latin1 = scope.local(
            alloc_latin1_string_body_with_roots(&mut heap, b"latin1", &mut roots)
                .expect("inline latin1"),
            &heap,
        );
        let latin1_bytes = vec![b'x'; SHORT_CONCAT_LATIN1 + 1];
        let sequential_latin1 = scope.local(
            alloc_latin1_string_body_with_roots(&mut heap, &latin1_bytes, &mut roots)
                .expect("sequential latin1"),
            &heap,
        );
        let cons_left = scope.local(
            alloc_latin1_string_body_with_roots(&mut heap, b"abcdefghijklmnop", &mut roots)
                .expect("cons left"),
            &heap,
        );
        let cons_right = scope.local(
            alloc_latin1_string_body_with_roots(&mut heap, b"qrstuvwxyz012345", &mut roots)
                .expect("cons right"),
            &heap,
        );
        let left = cons_left.for_store(&heap);
        let right = cons_right.for_store(&heap);
        let cons = scope.local(
            concat_string_bodies(&mut heap, left, right, otter_gc::SitePlacement::Young(0))
                .expect("cons"),
            &heap,
        );
        let source = sequential_latin1.for_store(&heap);
        let sliced = scope.local(
            slice_string_body(&mut heap, source, 5, 10).expect("sliced"),
            &heap,
        );

        heap.collect_minor_with_roots(&mut roots)
            .expect("explicit minor collection");

        assert_eq!(
            to_utf16_vec(&heap, inline_wide.for_store(&heap)),
            vec![0x1234]
        );
        assert_eq!(
            to_utf16_vec(&heap, sequential_wide.for_store(&heap)),
            wide_units
        );
        assert_eq!(
            with_latin1(&heap, inline_latin1.for_store(&heap), |v| v.to_vec()),
            Some(b"latin1".to_vec())
        );
        assert_eq!(
            with_latin1(&heap, sequential_latin1.for_store(&heap), |v| v.to_vec()),
            Some(latin1_bytes)
        );
        assert_eq!(
            to_utf16_vec(&heap, cons.for_store(&heap)),
            b"abcdefghijklmnopqrstuvwxyz012345"
                .iter()
                .map(|&byte| u16::from(byte))
                .collect::<Vec<_>>()
        );
        assert_eq!(
            with_latin1(&heap, sliced.for_store(&heap), |v| v.to_vec()),
            Some(vec![b'x'; 10])
        );
    }

    #[test]
    fn cells_hold_exactly_their_kind_payload() {
        let mut heap = GcHeap::new().expect("heap");
        let mut roots = empty_roots;
        let size = |heap: &mut GcHeap, handle: JsStringHandle| {
            let scope = otter_gc::HandleScope::new(heap.handle_stack());
            scope.local(handle, heap).borrow(heap).size_bytes()
        };
        let short = alloc_latin1_string_body_with_roots(&mut heap, b"key", &mut roots).unwrap();
        assert_eq!(
            size(&mut heap, short),
            40,
            "header, fixed part, three bytes"
        );
        let wide = alloc_flat_string_body_with_roots(&mut heap, &[0x100; 6], &mut roots).unwrap();
        assert_eq!(size(&mut heap, wide), 48);
        let left = alloc_latin1_string_body_with_roots(&mut heap, &[b'a'; 30], &mut roots).unwrap();
        let cons =
            concat_string_bodies(&mut heap, left, left, otter_gc::SitePlacement::Young(0)).unwrap();
        assert_eq!(
            size(&mut heap, cons),
            40,
            "header, fixed children and reserved slice index"
        );
        heap.read_resident(cons, |b| {
            assert!(matches!(
                JsStringBody::repr(b),
                JsStringBodyRepr::Cons { depth: 1, .. }
            ));
        });
    }

    #[test]
    fn allocates_empty_flat_string() {
        let mut heap = GcHeap::new().expect("heap");
        let mut roots = empty_roots;
        let s = alloc_flat_string_body_with_roots(&mut heap, &[], &mut roots).expect("flat");
        heap.read_resident(s, |b| {
            assert_eq!(b.cached_atom(), None);
            assert_eq!(b.len(), 0);
            assert!(b.is_empty());
            assert!(matches!(JsStringBody::repr(b), JsStringBodyRepr::SeqFlat));
        });
        assert!(to_utf16_vec(&heap, s).is_empty());
    }

    #[test]
    fn allocates_long_flat_string() {
        let mut heap = GcHeap::new().expect("heap");
        let mut roots = empty_roots;
        let units: Vec<u16> = (0..200).map(|i| (i % 0xd7ff) as u16).collect();
        let s = alloc_flat_string_body_with_roots(&mut heap, &units, &mut roots).expect("flat");
        heap.read_resident(s, |b| {
            assert_eq!(b.len(), units.len() as u32);
            assert_eq!(b.hash, 0, "allocation never hashes");
            assert!(matches!(JsStringBody::repr(b), JsStringBodyRepr::SeqFlat));
        });
        assert_eq!(to_utf16_vec(&heap, s), units);
    }

    #[test]
    fn cons_concat_round_trips_to_utf16() {
        // Results within the inline-latin1 cap flatten in place; build operands
        // long enough that the concatenation stays an unflattened `Cons` rope.
        let mut heap = GcHeap::new().expect("heap");
        let mut roots = empty_roots;
        let scope = otter_gc::HandleScope::new(heap.handle_stack());
        let left_units: Vec<u16> = std::iter::repeat_n(b'a' as u16, 16).collect();
        let right_units: Vec<u16> = std::iter::repeat_n(b'b' as u16, 16).collect();
        let left = scope.local(
            alloc_flat_string_body_with_roots(&mut heap, &left_units, &mut roots).expect("left"),
            &heap,
        );
        let right =
            alloc_flat_string_body_with_roots(&mut heap, &right_units, &mut roots).expect("right");
        let left = left.for_store(&heap);
        let cons = concat_string_bodies(&mut heap, left, right, otter_gc::SitePlacement::Young(0))
            .expect("cons");
        heap.read_resident(cons, |b| {
            assert_eq!(b.len(), 32);
            assert!(matches!(
                JsStringBody::repr(b),
                JsStringBodyRepr::Cons { .. }
            ));
        });
        let mut expected = left_units.clone();
        expected.extend_from_slice(&right_units);
        assert_eq!(to_utf16_vec(&heap, cons), expected);
    }

    #[test]
    fn sliced_view_round_trips() {
        let mut heap = GcHeap::new().expect("heap");
        let mut roots = empty_roots;
        let units: Vec<u16> = b"hello world, hello sliced view of a wide parent"
            .iter()
            .map(|&b| b as u16)
            .collect();
        let flat = alloc_flat_string_body_with_roots(&mut heap, &units, &mut roots).expect("flat");
        let view = slice_string_body(&mut heap, flat, 6, 20).expect("slice");
        heap.read_resident(view, |b| {
            assert_eq!(b.len(), 20);
            assert!(matches!(
                JsStringBody::repr(b),
                JsStringBodyRepr::Sliced { .. }
            ));
        });
        assert_eq!(to_utf16_vec(&heap, view), units[6..26]);
    }

    #[test]
    #[should_panic(expected = "not a sequential WTF-16 string")]
    fn latin1_cannot_be_borrowed_as_wide_storage() {
        let mut heap = GcHeap::new().unwrap();
        let string =
            alloc_latin1_string_body_with_roots(&mut heap, &[42; 64], &mut empty_roots).unwrap();
        heap.read_resident(string, |body| {
            let _ = string_tail::wide(body);
        });
    }

    #[test]
    #[should_panic(expected = "not a sequential Latin-1 string")]
    fn slice_cannot_be_borrowed_as_sequential_storage() {
        let mut heap = GcHeap::new().unwrap();
        let parent =
            alloc_latin1_string_body_with_roots(&mut heap, &[42; 64], &mut empty_roots).unwrap();
        let view = slice_string_body(&mut heap, parent, 8, 32).unwrap();
        heap.read_resident(view, |body| {
            let _ = string_tail::latin1(body);
        });
    }

    #[test]
    fn latin1_body_round_trips() {
        let mut heap = GcHeap::new().expect("heap");
        let mut roots = empty_roots;
        let s =
            alloc_latin1_string_body_with_roots(&mut heap, b"hello", &mut roots).expect("latin1");
        heap.read_resident(s, |b| {
            assert_eq!(b.len(), 5);
            assert!(matches!(JsStringBody::repr(b), JsStringBodyRepr::SeqLatin1));
        });
        let expected: Vec<u16> = b"hello".iter().map(|&b| b as u16).collect();
        assert_eq!(to_utf16_vec(&heap, s), expected);
    }

    #[test]
    fn latin1_slice_is_a_width_preserving_view() {
        let mut heap = GcHeap::new().expect("heap");
        let mut roots = empty_roots;
        let scope = otter_gc::HandleScope::new(heap.handle_stack());
        let bytes = b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
        let parent = scope.local(
            alloc_latin1_string_body_with_roots(&mut heap, bytes, &mut roots)
                .expect("latin1 parent"),
            &heap,
        );
        let source = parent.for_store(&heap);
        let view = slice_string_body(&mut heap, source, 10, 30).expect("slice");
        let expected = &bytes[10..40];
        heap.read_resident(view, |body| {
            assert_eq!(body.len(), 30);
            assert_eq!(body.hash, 0, "slicing never hashes");
            assert!(matches!(
                JsStringBody::repr(body),
                JsStringBodyRepr::Sliced {
                    parent: actual,
                    start: 10
                } if actual == parent.for_store(&heap)
            ));
        });
        assert_eq!(
            string_hash(&mut heap, view),
            fold_hash(hash_latin1(expected))
        );
        assert_eq!(
            with_latin1(&heap, view, |slice| slice.to_vec()),
            Some(expected.to_vec())
        );
        let string = crate::string::JsString::from_gc_handle(&heap, view).expect("wrapper");
        assert_eq!(string.char_code_at(3, &heap), Some(u16::from(b'd')));
        assert_eq!(
            string.to_lossy_string(&heap),
            std::str::from_utf8(expected).expect("ascii")
        );
    }

    #[test]
    fn short_slice_is_an_inline_copy() {
        let mut heap = GcHeap::new().expect("heap");
        let mut roots = empty_roots;
        let parent = alloc_latin1_string_body_with_roots(
            &mut heap,
            b"0123456789abcdefghijklmnopqrstuvwxyz",
            &mut roots,
        )
        .expect("latin1 parent");
        let short = slice_string_body(&mut heap, parent, 10, 5).expect("slice");
        heap.read_resident(short, |body| {
            assert!(matches!(
                JsStringBody::repr(body),
                JsStringBodyRepr::SeqLatin1
            ));
        });
        assert_eq!(
            with_latin1(&heap, short, |slice| slice.to_vec()),
            Some(b"abcde".to_vec())
        );
        assert_eq!(
            peek_string_hash(&heap, short),
            fold_hash(hash_latin1(b"abcde"))
        );
    }

    #[test]
    fn slicing_a_latin1_slice_collapses_to_its_original_parent() {
        let mut heap = GcHeap::new().expect("heap");
        let mut roots = empty_roots;
        let scope = otter_gc::HandleScope::new(heap.handle_stack());
        let bytes = b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
        let parent = scope.local(
            alloc_latin1_string_body_with_roots(&mut heap, bytes, &mut roots)
                .expect("latin1 parent"),
            &heap,
        );
        let source = parent.for_store(&heap);
        let outer = slice_string_body(&mut heap, source, 10, 50).expect("outer");
        let inner = slice_string_body(&mut heap, outer, 5, 30).expect("inner");
        heap.read_resident(inner, |body| {
            assert!(matches!(
                JsStringBody::repr(body),
                JsStringBodyRepr::Sliced {
                    parent: actual,
                    start: 15
                } if actual == parent.for_store(&heap)
            ));
        });
        assert_eq!(
            with_latin1(&heap, inner, |slice| slice.to_vec()),
            Some(bytes[15..45].to_vec())
        );
        assert_eq!(
            string_hash(&mut heap, inner),
            fold_hash(hash_latin1(&bytes[15..45]))
        );
    }

    #[test]
    fn old_rope_keeps_young_children_and_preserves_slice_index_after_relayout() {
        let mut heap = GcHeap::new().unwrap();
        let rope = {
            let scope = otter_gc::HandleScope::new(heap.handle_stack());
            let parent =
                alloc_latin1_string_body_with_roots(&mut heap, b"xxhello", &mut empty_roots)
                    .unwrap();
            let parent = scope.local(parent, &heap);
            let slice = alloc_pair_body(
                &mut heap,
                JsStringBody::pair(STRING_REPR_SLICED_LATIN1, 5, 0),
                parent,
                PairSecond::Word(2),
                otter_gc::SitePlacement::Old,
            )
            .unwrap();
            let left = scope.local(slice, &heap);
            let right =
                alloc_flat_string_body_with_roots(&mut heap, &[0xd800, 0x3bb], &mut empty_roots)
                    .unwrap();
            let right = scope.local(right, &heap);
            alloc_pair_body(
                &mut heap,
                JsStringBody::pair(STRING_REPR_CONS, 7, 1),
                left,
                PairSecond::Handle(right),
                otter_gc::SitePlacement::Old,
            )
            .unwrap()
        };
        let scope = otter_gc::HandleScope::new(heap.handle_stack());
        let root = scope.local(rope, &heap);
        let expected = [104, 101, 108, 108, 111, 0xd800, 0x3bb];
        for flattened in [false, true] {
            if flattened {
                let handle = root.for_store(&heap);
                flatten_in_place(&mut heap, handle).unwrap();
            }
            heap.collect_minor(otter_gc::EmptyRoots).unwrap();
            heap.collect_full(&mut empty_roots).unwrap();
            let mut result = [0; 7];
            rope_materialize::copy_to_utf16(root.borrow(&heap), 0, &mut result);
            assert_eq!(result, expected);
            let key = otter_bytecode::wtf16::encode(&expected);
            assert!(eq_str(&heap, root.for_store(&heap), &key));
            assert!(!eq_str(&heap, root.for_store(&heap), &format!("{key}!")));
            assert!(!eq_str(&heap, root.for_store(&heap), "hello�λ"));
            root.read(&heap, |body| assert_eq!(body.is_cons(), !flattened));
        }
    }

    #[test]
    fn flatten_realises_cons_into_flat() {
        let mut heap = GcHeap::new().expect("heap");
        let mut roots = empty_roots;
        let scope = otter_gc::HandleScope::new(heap.handle_stack());
        let left = scope.local(
            alloc_flat_string_body_with_roots(&mut heap, &[b'a' as u16, b'b' as u16], &mut roots)
                .expect("left"),
            &heap,
        );
        let right = alloc_flat_string_body_with_roots(&mut heap, &[b'c' as u16], &mut roots)
            .expect("right");
        let left = left.for_store(&heap);
        let cons = concat_string_bodies(&mut heap, left, right, otter_gc::SitePlacement::Young(0))
            .expect("cons");
        let flat = flatten_string_body(&mut heap, cons).expect("flat");
        heap.read_resident(flat, |b| {
            assert!(matches!(JsStringBody::repr(b), JsStringBodyRepr::SeqFlat));
            assert_eq!(b.len(), 3);
        });
    }

    #[test]
    fn key_comparison_handles_split_surrogates_and_non_ascii_byte_collisions() {
        let mut heap = GcHeap::new().unwrap();
        let collision =
            alloc_latin1_string_body_with_roots(&mut heap, "é".as_bytes(), &mut empty_roots)
                .unwrap();
        assert!(!eq_str(&heap, collision, "é"));
        assert!(eq_str(&heap, collision, "Ã©"));
        let scope = otter_gc::HandleScope::new(heap.handle_stack());
        let left =
            alloc_flat_string_body_with_roots(&mut heap, &[0xd83d], &mut empty_roots).unwrap();
        let left = scope.local(left, &heap);
        let right =
            alloc_flat_string_body_with_roots(&mut heap, &[0xde80], &mut empty_roots).unwrap();
        let right = scope.local(right, &heap);
        let rope = alloc_pair_body(
            &mut heap,
            JsStringBody::pair(STRING_REPR_CONS, 2, 1),
            left,
            PairSecond::Handle(right),
            otter_gc::SitePlacement::Young(0),
        )
        .unwrap();
        assert!(eq_str(&heap, rope, "🚀"));
        assert!(!eq_str(&heap, rope, "🚁"));
        assert!(!eq_str(&heap, rope, "🚀🚀"));
    }

    #[test]
    fn equals_string_bodies_short_circuits() {
        let mut heap = GcHeap::new().expect("heap");
        let mut roots = empty_roots;
        let scope = otter_gc::HandleScope::new(heap.handle_stack());
        let a = scope.local(
            alloc_flat_string_body_with_roots(&mut heap, &[1, 2, 3], &mut roots).expect("a"),
            &heap,
        );
        let b = scope.local(
            alloc_flat_string_body_with_roots(&mut heap, &[1, 2, 3], &mut roots).expect("b"),
            &heap,
        );
        let c = alloc_flat_string_body_with_roots(&mut heap, &[1, 2, 4], &mut roots).expect("c");
        assert!(equals_string_bodies(
            &heap,
            a.for_store(&heap),
            a.for_store(&heap)
        ));
        assert!(equals_string_bodies(
            &heap,
            a.for_store(&heap),
            b.for_store(&heap)
        ));
        assert!(!equals_string_bodies(&heap, a.for_store(&heap), c));
    }
}
