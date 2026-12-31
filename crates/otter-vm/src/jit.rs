//! Dependency-inverted native-tier hook surface.
//!
//! This module defines the safe VM-side contract used by an external JIT crate.
//! `otter-vm` owns bytecode metadata, call-frame layout, property-IC site ids,
//! and GC rooting rules; `otter-jit` owns executable memory and machine-code
//! emission. The VM therefore exposes owned compile-input DTOs and accepts a
//! trait object installed by the runtime layer, avoiding any dependency from
//! `otter-vm` back to `otter-jit`.
//!
//! # Contents
//! - [`JitCompileSnapshot`], [`JitClosureCallLayout`], and
//!   [`JitInstructionMetadata`] — immutable CodeBlock plus per-tier
//!   feedback/layout metadata.
//! - [`JitCompilerHook`] — runtime-installed compile hook implemented outside
//!   `otter-vm`.
//! - [`JitFunctionCode`] and [`JitCompileStatus`] — type-erased compiled-code
//!   result handles and validity dependencies that keep executable memory
//!   ownership outside this crate.
//! - [`JitDirectCallPlan`], [`JitDirectCallee`], guarded static-native call
//!   plans, and the isolate-local direct-call cache record used to reuse an
//!   already-validated native entry.
//! - [`JitMethodTarget`] owns each guarded method's one prepared body and
//!   independent call-linkage and Template field-proof capabilities.
//! - [`JitCodeGenerationSnapshot`] — explicit cold introspection over live
//!   generations and retained entry-cell tombstones.
//! - Collector-owned receiver-allocation windows and immutable constructor
//!   allocation plans used by generated fixed, spread, and superclass linkage.
//! - Shape-owned field-value bounds with defining-cell authority and rooted
//!   ordinary target identities.
//! - [`VmRuntimeActivation`] owns the dynamic VM bridge, including the single
//!   post-entry feedback/result transaction after generated execution.
//!
//! # Invariants
//! - DTOs are owned and borrow-free. JIT compilation must not hold references
//!   into `ExecutionContext`, `CodeBlock`, or interpreter frames.
//! - A `JitCompileSnapshot` is stable across moving collection: it contains no
//!   untraced moving `Value` or GC handle. Heap identities are compressed
//!   offsets rooted elsewhere, permanent cells, or address-stable traced
//!   cells; process-local addresses name only allocations with isolate-long
//!   lifetime.
//! - Frozen instruction feedback is distinct from live Template observation
//!   cells. Native relocations name those cells in the retained CodeBlock.
//! - No unsafe is required here. Native entry pointers, executable mappings, and
//!   call ABI details remain encapsulated by the JIT implementation crate.
//! - Baseline code uses the interpreter frame register array as its precise root
//!   provider. Values may be cached in machine registers only between
//!   safepoints; allocation and call slow paths must reload from frame slots.
//! - A prepared string literal exposes only its address-stable traced `Value`
//!   cell. Generated code never bakes the moving string handle; collection
//!   rewrites the cell in place and the cell outlives isolate code objects.
//! - Optimized entries use the same runtime activation and published native
//!   frame as baseline entries. Before bailing they reconstruct every
//!   interpreter register in the rooted frame window and publish the exact
//!   logical resume PC.
//! - A cached direct-call plan is reusable only at the registry invalidation
//!   epoch at which it was selected. Dynamic callable state is never cached.
//! - Method targets retain source-site/receiver identity. Template and Graph
//!   inspect one body owner; no tier-specific map copies that prepared tree.
//! - Generated receiver allocation may mutate only the published nursery
//!   window and its accounting words; every miss returns to the rooted VM
//!   allocator before any constructor effect begins.
//! - Parameter widening describes numeric values, independently of Int32 or
//!   Double encoding. It grants no physical field-word proof.
//! - A compiled result crosses back as one `NativeResultPair`; only the VM may
//!   root and collector-rewrite a validated Return/Throw payload while cold
//!   feedback reconciliation runs.
//!
//! # See also
//! - [`crate::execution_context`] for snapshot creation from frozen bytecode.
//! - [`crate::Frame`] for the traced register array the baseline tier reuses.
//! - `JIT_DESIGN.md` §3.2, §3.5, and §4 for backend, GC, and phasing.

use std::sync::Arc;

use otter_bytecode::{Op, Operand};
use serde::Serialize;

pub use crate::property_cache::jit::JitPropertyActionCache;
pub use crate::property_cache::{PropertyLoadAction, PropertyStoreAction, slot_word};

pub use crate::property_ic::{
    EMPTY_SHAPE as PROPERTY_IC_EMPTY_SHAPE, IcHandlerKind as PropertyIcHandlerKind,
    PropertyIcLayout, PropertySite, PropertyStorageProjection,
};

pub use crate::isolate_names::IndexAtomCacheLayout;

/// Native layout of every named-property IC slot generated code reads.
pub const PROPERTY_IC_LAYOUT: PropertyIcLayout = crate::property_ic::PropertyIcSlot::LAYOUT;

/// Exact named-site atom and current Graph shared-feedback eligibility.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JitPropertyAccess {
    /// Isolate-global atom captured from this immutable source name.
    pub atom: u32,
    /// The site currently has terminal megamorphic property feedback.
    pub shared: bool,
    /// Bank of the live own-field cache pair at compile time. Template may
    /// emit just this bank's address calculation, guarded by the live word.
    pub inline_field: Option<JitInlineFieldBank>,
    /// Address of the site's native IC slot
    /// ([`crate::property_ic::PropertyIcSlot`]); zero when the site owns none.
    /// The slot lives in the CodeBlock the generated code retains.
    pub ic_slot: u64,
}

/// The backing cell of a Template own-property displacement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JitInlineFieldBank {
    /// Nonnegative byte displacement from the ordinary object.
    Object,
    /// Complemented byte displacement from the current overflow slab.
    Slab,
}

mod literal_allocations;
pub use literal_allocations::{
    JIT_CELL_SIZE, JIT_GC_BLACK_COLOR, JIT_HEADER_FLAGS_BYTE, JIT_HEADER_SITE_BYTES,
    JIT_HEADER_SIZE_BYTE, JIT_SITE_CREATED_OFFSET, JIT_SITE_DECIDED_BIT, JIT_SITE_DECISION_OFFSET,
    JIT_SITE_ID_OFFSET, JIT_SITE_TENURE, JitAllocationSite, JitArrayLiteralAllocationPlan,
    JitBoilerplateArrayAllocationPlan, JitDenseArrayAllocationPlan, JitEmptyArrayAllocationPlan,
    JitEmptyObjectAllocationPlan, JitLiteralAllocationPlans, JitObjectLiteralAllocationPlan,
    JitRegExpLiteralPlan, JitSiteMode, ordinary_object_header_word,
};

mod string_layout;
pub use string_layout::JitStringLayout;

mod intrinsic_calls;
pub(crate) use intrinsic_calls::MethodHome;
pub use intrinsic_calls::{IntrinsicCallKind, JitIntrinsicCallProof, JitNativeCall};

mod native_callable;
pub use native_callable::{JitArrayInstanceof, JitNativeCallLayout};

mod field_types;
pub use field_types::{JitFieldType, JitFieldTypeGuard};

/// Opaque collector-owned nursery window carried by the compiled-entry ABI.
pub type JitMachineAllocationWindow = otter_gc::MachineAllocationWindow;
/// Largest context (slots plus extension word) generated code carves inline;
/// a bigger scope takes the allocating runtime entry.
pub const JIT_INLINE_CONTEXT_MAX_WORDS: usize = 32;
/// GC header word of a young context cell with a zero size; generated code
/// ORs the cell size in at [`JIT_GC_HEADER_SIZE_BYTES_OFFSET`].
pub const JIT_YOUNG_CONTEXT_HEADER_WORD: u64 = crate::context::CONTEXT_BODY_TYPE_TAG as u64
    | ((JIT_GC_YOUNG_FLAG as u64) << (8 * otter_gc::header::HEADER_FLAGS_BYTE_OFFSET));
/// Bit of a context's `u16` scope index marking an eval-extension word.
pub const JIT_CONTEXT_HAS_EXTENSION_BIT: u32 =
    crate::context::CONTEXT_HAS_EXTENSION.trailing_zeros();

// The plan's body word packs the function id, the scope index word and the
// slot count in payload order, directly before the parent word.
const _: () = {
    assert!(crate::context::CONTEXT_BODY_SCOPE_FUNCTION_ID_OFFSET == 0);
    assert!(crate::context::CONTEXT_BODY_SCOPE_INDEX_OFFSET == 4);
    assert!(crate::context::CONTEXT_BODY_SLOT_COUNT_OFFSET == 6);
    assert!(crate::context::CONTEXT_BODY_PARENT_OFFSET == 8);
};

/// Everything generated code needs to carve one `CreateContext` from the
/// linear allocation buffer: the cell size, its complete GC header word, the
/// fixed body word before the parent, and every trailing word's initial
/// value (each slot's `hole` or `undefined`, then the eval-extension word
/// when the scope has one).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JitContextAllocationPlan {
    /// Cell bytes, header included.
    pub cell_bytes: u32,
    /// GC header word: context tag, young flag, cell size.
    pub header_word: u64,
    /// Scope function id, scope index word and slot count, as one word.
    pub body_word: u64,
    /// One TDZ bit per inline slot. The optional extension is always clear.
    pub initial_holes: u32,
    /// Own DerivedThis slot, if this scope binds a derived constructor's this.
    /// Generated clients publish the resulting cell on the matching physical
    /// frame; the value of the slot is never copied into this plan.
    pub derived_this_slot: Option<u16>,
}

const _: () = assert!(JIT_INLINE_CONTEXT_MAX_WORDS <= u32::BITS as usize);

impl JitContextAllocationPlan {
    /// Emit slot values in physical order, including the eval extension.
    /// The encoded count excludes the extension, whose flag shares the
    /// preceding word with the scope index.
    pub fn initial_words(&self) -> impl ExactSizeIterator<Item = u64> {
        let slots = (self.body_word >> 48) as usize;
        let has_extension =
            (self.body_word >> 32) as u16 & crate::context::CONTEXT_HAS_EXTENSION != 0;
        let mut holes = self.initial_holes;
        (0..slots + usize::from(has_extension)).map(move |_| {
            let hole = holes & 1 != 0;
            holes >>= 1;
            if hole {
                crate::Value::hole().to_bits()
            } else {
                crate::Value::undefined().to_bits()
            }
        })
    }
}

/// The inline allocation plan for a context of `code_block`'s scope
/// `scope`, or `None` when the scope is unknown or too large to carve inline.
#[must_use]
pub fn context_allocation_plan(
    code_block: &crate::executable::CodeBlock,
    scope: u32,
) -> Option<JitContextAllocationPlan> {
    let descriptor = code_block.scopes.get(scope as usize)?;
    let scope_index = u16::try_from(scope).ok()?;
    if scope_index & crate::context::CONTEXT_HAS_EXTENSION != 0 {
        return None;
    }
    let slot_count = u16::try_from(descriptor.slots.len()).ok()?;
    let has_extension = descriptor.flags.has_extension;
    let words = usize::from(slot_count) + usize::from(has_extension);
    if words > JIT_INLINE_CONTEXT_MAX_WORDS {
        return None;
    }
    let cell_bytes = u32::try_from(
        otter_gc::header::HEADER_SIZE
            + std::mem::size_of::<crate::context::ContextBody>()
            + words * std::mem::size_of::<crate::Value>(),
    )
    .ok()?;
    let scope_index_word = if has_extension {
        scope_index | crate::context::CONTEXT_HAS_EXTENSION
    } else {
        scope_index
    };
    Some(JitContextAllocationPlan {
        cell_bytes,
        header_word: JIT_YOUNG_CONTEXT_HEADER_WORD
            | (u64::from(cell_bytes) << (8 * otter_gc::header::HEADER_SIZE_BYTES_OFFSET)),
        body_word: u64::from(code_block.id)
            | (u64::from(scope_index_word) << 32)
            | (u64::from(slot_count) << 48),
        initial_holes: descriptor.initial_holes(),
        derived_this_slot: descriptor.derived_this_slot(),
    })
}

/// GC header word of a young closure cell with a zero size; generated code
/// ORs the cell size in at [`JIT_GC_HEADER_SIZE_BYTES_OFFSET`].
pub const JIT_YOUNG_CLOSURE_HEADER_WORD: u64 = crate::closure::JS_CLOSURE_BODY_TYPE_TAG as u64
    | ((JIT_GC_YOUNG_FLAG as u64) << (8 * otter_gc::header::HEADER_FLAGS_BYTE_OFFSET));
/// Bytes of a closure cell without bound words.
pub const JIT_CLOSURE_CELL_BYTES: u32 =
    (otter_gc::header::HEADER_SIZE + std::mem::size_of::<crate::closure::JsClosureBody>()) as u32;

/// First body word of a fresh closure: its map word, then a null rare handle.
pub const JIT_CLOSURE_MAP_RARE_WORD: u64 =
    otter_gc::cell_map::CellMap::of_type(crate::closure::JS_CLOSURE_BODY_TYPE_TAG).word() as u64;

// A carve writes the map word and the null rare handle as one word, then the
// call header as one word (function id, then flags). No instance observation
// occupies the fixed closure cell.
const _: () = {
    assert!(crate::closure::CLOSURE_BODY_RARE_OFFSET == 4);
    assert!(crate::closure::CLOSURE_CALL_HEADER_FUNCTION_ID_OFFSET == 0);
    assert!(crate::closure::CLOSURE_CALL_HEADER_FLAGS_OFFSET == 4);
};

/// Inline nesting of one optimizing compilation: any body below this depth,
/// and a small one down to [`JIT_SMALL_INLINE_DEPTH`].
pub const JIT_INLINE_DEPTH: u8 = 5;
/// The deepest nesting a small body is inlined at.
pub const JIT_SMALL_INLINE_DEPTH: u8 = 8;
/// How many times one function may run on an inline path, the compiled
/// function included: a recursion unrolls this far.
pub const JIT_INLINE_RECURSION: usize = 4;
/// The longest body inlined at one call, in bytecode instructions.
pub const JIT_MAX_INLINED_INSTRUCTIONS: u32 = 160;
/// The longest small body in bytecode instructions: a body of a few
/// instructions, which costs less inlined than its call does.
pub const JIT_SMALL_INLINE_INSTRUCTIONS: u32 = 10;
/// Cumulative charge for non-small inline bodies. A repeatedly observed target
/// can charge half its instructions here while paying its full absolute cost.
pub const JIT_MAX_INLINED_INSTRUCTIONS_CUMULATIVE: u32 = 320;
/// The most bytecode instructions one compilation inlines from any bodies.
pub const JIT_MAX_INLINED_INSTRUCTIONS_ABSOLUTE: u32 = 1600;
/// The most calls per entry a body that is not small and runs at most once
/// per run of the compiled function may make itself and still be built in
/// place: one that makes more is a driver whose own compilation spends its
/// budget on those calls, while building it in place saves a single call and
/// hands its calls the caller's remaining budget.
pub const JIT_MAX_INLINED_CALLEE_INVOKES: f32 = 5.0;
/// The fewest calls per run of the compiled function at which a call site is
/// inlined: a site reached more rarely is left a call.
pub const JIT_MIN_INLINING_FREQUENCY: f32 = 0.10;

/// Bytes of the BigInt cell generated code carves: header, body and one
/// digit, rounded to the cell size.
pub const JIT_BIGINT64_CELL_BYTES: u32 = ((otter_gc::header::HEADER_SIZE
    + std::mem::size_of::<crate::bigint::BigIntBody>()
    + std::mem::size_of::<u64>())
.next_multiple_of(otter_gc::page::CELL_SIZE)) as u32;
/// GC header word of a young [`JIT_BIGINT64_CELL_BYTES`] BigInt cell.
pub const JIT_YOUNG_BIGINT64_HEADER_WORD: u64 = crate::bigint::BIG_INT_BODY_TYPE_TAG as u64
    | ((JIT_GC_YOUNG_FLAG as u64) << (8 * otter_gc::header::HEADER_FLAGS_BYTE_OFFSET))
    | ((JIT_BIGINT64_CELL_BYTES as u64) << (8 * otter_gc::header::HEADER_SIZE_BYTES_OFFSET));
/// Cell byte of a BigInt's shape word: the digit count in the low half and
/// the sign byte at bit 32.
pub const JIT_BIGINT_SHAPE_BYTE: u32 =
    (otter_gc::header::HEADER_SIZE + crate::bigint::gc_body::BIG_INT_LEN_OFFSET) as u32;
/// Cell byte of a BigInt's sign byte.
pub const JIT_BIGINT_NEGATIVE_BYTE: u32 =
    (otter_gc::header::HEADER_SIZE + crate::bigint::gc_body::BIG_INT_NEGATIVE_OFFSET) as u32;
/// Cell byte of every value cell's map word (see `otter_gc::cell_map`).
pub const JIT_MAP_WORD_BYTE: u32 = otter_gc::cell_map::MAP_WORD_OFFSET as u32;
/// First body word of a carved BigInt: its map word, then zero.
pub const JIT_BIGINT_MAP_WORD: u64 =
    otter_gc::cell_map::CellMap::of_type(crate::bigint::BIG_INT_BODY_TYPE_TAG).word() as u64;
/// Cell byte of a BigInt's least significant digit.
pub const JIT_BIGINT_DIGIT_BYTE: u32 =
    (otter_gc::header::HEADER_SIZE + std::mem::size_of::<crate::bigint::BigIntBody>()) as u32;

const _: () = {
    assert!(crate::bigint::gc_body::BIG_INT_LEN_OFFSET == 8);
    assert!(crate::bigint::gc_body::BIG_INT_NEGATIVE_OFFSET == 12);
    assert!(std::mem::size_of::<crate::bigint::BigIntBody>() == 16);
    // The carve's digit is the cell's last word.
    assert!(JIT_BIGINT_DIGIT_BYTE + 8 == JIT_BIGINT64_CELL_BYTES);
};

/// Everything generated code needs to carve the closure one `MakeClosure`
/// or `MakeFunction` site creates from the linear allocation buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JitClosureAllocationPlan {
    template: crate::closure::ClosureTemplate,
    /// Permanent traced source-context word. Zero needs no birth proof;
    /// an identity mismatch uses the ordinary pre-effect allocation miss.
    pub context_cell: u64,
}

impl JitClosureAllocationPlan {
    pub(crate) fn new(
        template: crate::closure::ClosureTemplate,
        context_cell: u64,
    ) -> Option<Self> {
        template.ordinary().then_some(Self {
            template,
            context_cell,
        })
    }

    /// The linked identity associated with the source-context guard.
    #[must_use]
    pub fn function_id(self) -> u32 {
        self.template.function_id()
    }

    /// Complete fixed call word, before the optional lexical target.
    #[must_use]
    pub fn call_word(self) -> u64 {
        self.template.call_word()
    }

    /// The first trailing word is present even when the receiver is undefined.
    #[must_use]
    pub fn binds_this(self) -> bool {
        self.template.binds_this()
    }

    /// Create an ordinary literal with synthetic source metadata for encoder tests.
    #[doc(hidden)]
    pub fn ordinary_for_test(function_id: u32, arrow: bool, context_cell: u64) -> Self {
        Self {
            template: crate::closure::ClosureTemplate::ordinary_for_test(function_id, arrow),
            context_cell,
        }
    }

    /// Call-word bit of a bound `new.target`.
    #[must_use]
    pub const fn bound_new_target_word() -> u64 {
        (crate::closure::CLOSURE_CALL_FLAG_BOUND_NEW_TARGET as u64) << 32
    }
}

/// Byte offset of the linear allocation buffer's `top` address, derived on
/// the VM side so the backend does not depend directly on the collector.
pub const JIT_LAB_TOP_OFFSET: u32 = otter_gc::LAB_TOP_OFFSET;
/// Byte offset of the linear allocation buffer's `limit` address.
pub const JIT_LAB_LIMIT_OFFSET: u32 = otter_gc::LAB_LIMIT_OFFSET;
/// Mark-color word carried by a generated allocation window.
pub const JIT_LAB_BIRTH_MASK_OFFSET: u32 = otter_gc::LAB_BIRTH_MASK_OFFSET;
/// Header flag installed on a generated young object.
pub const JIT_GC_YOUNG_FLAG: u8 = otter_gc::header::GENERATION_YOUNG_FLAG;
/// Byte offset of the `u32` cell size inside a GC header.
pub const JIT_GC_HEADER_SIZE_BYTES_OFFSET: u32 = otter_gc::header::HEADER_SIZE_BYTES_OFFSET as u32;

use crate::{
    CodeBlock, CodeBlockInstruction,
    feedback::ArithFeedback,
    native_abi::{
        CodeDependency, CodeLifetimeState, NativeFrameKind, NativeResultStatus, SafepointId,
        SafepointRecord,
    },
};

/// Owned compile request for one bytecode function.
#[derive(Debug, Clone)]
pub struct JitCompileRequest {
    /// Shared monotonic stop token. The isolate retains source and GC owners
    /// until the compiler acknowledges this request's completion.
    pub cancellation: crate::JitCompileCancellation,
    /// Code and feedback snapshot to compile.
    pub snapshot: JitCompileSnapshot,
    /// Default-off diagnostics requested by the owning isolate.
    pub debug: crate::jit_debug::JitDebugRequest,
    /// Owned source identity present only when artifact capture is requested.
    ///
    /// Keeping this optional avoids cloning names and module URLs on the
    /// ordinary default-off compilation path.
    pub artifact_identity: Option<crate::jit_artifact::JitArtifactIdentity>,
    /// Loop-header logical PC that triggered an OSR compile. `None` means
    /// normal function-entry compilation. Template compilation uses this for
    /// target diagnostics only: one returned whole-function body owns the
    /// trampolines for every eligible loop header.
    pub osr_pc: Option<u32>,
    /// Unique isolate-assigned identity for the produced code object. The
    /// emitter stamps it into the code metadata and every published frame, so
    /// the isolate code registry can resolve safepoints for any installed
    /// object — including a nested callee's — from `(id, safepoint_id)`.
    pub code_object_id: u64,
}

/// Typed closure-call layout shared by VM snapshotting and native backends.
///
/// Every byte offset is measured from the decompressed closure's
/// [`otter_gc::GcHeader`], not from [`crate::closure::JsClosureBody`]'s payload.
/// The flag masks travel with the offsets so a backend never duplicates Rust
/// enum/container layout or independently guesses closure-call semantics.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JitClosureCallLayout {
    /// Byte offset of [`crate::closure::ClosureCallHeader::function_id`].
    pub function_id_byte: u32,
    /// Byte offset of [`crate::closure::ClosureCallHeader::flags`].
    pub flags_byte: u32,
    /// Byte offset of the 8-byte [`crate::closure::ClosureCallHeader::context`]
    /// word: a context value (full heap address) or `undefined`.
    pub context_byte: u32,
    /// Byte offset of the trailing bound `this` word, valid only while
    /// [`Self::bound_this_flag`] is set.
    pub bound_this_byte: u32,
    /// Byte offset of the trailing bound `new.target` word, valid only while
    /// [`Self::bound_new_target_flag`] is set.
    pub bound_new_target_byte: u32,
    /// Presence bit for canonical `bound_this`.
    pub bound_this_flag: u32,
    /// Presence bit for canonical `bound_new_target`.
    pub bound_new_target_flag: u32,
    /// Flags requiring the call-setup runtime stub before compiled entry.
    pub runtime_setup_flags: u32,
    /// Byte offset of the closure's 4-byte handle to its rare record
    /// ([`crate::closure_construct::ClosureRareBody`]); zero means none.
    pub rare_byte: u32,
    /// Byte offset of the own-property bag handle, from the decompressed
    /// rare-record pointer.
    pub own_props_byte: u32,
    /// Byte offset of the function's `prototype` slot value (the hole until
    /// the default object is allocated), from the rare record.
    pub prototype_byte: u32,
    /// Traced compressed family-list head, from the decompressed rare record.
    pub constructor_layouts_byte: u32,
    /// Byte flag, from the rare record: nonzero exactly while the
    /// `prototype` slot holds an ordinary object.
    pub prototype_ordinary_byte: u32,
    /// Byte flag, from the rare record, generated `instanceof` sets when it
    /// caches the closure in a site's cell.
    pub instanceof_cached_byte: u32,
    /// Map word (with the rare handle in the same word) from the cell start.
    pub map_byte: u32,
}

/// Byte offset of the cached target in a generated `instanceof` site's cell.
pub const JIT_INSTANCEOF_CELL_TARGET_OFFSET: u32 = 0;
/// Byte offset of the cached prototype in a generated `instanceof` site's cell.
pub const JIT_INSTANCEOF_CELL_PROTOTYPE_OFFSET: u32 = 8;
/// Offset of the cached ordinary receiver's shape, or zero when absent.
pub const JIT_INSTANCEOF_CELL_RECEIVER_SHAPE_OFFSET: u32 = 16;

/// Machine-readable class-constructor wrapper layout.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JitClassConstructorLayout {
    /// GC body tag proving the wrapper family.
    pub type_tag: u8,
    /// Byte offset from the wrapper body to its traced exact-family head.
    pub constructor_layouts_byte: u32,
    /// Header-inclusive byte offset of the wrapper's constructor body value.
    pub ctor_byte: u32,
    /// Header-inclusive byte offset of the compressed statics object, where
    /// a named lookup on the class starts.
    pub statics_byte: u32,
}

/// One VM-owned layout of the traced constructor family cell. Every offset
/// includes the GC header and is consumed only after a live owner-head load.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JitConstructorLayout {
    /// Header-inclusive byte offset of the exact family's monotonic identity.
    pub family_id_byte: u32,
    /// Header-inclusive byte offset of the traced receiver root shape.
    pub root_byte: u32,
}

/// Address-stable validity word for a complete ordinary prototype chain.
/// The VM retains its owner until the compiled generation retires.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct JitPrototypeValidity {
    /// Process-local address of an atomic `u32`: one is valid, zero invalid.
    pub address: usize,
    /// Instance-root shape identity, used only for address-free artifacts.
    pub identity: u64,
}

/// The cells generated code tests to open and close fast Array iterator
/// records (see `crate::iterator_record`) in place of the realm's proofs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JitArrayIteration {
    /// Valid while `%Array.prototype%[@@iterator]` is the built-in `values`.
    pub iterable: JitPrototypeValidity,
    /// Valid while `%ArrayIteratorPrototype%`'s chain answers as proven.
    pub iterator: JitPrototypeValidity,
    /// Whether that chain proves `return` absent or built-in, so a close of a
    /// live record runs nothing.
    pub close: bool,
    /// Realm whose proofs these are; generated code runs them only while it
    /// is the active realm.
    pub realm: u32,
    /// Array cell `GcHeader::type_tag`.
    pub array_type_tag: u8,
    /// The canonical whole-lookup proof over the aligned rare/expando pair.
    /// Both handles must be null before opening an inherited iterator record.
    pub receiver_guard: JitBodyGuard,
}

/// One GC-movement-stable receiver allocation program.
///
/// The program reads the live class or guarded closure prototype, proves its
/// required ordinary shape chain, and initializes an in-body shaped object. Any mismatch
/// is pre-effect and returns to rooted receiver preparation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JitReceiverAllocationPlan {
    /// Expected underlying function of the live `new.target` class or closure.
    pub new_target_function_id: u32,
    /// Actual new.target family belongs to a class wrapper, not a closure.
    pub new_target_is_class: bool,
    /// Nonzero monotonic identity of the exact actual constructor family.
    /// This scalar never retains a callable or a receiver by itself.
    pub family_id: u64,
    /// Compressed handle of that family's cell. Generated code compares the
    /// owner's family head with it directly: the compiled code roots the
    /// cell, and old-space cells never move, so while the code lives the
    /// handle names this family and no other.
    pub family_cell: u32,
    /// Initial receiver hidden class naming its initial fields; generated
    /// code proves the prototype it fixes is the live prototype. `0` for a
    /// receiver with no initial fields: it uses the exact `prototype_root`.
    pub receiver_shape: u32,
    /// Number of already-visible undefined slots described by that shape.
    pub initial_field_count: u8,
    /// In-object slots of the allocated receiver: room for its initial
    /// fields and every field its constructor is known to add.
    pub inline_capacity: u8,
    /// Optional chain validity used by preinitialized own-field proofs.
    pub prototype_validity: Option<JitPrototypeValidity>,
    /// Nonzero exact capacity root; its live prototype is checked before allocation.
    pub prototype_root: u32,
}

impl JitReceiverAllocationPlan {
    /// Ordinary-object GC header: type tag, young flag and cell size only.
    /// Immutable shape state owns extensibility/lookup facts, and the shape
    /// fixes inline capacity; neither is duplicated in the cell header.
    #[must_use]
    pub fn cell_header_word(&self, cell_bytes: u32) -> u64 {
        literal_allocations::ordinary_object_header_word(cell_bytes)
    }
}

/// Where generated code reads `typeof` from a cell's GC type tag. A tag
/// listed as `slow_*` needs the heap-aware leaf (a callable plain object, a
/// native function that may be `[[IsHTMLDDA]]`, a proxy, an internal body);
/// every other cell tag not listed is `"object"`.
#[derive(Debug, Clone, Copy)]
pub struct JitTypeOfTags {
    /// `"string"` cells.
    pub string: u8,
    /// `"symbol"` cells.
    pub symbol: u8,
    /// `"bigint"` cells.
    pub bigint: u8,
    /// Always-callable cells: closures, bound functions, class constructors.
    pub functions: [u8; 3],
    /// Plain objects: `"object"` unless their sidecar carries a native call.
    pub plain_object: u8,
    /// Cells the leaf decides.
    pub slow: [u8; 4],
}

/// The GC type tags behind `typeof`, for inline type tests.
pub const JIT_TYPEOF_TAGS: JitTypeOfTags = JitTypeOfTags {
    string: crate::string::JS_STRING_BODY_TYPE_TAG,
    symbol: crate::symbol::SYMBOL_BODY_TYPE_TAG,
    bigint: crate::bigint::BIG_INT_BODY_TYPE_TAG,
    functions: [
        crate::closure::JS_CLOSURE_BODY_TYPE_TAG,
        crate::bound_function::BOUND_FUNCTION_BODY_TYPE_TAG,
        crate::class_constructor::CLASS_CONSTRUCTOR_BODY_TYPE_TAG,
    ],
    plain_object: crate::object::OBJECT_BODY_TYPE_TAG,
    slow: [
        crate::native_function::NATIVE_FUNCTION_BODY_TYPE_TAG,
        crate::proxy::PROXY_BODY_TYPE_TAG,
        crate::context::CONTEXT_BODY_TYPE_TAG,
        crate::eval_env::EVAL_EXTENSION_BODY_TYPE_TAG,
    ],
};

const _: [(); 60] = [(); std::mem::size_of::<JitClosureCallLayout>()];
const _: [(); 4] = [(); std::mem::align_of::<JitClosureCallLayout>()];
const _: [(); 0] = [(); std::mem::offset_of!(JitClosureCallLayout, function_id_byte)];
const _: [(); 4] = [(); std::mem::offset_of!(JitClosureCallLayout, flags_byte)];
const _: [(); 8] = [(); std::mem::offset_of!(JitClosureCallLayout, context_byte)];
const _: [(); 12] = [(); std::mem::offset_of!(JitClosureCallLayout, bound_this_byte)];
const _: [(); 16] = [(); std::mem::offset_of!(JitClosureCallLayout, bound_new_target_byte)];
const _: [(); 20] = [(); std::mem::offset_of!(JitClosureCallLayout, bound_this_flag)];
const _: [(); 24] = [(); std::mem::offset_of!(JitClosureCallLayout, bound_new_target_flag)];
const _: [(); 28] = [(); std::mem::offset_of!(JitClosureCallLayout, runtime_setup_flags)];
const _: [(); 32] = [(); std::mem::offset_of!(JitClosureCallLayout, rare_byte)];
const _: [(); 36] = [(); std::mem::offset_of!(JitClosureCallLayout, own_props_byte)];
const _: [(); 40] = [(); std::mem::offset_of!(JitClosureCallLayout, prototype_byte)];
const _: [(); 44] = [(); std::mem::offset_of!(JitClosureCallLayout, constructor_layouts_byte)];
const _: [(); 48] = [(); std::mem::offset_of!(JitClosureCallLayout, prototype_ordinary_byte)];
const _: [(); 52] = [(); std::mem::offset_of!(JitClosureCallLayout, instanceof_cached_byte)];
const _: [(); 56] = [(); std::mem::offset_of!(JitClosureCallLayout, map_byte)];

/// Machine-readable [`crate::context::ContextBody`] layout.
///
/// Every byte offset is measured from the cell's [`otter_gc::GcHeader`] — a
/// heap `Value` is the header's full address, so `parent` and a closure's
/// context word are each one 8-byte load away from the next hop.
/// Slot `i` of a context is at `slots_byte + 8 * i`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JitContextLayout {
    /// GC body tag of a context cell.
    pub type_tag: u8,
    /// Byte offset of the `u32` descriptor-owning function id.
    pub scope_function_id_byte: u32,
    /// Byte offset of the `u16` scope index.
    pub scope_index_byte: u32,
    /// Byte offset of the `u16` slot count.
    pub slot_count_byte: u32,
    /// Byte offset of the 8-byte parent word (context value or `undefined`).
    pub parent_byte: u32,
    /// Byte offset of the 8-byte watch word: zero, or the address of the
    /// context's [`crate::code_dependencies::ContextWatch`].
    pub watch_byte: u32,
    /// Byte offset of slot 0.
    pub slots_byte: u32,
}

impl JitContextLayout {
    /// The layout of the current [`crate::context::ContextBody`].
    #[must_use]
    pub const fn current() -> Self {
        let header = otter_gc::header::HEADER_SIZE as u32;
        Self {
            type_tag: crate::context::CONTEXT_BODY_TYPE_TAG,
            scope_function_id_byte: header
                + crate::context::CONTEXT_BODY_SCOPE_FUNCTION_ID_OFFSET as u32,
            scope_index_byte: header + crate::context::CONTEXT_BODY_SCOPE_INDEX_OFFSET as u32,
            slot_count_byte: header + crate::context::CONTEXT_BODY_SLOT_COUNT_OFFSET as u32,
            parent_byte: header + crate::context::CONTEXT_BODY_PARENT_OFFSET as u32,
            watch_byte: header + crate::context::CONTEXT_BODY_WATCH_OFFSET as u32,
            slots_byte: header + crate::context::CONTEXT_BODY_SLOTS_OFFSET as u32,
        }
    }
}

/// A context slot an inlined body reads, fixed while the slot's watch holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JitContextConstant {
    /// Parent hops from the closure's context to the slot's context.
    pub depth: u16,
    /// Slot index.
    pub slot: u16,
    /// Identity of the watch of the context holding the slot.
    pub watch: u32,
    /// The slot's value.
    pub value: JitConstantValue,
}

/// A value generated code may use in place of reading it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JitConstantValue {
    /// An int32 number.
    Int32(i32),
    /// The boxed bits of a value that is not a cell: a double, a boolean,
    /// `null`, `undefined` or a closure-less function id.
    Bits(u64),
    /// A cell, read from a code-retained identity cell the collector
    /// rewrites.
    Cell {
        /// Address of the identity cell.
        cell: u64,
        /// The value is an ECMAScript Object, so sloppy receiver binding
        /// preserves it. Heap-backed primitives do not carry this proof.
        object: bool,
        /// Compressed shape handle of an ordinary object whose shape was
        /// stable at the bake, or zero.
        shape: u32,
        /// The function id of a closure value: the slot's dependency keeps
        /// that closure its value, so generated code may call it directly.
        function: Option<u32>,
        /// Address of an identity cell holding the closure's own-property
        /// bag, or zero: a named lookup that starts at that bag reads it
        /// without decoding the closure.
        bag: u64,
    },
}

/// Owned, moving-GC-stable snapshot of one executable function body.
///
/// The DTO may remain live while nested target preparation allocates and moves
/// the heap. It therefore carries only immutable code, scalar layout data,
/// compressed offsets rooted by the VM, and addresses of permanent or traced
/// stable cells. A raw moving `Value` or GC handle must never be added here.
#[derive(Debug, Clone)]
pub struct JitCompileSnapshot {
    /// Exact immutable executable body this feedback overlay decorates.
    ///
    /// Function identity, register-window shape, instruction stream, and
    /// function-mode flags are owned solely by this `CodeBlock`. The JIT must
    /// not keep a second scalar representation of executable state.
    pub code_block: Arc<CodeBlock>,
    /// Whether entry starts with the `this` binding in the derived-constructor
    /// TDZ until `super()` commits `BindThisValue`.
    ///
    /// Every other function receives an initialized `this` value, allowing a
    /// backend to omit the per-`LoadThis` hole guard.
    pub derived_constructor: bool,
    /// GC cage base address (`otter_gc::cage_base()`), baked at compile time.
    /// Stable for the isolate's life, so emitted inline property loads add it
    /// to a compressed `Gc` offset to decompress an object pointer without a
    /// runtime load. `0` when no inline access is baked.
    pub cage_base: usize,
    /// Address of the isolate's back-edge fuel countdown, stable for the
    /// isolate's life: a loop poll decrements it in place instead of reaching
    /// it through the thread record. `0` when not baked.
    pub backedge_fuel_cell: usize,
    /// Stable base of the isolate's Latin-1 string root page (u32 offsets). Zero in snapshots without a live isolate.
    pub unit_string_table: usize,
    /// Address-stable traced values indexed by TypeOfKind. An uninitialized
    /// name is undefined until the interpreter materializes it.
    pub typeof_string_table: usize,
    /// Static heap-layout offsets for inline typed-array element access. Baked
    /// once at compile time from `otter-vm`'s `#[repr(C)]` body layouts so the
    /// emitter stays layout-agnostic.
    pub array_layout: JitArrayLayout,
    /// Static offsets for a generated `.length` read on a typed view.
    pub typed_array_length: JitTypedArrayLengthLayout,
    /// Complete CodeBlock-owned CacheIR programs, copied at the compilation
    /// boundary and keyed by source byte PC. Every installed program must be
    /// representable or the site is absent and uses its committed cold edge.
    /// A `CallMethodValue` site's programs describe its method lookup.
    pub property_programs: rustc_hash::FxHashMap<u32, Vec<JitCacheIrProgram>>,
    /// Exact-shape named store programs keyed by (atom, receiver shape).
    /// The compiled tree shares this directory. Source byte PCs still select
    /// their own atoms and own guard failure state.
    pub(crate) proved_store_programs:
        std::sync::Arc<rustc_hash::FxHashMap<u32, rustc_hash::FxHashMap<u32, JitCacheIrProgram>>>,
    /// The receiver this body's own construct entry allocates for its one
    /// steady base-constructor family: the entry proves the family and fits
    /// the plan's empty root receiver inline, and `this` has that root shape.
    /// Its `receiver_shape` is always `0`.
    pub own_receiver_plan: Option<JitReceiverAllocationPlan>,
    /// Stable layout of this isolate's one shared key/action table.
    /// Generated loads and stores consume independent facts under one key.
    pub property_action_cache: Option<JitPropertyActionCache>,
    /// Every immutable named access, including method lookup, keyed by byte PC.
    /// The atom is available to baseline shared probes; `shared` preserves the
    /// optimizing tier's existing terminal-feedback admission.
    pub property_accesses: rustc_hash::FxHashMap<u32, JitPropertyAccess>,
    /// The IC slot address of every keyed element site, keyed by byte PC:
    /// a megamorphic one keeps its shape cache there.
    pub element_ic_slots: rustc_hash::FxHashMap<u32, u64>,
    /// Direct physical hit proofs for schema-owned binding sites, keyed by
    /// byte-PC. See [`BindingHitProof`].
    pub binding_hit_proofs: rustc_hash::FxHashMap<u32, BindingHitProof>,
    /// Inline `MakeClosure` / `MakeFunction` plans of this function, keyed by
    /// byte-PC. A site without a plan (a generator or async function) takes
    /// the allocating runtime entry.
    pub closure_allocations: rustc_hash::FxHashMap<u32, JitClosureAllocationPlan>,
    /// Empty literal geometry and intrinsic shape prepared for this exact source body.
    pub literal_allocations: JitLiteralAllocationPlans,
    /// Typed reasons observed at each logical PC in earlier optimized
    /// generations. The reason identity remains available to later policy and
    /// lowering instead of collapsing distinct failures into a PC-only bit.
    /// The baked per-instruction feedback of every listed PC is already widened
    /// past the exited speculation
    /// ([`JitInstructionMetadata::note_optimized_exit`]).
    pub optimized_exit_reasons:
        std::collections::BTreeMap<u32, std::collections::BTreeSet<crate::native_abi::ExitReason>>,
    /// Logical PCs at which an earlier optimized generation left to collect
    /// feedback. A site listed here has executed since; if its feedback is
    /// still empty, nothing the site meets is something a speculation could
    /// describe, and leaving again would only repeat the exit.
    pub feedback_exits: std::collections::BTreeSet<u32>,
    /// Widest value each parameter was seen to hold when an optimized entry's
    /// parameter guards failed, indexed by parameter; empty when none did.
    /// Entry representations are capped by it, so they widen from the exit's
    /// own values.
    pub parameter_widening: Box<[JitParameterWidening]>,
    /// How the indexed-element program addresses each site's receiver, keyed by
    /// the site's byte-PC. Generated code reads only this; the family's body
    /// layout never reaches the emitter, so a second element-bearing family
    /// costs a declaration.
    pub element_accesses: rustc_hash::FxHashMap<u32, JitElementAccess>,
    /// Primitive-string indexed read sites, by byte PC.
    pub string_element_sites: rustc_hash::FxHashSet<u32>,
    /// Computed properties with one stable name, indexed by source byte PC.
    /// The proof route is independent of the live element slot.
    pub keyed_accesses: rustc_hash::FxHashMap<u32, JitKeyedAccess>,
    /// Where a symbol body keeps its atom, for that proof.
    pub symbol_layout: JitSymbolLayout,
    /// The active realm's Array iteration proof, when the function opens or
    /// closes a synchronous iterator record and the proof holds at compile
    /// time (see [`JitArrayIteration`]).
    pub array_iteration: Option<JitArrayIteration>,
    /// Byte-PCs of indexed sites that have never executed. An optimizing
    /// compile deoptimizes when it reaches one ("insufficient feedback"), so
    /// the next generation specializes it instead of calling cold forever.
    pub unseen_element_sites: rustc_hash::FxHashSet<u32>,
    /// Byte-PCs of indexed sites that named an index their receiver's dense
    /// elements do not hold: a store's append or gap, a load's hole or index
    /// past a plain Array's elements. The optimizing tier keeps such a
    /// store's generic operation instead of an in-bounds speculation that
    /// would leave generated code at each one, and reads such a load's absent
    /// index as `undefined` in place when its access [`JitElementAccess::reads_absent`];
    /// the baseline keeps its in-bounds fast path and completes the rest in
    /// the runtime.
    pub out_of_bounds_element_sites: rustc_hash::FxHashSet<u32>,
    /// Static heap-layout offsets for inline primitive string `.length`.
    pub string_layout: JitStringLayout,
    /// Byte offset from a decompressed global-lexical cell pointer to its
    /// `Value`, for the inline global declarative-record read.
    pub global_lexical_value_byte: u32,
    /// Byte offsets of [`crate::context::ContextBody`] for inline
    /// context-slot access, parent hops, and the extension probe.
    pub context_layout: JitContextLayout,
    /// Watched slots of a proven method closure or a source with one context.
    pub closure_constants: Vec<JitContextConstant>,
    /// Address of this generation's strongly traced context constant when
    /// the source has one weakly observed context. Uses a ClosureContext
    /// dependency; the source observation itself never owns the context.
    pub unique_closure_context: Option<u64>,
    /// Byte offset from a decompressed object pointer to its shape handle
    /// (`HEADER_SIZE + OBJECT_BODY_SHAPE_OFFSET`). A `#[repr(C)]` constant; the
    /// emitter reads `[obj_ptr + object_shape_byte]` for CacheIR shape guards
    /// `LoadProperty` cell guard, staying layout-agnostic.
    pub object_shape_byte: u32,
    /// Byte offset from a decompressed sidecar (`ExoticSlots`) cell pointer
    /// to a dictionary-mode object's `u32` slot-layout epoch. Read only after
    /// the object's shape is a dictionary shape and its sidecar handle
    /// non-null; a
    /// match keeps every existing key at its captured slot.
    pub exotic_dictionary_layout_byte: u32,
    /// Byte offset from a decompressed sidecar cell pointer to the compressed
    /// root shape a prototype caches for its instances; null until the
    /// runtime first creates an instance of it.
    pub exotic_instance_root_byte: u32,
    /// One VM-owned description of dynamic inline-or-slab field storage.
    pub field_layout: crate::object::FieldLayout,
    /// Header-inclusive offset of a shaped object's u32 live property count.
    pub shape_property_count_byte: u32,
    /// Shape-owned complete own-key lookup geometry.
    pub shape_lookup: crate::object::ShapeLookupLayout,
    /// Byte offset of the 4-byte rare-state GC handle. Conservative generated
    /// property programs require a zero handle; programs that prove ordinary
    /// named lookup separately can admit benign sidecars such as symbol keys.
    pub object_exotic_handle_byte: u32,
    /// Static GC layout for the inline generational write barrier emitted on a
    /// pointer-valued `StoreProperty`. Isolate-independent `#[repr(C)]` / `const`
    /// values; the card-mark is gated on [`cage_base`](Self::cage_base) being
    /// baked (the emitter decompresses parent/child pointers against it).
    pub gc_barrier: JitGcBarrierLayout,
    /// Byte offset from a decompressed shape cell pointer to the compressed
    /// `[[Prototype]]` the shape fixes (`HEADER_SIZE +
    /// SHAPE_BODY_PROTOTYPE_OFFSET`): an ordinary object, or null for a `null`
    /// or non-ordinary prototype. Prototype-chain guards read the receiver's
    /// shape, then this word, without runtime resolution.
    pub shape_prototype_byte: u32,
    /// Header-inclusive offset of a shape's stable byte: one while no object
    /// has ever left the shape (see `crate::object::shape_body`).
    pub shape_stable_byte: u32,
    /// Header-inclusive offset of a shape's monotone field-value word.
    pub shape_field_type_byte: u32,
    /// Header-inclusive offset of a shape's watch bits: generated writers
    /// that clear its stable byte or widen its field word read them and
    /// fire the shape's code subscriptions through the VM when set.
    pub shape_watched_byte: u32,
    /// This compile's set-once flag: installation subscribes it to the shape
    /// facts the generated code relies on without re-reading them, and the
    /// code tests it where it first relies on one.
    pub dependency_flag: std::sync::Arc<crate::code_dependencies::DependencyFlag>,
    /// Header-inclusive offset of the immutable u64 shape identity.
    pub shape_id_byte: u32,
    /// Defining-cell words and result bounds for ordinary own data locations.
    /// Keys retain this source body's receiver shape and complete storage bank.
    pub field_types: rustc_hash::FxHashMap<(u32, crate::object::FieldLocation), JitFieldType>,
    /// Compressed handles of baked shapes no object had left when the
    /// generation compiled. A value proven to have one of them before an
    /// operation that may run code keeps it afterwards while the
    /// generation's subscription to their stability holds.
    pub stable_shapes: rustc_hash::FxHashSet<u32>,
    /// Compressed handles of baked shapes some object had already left when
    /// the generation compiled. Stability only ever goes from set to clear,
    /// so a transition out of one of them has nothing left to retire.
    pub left_shapes: rustc_hash::FxHashSet<u32>,
    /// Header-inclusive offset of the sole immutable [`crate::object::ShapeState`]
    /// byte on a decompressed shape. Exact eligible baked shape identity fixes
    /// these facts; only dynamic/shared and dictionary probes read them live.
    pub shape_state_byte: u32,
    /// Immutable inline-prefix capacity on the shape cell.
    pub shape_inline_capacity_byte: u32,
    /// Complete VM-owned closure-call ABI contract. Method identity guards use
    /// its function-id offset; native call linkage additionally consumes its
    /// flags, context word, and canonical bound-value metadata.
    pub closure_call_layout: JitClosureCallLayout,
    /// VM-baked class wrapper layout used by generated construct guards.
    pub class_constructor_layout: JitClassConstructorLayout,
    /// Exact actual-constructor family guard offsets.
    pub constructor_layout: JitConstructorLayout,
    /// GC body tags whose cell values remain ECMAScript primitives.
    pub primitive_cell_type_tags: [u8; 3],
    /// Ready-to-use byte offsets and type tags for baseline collection method
    /// IC guards.
    pub collection_layout: JitCollectionLayout,
    /// Complete native callable header and traced capture-slab offsets.
    pub native_call_layout: JitNativeCallLayout,
    /// The isolate's fixed-buffer detach protector was intact at capture.
    /// Installation revalidates the generation's dependency on epoch zero.
    pub array_buffer_detach_protected: bool,
    /// The array-index accessor protector was intact at capture. Native push
    /// may use the code dependency on epoch zero instead of a per-call read.
    pub array_index_push_protected: bool,
    /// Instruction overlays in canonical logical-PC order.
    pub instructions: Vec<JitInstructionMetadata>,
    /// Whether Template may name the CodeBlock's live observation cells.
    pub(crate) has_live_feedback: bool,
    /// Prepared address-stable, GC-traced literal cells keyed by the byte PC
    /// of a `LoadString` or `LoadBigInt`. Every site is a leaf load and remains
    /// valid for the lifetime of every code object carrying its relocation.
    pub literal_cells: rustc_hash::FxHashMap<u32, JitLiteralCell>,
    /// Native source call plans keyed by byte PC. Exact audited leaves retain
    /// their bootstrap identity; general native plans prove only the live kind.
    /// Every guard miss enters the committed canonical call before any effect.
    pub native_calls: rustc_hash::FxHashMap<u32, JitNativeCall>,
    /// Compiler-native ordinary-call candidates keyed by byte PC. Fixed and
    /// spread calls have one target; forwarded arguments admit the bounded
    /// feedback population. Each synchronous target has a stable non-OSR entry
    /// cell and receives its context through its exact SELF closure. Generated code guards
    /// callable identity and binds the current generation. A miss precedes call
    /// effects; forwarding retains its committed apply value for canonical
    /// completion. Body-inline candidates remain separate and monomorphic.
    pub direct_callees: rustc_hash::FxHashMap<u32, Vec<JitDirectCallee>>,
    /// Compiler-native constructors keyed by fixed or spread `Op::New` /
    /// `Op::SuperConstruct` byte-PCs. The dynamic callee must be the exact
    /// function or closure identity; receiver creation, derived-`this`, and
    /// `new.target` publication/inheritance are part of the generated boundary.
    pub direct_constructs: rustc_hash::FxHashMap<u32, JitDirectCallee>,
    /// Identity-guarded method targets keyed by source byte PC. Each target
    /// owns its prepared body once, shared by Template leaf admission and
    /// Graph splicing. Optional call linkage and Template field proofs do not
    /// own another copy. Targets retain most-frequent-first feedback order and
    /// their original observed indices, including targets without call linkage.
    /// Accessor targets carry linkage but no inline body or Template proof.
    pub method_targets: rustc_hash::FxHashMap<u32, Vec<JitMethodTarget>>,
    /// Inline-candidate callees for baseline leaf-inlining, keyed by the
    /// caller's `Op::Call` byte-PC. Populated only for sites the interpreter
    /// observed resolving to a single plain synchronous bytecode callee; baked
    /// by `Interpreter::bake_inline_callees`. Empty in the raw compile
    /// snapshot. The emitter applies the final pure-leaf / size / arity test
    /// and splices accepted bodies under an identity guard; a failed guard
    /// side-exits at the exact caller PC.
    pub inline_callees: rustc_hash::FxHashMap<u32, JitInlineCallee>,
    /// Root byte PCs where an eligible call earns expansion of the inline tree.
    pub deferred_inline_sites: rustc_hash::FxHashSet<u32>,
    /// Estimated residual calls per entry for a ranked Graph candidate.
    /// Roots, Template bodies and small bodies do not need this estimate.
    /// See [`JIT_MAX_INLINED_CALLEE_INVOKES`].
    pub invokes: f32,
    /// Calls to this exact inline target per entry into its immediate caller.
    /// None for a root snapshot or a site whose frequency is unknown.
    pub inline_frequency: Option<f32>,
    /// Guarded method calls into a declared native entry, keyed by call byte PC.
    pub guarded_method_calls: rustc_hash::FxHashMap<u32, JitGuardedMethodCall>,
    /// `f.call(...)` sites keyed by byte PC: an `Op::CallMethodValue` named
    /// `call`, or an `Op::CallWithThis` whose loaded callee was
    /// `%Function.prototype.call%`. Generated code proves the intrinsic and
    /// calls the function it ran directly, with the first argument as `this`.
    pub function_prototype_calls: rustc_hash::FxHashMap<u32, JitFunctionPrototypeCallSite>,
    /// Address of each `instanceof` site's cell, keyed by byte PC: the last
    /// target the site proved and the prototype it searches for.
    pub instanceof_cells: rustc_hash::FxHashMap<u32, u64>,
    /// A default Array constructor candidate and the source loads that use it.
    pub array_instanceof: Option<JitArrayInstanceof>,
    /// External-reference index of `%Function.prototype.apply%` for a body
    /// that forwards its arguments (`Op::CallForwardArguments`): generated
    /// code proves a forwarding site's method is the intrinsic before it
    /// passes the activation's actual arguments on.
    pub forward_apply_native_ref: Option<u32>,
    /// Safepoint records baked for allocating runtime-stub call sites, keyed by
    /// `SafepointId`. Baseline uses frame-slot roots for the full register
    /// window, so allocating stubs can trigger moving GC without keeping raw
    /// untracked `Value` bits live only in machine registers.
    pub safepoints: rustc_hash::FxHashMap<SafepointId, SafepointRecord>,
}

/// Static collection body layout used by JIT-readable method IC guards.
#[derive(Debug, Clone, Copy, Default)]
pub struct JitCollectionLayout {
    /// `GcHeader::type_tag` for `Map` bodies.
    pub map_type_tag: u8,
    /// `GcHeader::type_tag` for `Set` bodies.
    pub set_type_tag: u8,
    /// Byte offset from a decompressed Map/Set pointer to the guard flags word.
    pub guard_flags_byte: u32,
    /// `GcHeader::type_tag` for native-function bodies.
    pub native_function_type_tag: u8,
    /// Compact `Map` table layout for generated Int32 probes.
    pub map_table: JitMapTableLayout,
}

/// Stable words needed to probe one compact `Map` table from generated code.
#[derive(Debug, Clone, Copy, Default)]
pub struct JitMapTableLayout {
    /// Byte offset from the Map header to its compressed table handle.
    pub map_table_byte: u32,
    /// `GcHeader::type_tag` for a Map's ordered table.
    pub table_type_tag: u8,
    /// Byte offset from the table header to its appended-entry length.
    pub table_len_byte: u32,
    /// Byte offset from the table header to `bucket_count - 1`.
    pub table_bucket_mask_byte: u32,
    /// Byte offset from the table header to the first bucket word.
    pub table_buckets_byte: u32,
    /// Width of one compact Map entry.
    pub entry_size: u32,
    /// Byte offset from an entry to its original key value.
    pub entry_key_byte: u32,
    /// Byte offset from an entry to its mapped value.
    pub entry_value_byte: u32,
    /// Byte offset from an entry to its collision-chain successor.
    pub entry_next_byte: u32,
    /// Byte offset from an entry to its state flags.
    pub entry_flags_byte: u32,
    /// State bit proving that an entry is live rather than tombstoned.
    pub entry_live_flag: u32,
    /// Word mixed first for a Number key.
    pub number_hash_tag: u64,
    /// Per-word Fx hash multiplier.
    pub fx_hash_multiplier: u64,
    /// First low-bit avalanche multiplier.
    pub hash_avalanche_1: u64,
    /// Second low-bit avalanche multiplier.
    pub hash_avalanche_2: u64,
}

/// Width of one body word a declared layout guards.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum JitGuardWidth {
    /// One byte, as a `bool` flag occupies.
    Byte,
    /// A 32-bit word, as a flags word or a `#[repr(u32)]` discriminant.
    #[default]
    Word32,
    /// A 64-bit body word, including an aligned pair of compressed handles.
    Word64,
}

/// One body word whose value a declared layout depends on.
///
/// Body state that can make a layout the wrong answer is all the same shape —
/// read a word at a fixed offset, require an exact value, otherwise leave the
/// fast path. A collection's no-expando flags word, an Array's whole-lookup pair,
/// a typed array's element kind and its length-tracking flag are that one guard
/// with different offsets, widths and expected values, so generated code has
/// one lowering per *width* and never one per family.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JitBodyGuard {
    /// Byte offset of the word from the body's `GcHeader`.
    pub byte: u32,
    /// How much of it to read.
    pub width: JitGuardWidth,
    /// Value the word must hold for the layout to apply.
    pub expect: u32,
    /// Bits of the word the guard compares; [`JitBodyGuard::WHOLE`] compares
    /// all of it. A narrower mask names one bit that must read clear, with a
    /// zero `expect`.
    pub mask: u32,
}

impl JitBodyGuard {
    /// The mask that compares the whole word.
    pub const WHOLE: u32 = u32::MAX;

    /// A word that must read zero: an absent expando, a null sidecar, a clear
    /// flag.
    #[must_use]
    pub const fn clear(byte: u32, width: JitGuardWidth) -> Self {
        Self {
            byte,
            width,
            expect: 0,
            mask: Self::WHOLE,
        }
    }

    /// A word whose one `bit` must read clear, whatever its other bits hold.
    #[must_use]
    pub const fn clear_bit(byte: u32, width: JitGuardWidth, bit: u32) -> Self {
        Self {
            byte,
            width,
            expect: 0,
            mask: 1 << bit,
        }
    }

    /// The single bit a partial guard tests, or `None` for a whole-word one.
    #[must_use]
    pub const fn tested_bit(self) -> Option<u32> {
        if self.mask == Self::WHOLE {
            None
        } else {
            Some(self.mask.trailing_zeros())
        }
    }

    /// Whether a word that passed this guard also passes `wanted`: the same
    /// guard, or a whole-word compare whose expected value has `wanted`'s
    /// masked bits.
    #[must_use]
    pub const fn implies(self, wanted: Self) -> bool {
        self.byte == wanted.byte
            && self.width as u8 == wanted.width as u8
            && (self.mask == wanted.mask && self.expect == wanted.expect
                || self.mask == Self::WHOLE && self.expect & wanted.mask == wanted.expect)
    }
}

/// How a guarded method site proves the receiver it recorded.
///
/// Both forms end the same way — a value slab holding the method slot — so one
/// emitter lowers them; they differ only in what identifies the receiver and
/// where the method lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JitGuardedReceiver {
    /// An ordinary object named by its hidden class. The method is in the
    /// receiver's own slab, or in a prototype resolved at run time when
    /// [`JitGuardedMethodCall::holder`] names one, because `setPrototypeOf`
    /// moves the holder while the shape stays put. The entry reads only the
    /// call's arguments.
    Shape {
        /// Guarded receiver shape handle offset.
        shape: u32,
    },
    /// An exotic body named by its cell type tag, whose method always lives on
    /// a pinned realm prototype. The entry reads the receiver as its first
    /// argument, since the operation is *on* that body.
    Exotic(JitIntrinsicPrototype),
}

/// Shared receiver proof for lookup through a pinned realm intrinsic prototype.
///
/// Primitive strings carry no own named fields except length and indices.
/// Collections require their clean-instance latch. Arrays require the aligned
/// rare/expando word clear before the prototype can answer a name.
/// The prototype is pinned; its shape, descriptor state and fields stay live.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JitIntrinsicPrototype {
    /// Exact receiver `GcHeader::type_tag`.
    pub type_tag: u8,
    /// Body state required before the canonical prototype may be used.
    pub guard: Option<JitBodyGuard>,
    /// Compressed offset of the pinned realm prototype.
    pub proto_offset: u32,
    /// Realm whose intrinsic `proto_offset` names, when the receiver's
    /// prototype is resolved in the *active* realm rather than recorded on
    /// the body: generated code then also compares the isolate's active
    /// realm id. `None` when the body proof alone pins the prototype.
    pub active_realm: Option<u32>,
}

impl JitIntrinsicPrototype {
    /// Whether generated code may prove this receiver and continue at the
    /// pinned prototype.
    ///
    /// A latched `Map`/`Set` body has no instance override. A primitive string
    /// body owns only `length` and its indices, so every other name resolves on
    /// `%String.prototype%`. An array body without an exotic sidecar or named
    /// bag owns only `length` and its elements, and its `[[Prototype]]` is still
    /// the default realm's retained `%Array.prototype%`. A closure whose
    /// named-lookup byte reads
    /// exactly ordinary has no own bag and no prototype override, and its
    /// kind resolves every non-virtual name on the active realm's
    /// `%Function.prototype%`, so its proof also pins that realm. A RegExp
    /// whose lookup flags read clear has no expando bag and no prototype
    /// override, so every name but its own `lastIndex` resolves on the active
    /// realm's `%RegExp.prototype%`; its proof pins that realm too. The proof
    /// establishes only the receiver; following holder guards decide which
    /// names that prototype answers. A
    /// String wrapper prototype stays opaque to ordinary lookup guards, so no
    /// `length`/index load can be answered from its shape.
    #[must_use]
    pub fn is_generated_receiver(self) -> bool {
        let receiver = match self.type_tag {
            crate::collections::MAP_BODY_TYPE_TAG | crate::collections::SET_BODY_TYPE_TAG => {
                self.guard == Some(crate::method_ops::collection_guard())
            }
            crate::string::JS_STRING_BODY_TYPE_TAG => self.guard.is_none(),
            crate::array::ARRAY_BODY_TYPE_TAG => {
                self.guard == Some(crate::method_ops::array_named_lookup_guard())
            }
            crate::closure::JS_CLOSURE_BODY_TYPE_TAG => {
                self.guard == Some(crate::closure::ordinary_named_lookup_guard())
                    && self.active_realm.is_some()
            }
            crate::regexp::REGEXP_BODY_TYPE_TAG => {
                self.guard == Some(crate::method_ops::regexp_guard()) && self.active_realm.is_some()
            }
            _ => false,
        };
        receiver && self.proto_offset != 0 && self.proto_offset.is_multiple_of(8)
    }
}

/// An own data property an exotic body keeps as one tagged value at a fixed
/// offset, for every receiver of its cell type: a RegExp's `lastIndex`.
///
/// The property exists on every such receiver and is never an accessor, so
/// the cell type alone proves a read; a write also requires the guard word
/// that holds the property's writable bit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JitBodySlot {
    /// Exact receiver `GcHeader::type_tag`.
    pub type_tag: u8,
    /// Body state the access requires: the writable bit for a write.
    pub guard: Option<JitBodyGuard>,
    /// Byte offset of the tagged value from the body's `GcHeader`.
    pub byte: u32,
}

impl JitBodySlot {
    /// Whether generated code may read (`store == false`) or write this
    /// slot: exactly a declared body slot with the guard its access needs.
    #[must_use]
    pub fn is_generated(self, store: bool) -> bool {
        self.type_tag == crate::regexp::REGEXP_BODY_TYPE_TAG
            && self == crate::method_ops::regexp_last_index_slot(store)
    }
}

/// Layout proof for the object owning a guarded method slot.
///
/// Either form pins which key the slot at
/// [`JitGuardedMethodCall::method_field`] belongs to; the builtin identity
/// guard then proves the slot's live value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JitMethodHolder {
    /// The shaped receiver owns the slot.
    Receiver,
    /// An inherited ordinary method proved by one chain cell.
    Prototype {
        /// Retained chain proof.
        validity: JitPrototypeValidity,
        /// Root shape whose traced prototype is the holder.
        root: u32,
    },
    /// A fast-mode intrinsic holder with this nonzero hidden-class handle offset.
    Shape(u32),
    /// A dictionary-mode holder with this slot-layout epoch. Every delete,
    /// descriptor change or re-entry into dictionary mode advances it, so an
    /// unchanged epoch keeps each existing key at its captured slot; appending
    /// an unrelated key does not disturb it. This is the only proof available
    /// for a String wrapper such as `%String.prototype%`, which never adopts a
    /// hidden class.
    Dictionary(u64),
}

/// One `Op::CallMethodValue` site whose callee is a declared native entry.
///
/// The layout fields are the same lowered cache program a property site
/// caches — guarded receiver shape, an optional guarded prototype holder, and
/// the logical field — so generated code reuses the way walk and the prototype hop
/// rather than describing this access a second time. The entry id then selects
/// the call, exactly as it does at an ordinary call site: the family the id
/// resolves in is what decides the call protocol, so a read, an in-place
/// mutation and an allocating write are one description.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JitGuardedMethodCall {
    /// How the receiver is proven before the method slot is read.
    pub receiver: JitGuardedReceiver,
    /// Live layout proof for the object that owns the method slot: the hopped
    /// prototype of a [`JitGuardedReceiver::Shape`] receiver, or the pinned
    /// prototype of an exotic one.
    pub holder: JitMethodHolder,
    /// Shape-owned method bank and relative index in the holder.
    pub method_field: crate::object::FieldLocation,
    /// External-reference index of the exact bootstrap function guarded before
    /// the entry runs. Isolate-local and build-stable, so unlike a raw entry
    /// address it can be compared by generated code without a relocation.
    pub builtin_native_ref: u32,
    /// Declared entry invoked once every guard passes.
    pub entry_stub_id: crate::native_abi::RuntimeStubId,
    /// Safepoint published for an entry that may collect.
    /// [`crate::native_abi::NO_SAFEPOINT`] for one that cannot.
    pub safepoint_id: crate::native_abi::SafepointId,
    /// Exact JavaScript argument count the entry implements.
    pub argument_count: u8,
    /// For an exotic receiver, the chain proof of its pinned prototype:
    /// every write to a prototype on that chain retires it, so while it holds
    /// the method slot holds this builtin. An optimizing generation subscribes
    /// to it as a code dependency and reads neither the prototype's layout
    /// nor the slot; `None` keeps those guards.
    pub holder_validity: Option<JitPrototypeValidity>,
    /// An allocating entry with the same operands, and the safepoint it
    /// publishes, that completes the call when the declared entry misses for
    /// storage it would have to grow; `None` when a miss takes the ordinary
    /// call.
    pub grow: Option<(
        crate::native_abi::RuntimeStubId,
        crate::native_abi::SafepointId,
    )>,
}

/// Widest numeric class a parameter held at a failed optimized entry.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum JitParameterWidening {
    /// No exit showed anything wider than Int32.
    #[default]
    Int32,
    /// An exit showed a Number outside exact Int32 values, including `-0`.
    Number,
    /// An exit showed a non-Number.
    Tagged,
}

impl JitParameterWidening {
    /// The numeric class `value` needs, independently of its encoding.
    #[must_use]
    pub fn of(value: crate::Value) -> Self {
        if let Some(number) = value.as_number() {
            if number.as_exact_i32().is_some() {
                Self::Int32
            } else {
                Self::Number
            }
        } else {
            Self::Tagged
        }
    }
}

/// Lookup half of a method-call `f.call` proof: the closure property
/// program's receiver proof (an exact ordinary closure of the active realm,
/// whose named lookups resolve on the pinned `%Function.prototype%`) and the
/// holder shape that pins the `call` slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JitFunctionCallLookup {
    /// Closure receiver proof naming the pinned `%Function.prototype%`.
    pub receiver: JitIntrinsicPrototype,
    /// Hidden class of `%Function.prototype%` when the site was compiled.
    pub holder_shape: u32,
    /// Shape-owned storage bank and index of the holder's `call` slot.
    pub call_field: crate::object::FieldLocation,
}

/// Proof that a site's callee is `%Function.prototype.call%`: the method a
/// lookup reads (for a method call) or the loaded callee (for an explicit
/// receiver call) must carry the intrinsic's external-reference identity, so
/// a replaced or redefined `call` fails it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JitFunctionPrototypeCall {
    /// How a method call reads `call` from its receiver; `None` when the site
    /// already holds the callee.
    pub lookup: Option<JitFunctionCallLookup>,
    /// External-reference index of `%Function.prototype.call%`.
    pub call_native_ref: u32,
}

/// One `f.call(...)` site: its proof and the function `f` the call ran.
#[derive(Debug, Clone, Copy)]
pub struct JitFunctionPrototypeCallSite {
    /// Proof that the callee is the intrinsic.
    pub proof: JitFunctionPrototypeCall,
    /// Current entry generation of the function the intrinsic runs, when the
    /// site called one; `None` for a site that called several, whose call
    /// still becomes an ordinary call of the function it is applied to.
    pub callee: Option<JitDirectCallee>,
    /// The declared leaf of the one native the site applied the intrinsic
    /// to, when it applied only that native and it has one.
    pub native: Option<JitStaticNativeCall>,
}

/// A callee the compiler may splice into a caller's `Op::Call` site.
///
/// The callee is compiled from its *own* inputs, exactly as it would be as an
/// outermost function: its constant pool, its instruction overlays, its global
/// cells, its property and element facts, its call plans. A spliced body whose
/// facts came from the caller would have nothing to fold against and could only
/// lower its loads as exits, so the whole baked body travels with the
/// candidate. A runtime callable whose function id does not match
/// [`JitInlineCallee::function_id`] side-exits at the caller's canonical call
/// PC.
#[derive(Debug, Clone)]
pub struct JitInlineCallee {
    /// Fully baked compile inputs for the callee body.
    pub body: Arc<JitCompileSnapshot>,
}

impl JitInlineCallee {
    /// Callee function id the call-site identity guard is keyed on.
    #[must_use]
    pub fn function_id(&self) -> u32 {
        self.body.code_block.id
    }

    /// Callee formal parameter count; must equal the call's argument count for
    /// the site to inline.
    #[must_use]
    pub fn param_count(&self) -> u16 {
        self.body.code_block.param_count
    }

    /// Callee register-window length; the spliced body runs in a window of this
    /// many slots.
    #[must_use]
    pub fn register_count(&self) -> u16 {
        self.body.code_block.register_count
    }
}

/// Exact receiver/prototype/method-slot identity for one monomorphic method
/// target.
///
/// This guard is shared by leaf inlining and compiler-generated method calls:
/// both must re-read the current slot and prove the same callable before any
/// effect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JitMethodGuard {
    /// Method function id the slot identity check is keyed on.
    pub method_fid: u32,
    /// Receiver shape-handle compressed offset.
    pub recv_shape: u32,
    /// Shared ordinary prototype-chain proof, absent for an own method.
    pub prototype_validity: Option<JitPrototypeValidity>,
    /// Root shape whose traced prototype is the method holder; zero for own.
    pub holder_root: u32,
    /// Shape-owned method bank and relative index in the holder.
    pub method_field: crate::object::FieldLocation,
    /// The prototype proof also fixes the holder slot's value: every write
    /// to a watched prototype retires the proof, and the slot held a closure
    /// of `method_fid` when this guard was baked, so while the proof holds
    /// the method read here is a closure of that function with no runtime setup.
    pub slot_proven: bool,
    /// Address of a code-retained cell holding the closure the proof fixes
    /// in the holder slot ([`Self::slot_proven`]): generated code reads the
    /// method from it instead of walking to the holder. The collector
    /// rewrites the cell when the closure moves. Zero when the slot is not
    /// proven.
    pub method_cell: u64,
    /// The holder slot holds an accessor's cell rather than the method
    /// itself: the method is the cell's getter or setter, at this byte offset
    /// from the cell value.
    pub accessor_byte: Option<u32>,
}

/// Descriptor-checked fields for Template admission of a method target's body.
///
/// The exact body and callable guard belong to [`JitMethodTarget`]. This proof
/// adds no snapshot owner, so recursive field baking never splits one method
/// into separate Template and Graph body trees.
#[derive(Debug, Clone)]
pub struct JitMethodInlineFields {
    /// Body `LoadProperty`/`StoreProperty` byte-PC → logical own field. A
    /// receiver-shape property is baked from the identity-guarded receiver shape;
    /// a non-receiver property is baked from its own monomorphic site feedback,
    /// with the required shape recorded in [`Self::prop_shapes`].
    pub prop_fields: rustc_hash::FxHashMap<u32, crate::object::FieldLocation>,
    /// Body byte-PC → the compressed shape-handle offset a **non-receiver**
    /// property access must match, for the guard the inliner emits before the
    /// slot load/store. A receiver property is absent here — the entry
    /// `CheckMethodIdentity` already proves its shape.
    pub prop_shapes: rustc_hash::FxHashMap<u32, u32>,
}

/// Source opcode represented by compiler-generated call linkage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum JitDirectCallKind {
    /// Ordinary `Op::Call`.
    Plain,
    /// Guarded `Op::CallMethodValue`.
    Method,
    /// Base `Op::New` construction.
    Construct,
    /// `Op::New` targeting a derived constructor.
    DerivedConstruct,
    /// `Op::SuperConstruct` targeting a base constructor.
    SuperConstruct,
    /// `Op::SuperConstruct` targeting another derived constructor.
    DerivedSuperConstruct,
}

/// `this` binding performed by compiler-generated call linkage.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum JitDirectCallThisMode {
    /// Strict functions, and sloppy functions that never observe `this`,
    /// receive `undefined`; arrows retain their lexical binding from the
    /// guarded closure metadata.
    StrictOrLexical,
    /// A sloppy callee binds `this` by OrdinaryCallBindThis in generated code:
    /// a plain `Op::Call` and a nullish explicit receiver bind the active
    /// realm's rooted global object, an Object receiver binds itself, and a
    /// primitive receiver side-exits before entry because `ToObject` remains
    /// an interpreter operation, as does a closure carrying a bound receiver.
    SloppyGlobal,
    /// A guarded method call passes its exact object receiver.
    MethodReceiver,
    /// Construction linkage owns the receiver state and `new.target`; derived
    /// entry uses the hole sentinel until `super()` commits `this`.
    ConstructReceiver,
    /// A derived constructor enters with an uninitialized `this` binding and
    /// applies the derived-return contract after `super()` or object return.
    DerivedConstructor,
}

/// One target-neutral operation in an immutable CacheIR compilation program.
///
/// Object operands are tiny CacheIR register ids: operand zero is the receiver
/// and operand one is its direct or pinned intrinsic prototype. Ordinary
/// programs are the optimizing tier's compile-time reading of a site's IC
/// handlers ([`crate::property_ic`]); intrinsic programs compose the same
/// slot proof with a realm-owned receiver declaration. Shape tokens are stable
/// compressed offsets validated by the VM while the snapshot is built.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JitCacheIrOp {
    /// Read a moving holder through its pinned, traced instance-root shape.
    LoadPrototypeHolder {
        /// Root shape fixed by the preceding chain proof.
        root: u32,
        /// CacheIR operand receiving the holder.
        result: u8,
    },
    /// Prove every prototype dependency with one immutable cell identity.
    GuardPrototypeValidity {
        /// Retained chain proof, checked before any property effect.
        validity: JitPrototypeValidity,
    },
    /// Continue only while the object has the expected fast hidden class.
    GuardShape {
        /// CacheIR object operand to inspect.
        object: u8,
        /// Stable compressed hidden-class token.
        shape: u32,
    },
    /// Continue only while a dictionary-mode object keeps one key/slot
    /// layout: a null shape and an unchanged dictionary slot-layout epoch, which
    /// every add, delete or descriptor change replaces. Emitted only for a
    /// pinned intrinsic prototype whose captured key it cannot shadow.
    GuardDictionaryLayout {
        /// CacheIR object operand to inspect.
        object: u8,
        /// Captured dictionary slot-layout epoch; never zero or saturated.
        layout: u64,
    },
    /// Prove that the immutable shape mapping still authorizes the atom's data
    /// slot and that no object-local descriptor or exotic state overrides it.
    GuardAtomSlot {
        /// CacheIR object operand whose slot metadata is guarded.
        object: u8,
        /// Isolate-global atom identity captured by the CacheIR program.
        atom: u32,
        /// Shape-owned storage bank and relative field index for this atom.
        field: crate::object::FieldLocation,
        /// Whether the terminal operation requires a writable data slot.
        writable: bool,
    },
    /// Read the actual array's live own named storage. A missing bag misses
    /// before effects; its null prototype grants no array-chain absence proof.
    LoadArrayExpando {
        /// Original array receiver operand.
        object: u8,
        /// Tagged ordinary storage operand receiving the live bag.
        result: u8,
        /// VM-owned shell geometry used by both native targets.
        layout: JitArrayLayout,
    },
    /// Prove a closure or native function whose named lookup starts at its
    /// own-property bag — the bag exists, no `[[Prototype]]` override is
    /// installed and the default realm is active — and read the bag, an
    /// ordinary object whose prototype mirrors the function's. Any other
    /// receiver misses before effects; subsequent ordinary guards validate
    /// the bag's own data slot.
    LoadFunctionBag {
        /// Function receiver operand.
        object: u8,
        /// Tagged ordinary storage operand receiving the bag.
        result: u8,
    },
    /// Prove a typed array whose body records a lookup start (no expando,
    /// an ordinary [[Prototype]]) and read that start; any other receiver
    /// misses. Subsequent ordinary guards validate the start's shape and the
    /// slot it owns or inherits.
    LoadTypedArrayStart {
        /// CacheIR receiver operand to guard.
        object: u8,
        /// CacheIR operand receiving the lookup start.
        result: u8,
    },
    /// Prove a primitive Number and select its pinned active-realm prototype.
    /// Number wrappers are ordinary object receivers and do not pass this proof.
    LoadNumberPrototype {
        /// Compressed offset of the pinned `%Number.prototype%`.
        proto_offset: u32,
        /// Realm whose Number prototype the projection reads.
        active_realm: u32,
    },
    /// Prove an exotic receiver and read its pinned canonical prototype.
    /// Subsequent ordinary guards validate the prototype's live data slot.
    LoadIntrinsicPrototype {
        /// CacheIR receiver operand to guard.
        object: u8,
        /// CacheIR operand receiving the prototype.
        result: u8,
        /// Existing receiver/type/latch proof shared with native methods.
        target: JitIntrinsicPrototype,
    },
    /// Read a closure's own `prototype` from its rare record's slot. A
    /// non-hole slot is the property's value for every closure: only a kind
    /// that owns `prototype` writes the slot, and such a kind keeps the
    /// property nowhere else. A non-closure, a closure without a rare record,
    /// or the hole (no default object allocated yet) misses. Terminal: the
    /// slot value is the load's result.
    LoadClosurePrototype {
        /// CacheIR receiver operand to read.
        object: u8,
    },
    /// Read an exotic body's own data property from its tagged slot (see
    /// [`JitBodySlot`]). A receiver of another cell type misses. Terminal:
    /// the slot value is the load's result.
    LoadBodySlot {
        /// CacheIR receiver operand to read.
        object: u8,
        /// The slot and the receiver it belongs to.
        slot: JitBodySlot,
    },
    /// Read the own data property `atom` names from the key table of a
    /// dictionary-mode object whose shape an earlier guard proved. An absent
    /// key or an accessor misses. Terminal: the slot value is the load's
    /// result.
    LoadDictionaryField {
        /// Shape-proved dictionary-mode object operand.
        object: u8,
        /// Raw atom id the key table is probed for.
        atom: u32,
    },
    /// Continue only while the key table of a dictionary-mode object whose
    /// shape an earlier guard proved lacks the own key `atom` names; a
    /// present key (data or accessor) misses.
    GuardDictionaryAbsent {
        /// Shape-proved dictionary-mode object operand.
        object: u8,
        /// Raw atom id the key table is probed for.
        atom: u32,
    },
    /// Terminal: the load's result is `undefined`, the answer every
    /// preceding guard proved (a key absent from the receiver and its chain).
    LoadUndefined,
    /// Write an exotic body's own data property into its tagged slot once
    /// the slot's guard proves it writable. A receiver of another cell type
    /// or a failed guard misses before any effect. Terminal; the value's
    /// barrier belongs to the consumer.
    StoreBodySlot {
        /// CacheIR receiver operand to write.
        object: u8,
        /// The slot and the receiver it belongs to.
        slot: JitBodySlot,
    },
    /// Prove that an object's direct prototype is null.
    GuardPrototypeNull {
        /// CacheIR object operand whose prototype link is guarded.
        object: u8,
    },
    /// Read one already-guarded own data field.
    LoadField {
        /// Already-guarded object operand owning the slot.
        object: u8,
        /// Shape-owned storage bank and relative field index.
        field: crate::object::FieldLocation,
    },
    /// Write one already-guarded existing own data field.
    StoreField {
        /// Already-guarded receiver operand owning the slot.
        object: u8,
        /// Shape-owned storage bank and relative field index.
        field: crate::object::FieldLocation,
    },
    /// Prove that an ordinary receiver can append the named slot without
    /// allocating or changing storage representation.
    GuardExtensible {
        /// CacheIR object operand receiving the new own slot.
        object: u8,
        /// Logical field that must be the exact next append.
        field: crate::object::FieldLocation,
    },
    /// Publish the child hidden class and new logical slot length after every
    /// miss-capable guard has completed.
    PublishShape {
        /// CacheIR object operand whose structure changes.
        object: u8,
        /// Stable compressed child hidden-class token.
        shape: u32,
    },
}

/// Complete immutable CacheIR program consumed by a native tier.
///
/// A site is publishable only when every installed handler can be represented.
/// Unsupported CacheIR operations therefore keep the entire site on its
/// committed canonical cold edge; a tier never executes a partial program.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JitCacheIrProgram {
    /// Complete operation sequence proving one effect-once property hit.
    pub ops: Box<[JitCacheIrOp]>,
}

impl JitCacheIrProgram {
    /// Whether the program reads an Array receiver's prototype.
    #[must_use]
    pub fn reads_array_receiver(&self) -> bool {
        matches!(
            self.ops.first(),
            Some(JitCacheIrOp::LoadIntrinsicPrototype { target, .. })
                if target.type_tag == crate::array::ARRAY_BODY_TYPE_TAG
        )
    }
}

/// One monomorphic native leaf call selected from ordinary-call feedback.
///
/// The declared entry id is the target's whole identity: it selects the machine
/// code, keys the relocation, and names the operation in diagnostics through
/// [`crate::native_abi::runtime_stub_name`], which is process-independent. No
/// second taxonomy of builtins exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JitStaticNativeCall {
    /// External-reference index of the exact bootstrap function checked before
    /// the leaf executes. Isolate-local and build-stable, so unlike a raw entry
    /// address it can be compared by generated code without a relocation.
    pub builtin_native_ref: u32,
    /// Declared leaf entry the call site invokes once its guards pass. The
    /// operation lives in that entry, so a new builtin needs no generated code.
    pub leaf_stub_id: crate::native_abi::RuntimeStubId,
    /// Exact JavaScript argument count the declared entry implements. A site
    /// whose count differs is not lowered, so variadic and defaulted forms keep
    /// the ordinary path instead of being truncated to this entry's arity.
    pub argument_count: u8,
}

/// VM-resolved direct-call target for one eligible compiled callee.
///
/// The compiler consumes identity and call semantics, then emits a branch
/// through the permanent `entry_cell`. Every caller passes only its actual
/// span; register-window geometry and missing-formal initialization belong to
/// the callee. Generated code never decodes this Rust DTO or its enum layout.
/// It contains no moving roots and is private VM/JIT plumbing, not an
/// embedding or external ABI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JitDirectCallPlan {
    /// Callee function id in the executable module.
    pub function_id: u32,
    /// Generation current when this plan was captured. Generated
    /// code uses it only for diagnostics; dispatch follows [`Self::entry_cell`].
    pub code_object_id: u64,
    /// Stable address of the function's
    /// [`crate::native_abi::FunctionEntryCell`]. The cell is registry-owned,
    /// never reused, and atomically selects the current generation.
    pub entry_cell: u64,
    /// Native tier current when this plan was captured.
    pub tier: NativeFrameKind,
    /// Exact plain-call `this` binding the generated linkage must perform.
    pub this_mode: JitDirectCallThisMode,
    /// Whether the target enters with an uninitialized `this` binding and
    /// applies derived-constructor return semantics.
    pub is_derived_constructor: bool,
    /// The target's `FUNCTION_CALL_*` call semantics.
    pub call_flags: u32,
    /// Address of the site's callee identity cell: the last callee value
    /// proved to be this target. Zero when the site has none.
    pub callee_cell: u64,
}

/// One baked compiler-native target in an ordinary-call candidate population.
///
/// Presence in [`JitCompileSnapshot::direct_callees`] proves the callee is an
/// ordinary synchronous body and has a stable entry cell with one current
/// entry-capable generation. Dynamic callable
/// identity, supported `this` binding, and target liveness remain machine-code
/// guards; tier promotion patches the cell without invalidating this caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JitDirectCallee {
    /// Function identity, stable entry cell, and call semantics.
    pub plan: JitDirectCallPlan,
    /// Optional guarded safepoint-free receiver allocation program.
    pub receiver_allocation: Option<JitReceiverAllocationPlan>,
}

/// Physical proof for one generated binding hit.
///
/// This enum deliberately contains no read/write/delete semantic variant. The
/// authoritative operation and operand roles live in
/// `otter_bytecode::opcode_schema::BindingSemantics`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindingHitProof {
    /// Permanent global-declarative cell rooted by the environment record.
    GlobalLexical {
        /// Compressed GC-cage offset of the non-moving global-lexical cell.
        cell_offset: u32,
        /// Whether assignment may update the live cell.
        writable: bool,
    },
    /// Guarded own-data slot in the global object record.
    GlobalObject {
        /// Expected ordinary shape handle, or the dictionary slot-layout
        /// epoch that keeps this key at `field` while unrelated globals
        /// are added.
        shape: u64,
        /// Whether `shape` names a dictionary slot-layout epoch.
        dictionary: bool,
        /// Logical property field in the object's selected storage.
        field: crate::object::FieldLocation,
        /// Global declarative epoch that keeps later lexicals from shadowing it.
        global_lexical_epoch: u64,
        /// Whether the proven own data descriptor is writable.
        writable: bool,
        /// The dictionary global object's slot-layout proof, retained by the
        /// generation. A tier that subscribes to it reads `field` with no
        /// layout, lexical-epoch or bounds guard: the cell is retired when the
        /// layout advances or a global lexical declaration shadows a global
        /// object property.
        layout: Option<JitPrototypeValidity>,
    },
}

/// One string or BigInt literal cell available to generated code.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct JitLiteralCell {
    /// Process-local address of the isolate-owned, GC-traced `Value` cell.
    /// The cell allocation is stable and outlives every code object in the
    /// isolate; artifacts retain only function/byte-PC identity.
    pub cell_addr: usize,
    /// Up to sixteen Latin-1 code units copied from the immutable source.
    pub short_string: Option<JitShortStringLiteral>,
}

/// Short Latin-1 literal content carried without any heap address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JitShortStringLiteral {
    bytes: [u8; 16],
    len: u8,
}

impl JitShortStringLiteral {
    pub(crate) fn from_units(units: &[u16]) -> Option<Self> {
        let mut bytes = [0; 16];
        if units.len() > bytes.len() {
            return None;
        }
        for (byte, &unit) in bytes.iter_mut().zip(units) {
            *byte = u8::try_from(unit).ok()?;
        }
        Some(Self {
            bytes,
            len: units.len() as u8,
        })
    }

    /// The exact units, with no trailing padding.
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..usize::from(self.len)]
    }
}

impl std::fmt::Debug for JitLiteralCell {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "JitLiteralCell {{ cell_addr: <redacted> }}")
    }
}

/// One identity-guarded method target consumed by both native tiers.
///
/// Receiver shape, holder slot and callable identity are proved before effects.
/// Prototype mutation retires the shared proof. A body is prepared once for
/// this exact source site and target; another receiver with the same function
/// id can require different context constants and field proofs. A target may
/// have a Template body without a ready native entry, or call linkage without
/// an inlineable body. No consumer may infer one capability from another.
#[derive(Debug, Clone)]
pub struct JitMethodTarget {
    /// Zero-based position in the observed bounded method-target chain.
    pub target_index: u32,
    /// Total observed targets at this call site when the plan was baked.
    pub target_count: u32,
    /// Receiver/prototype/method-slot identity checked immediately before call.
    pub guard: JitMethodGuard,
    /// Exact entry generation and callee frame shape.
    pub callee: Option<JitDirectCallee>,
    /// Instructions of a Template leaf candidate or the fully prepared Graph
    /// splice. The requested tier owns the contents of this exact target.
    pub body: Option<Arc<JitCompileSnapshot>>,
    /// Optional Template descriptor proof over this exact prepared body.
    /// Present only when `body` is present; final leaf/arity checks still apply.
    pub inline_fields: Option<JitMethodInlineFields>,
}

/// A computed access must prove the actual key before using this plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JitKeyedAccess {
    /// The source's property programs describe a bounded set of receivers.
    Programs(JitKeyedName),
    /// The string key survived receiver overflow. Resolve it against each
    /// ordinary receiver's shape, with no fixed-name site cache or handler.
    StringDirectoryLoad {
        /// Exact canonical atom guarded by the string's published word.
        atom: u32,
    },
}

/// The one name key an element site's named programs serve.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JitKeyedName {
    /// The key must be a cell of the expected family with a published atom.
    Cell(JitKeyAtom),
    /// An integer index an ordinary object keys a named slot by; the key is
    /// that int32.
    Index {
        /// The index.
        index: i32,
    },
}

/// Canonical key identity. Neither form retains a movable heap address.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum JitKeyAtom {
    /// A string body records the interned atom plus one. Zero is unknown.
    String(u32),
    /// A symbol body records the exact atom assigned by its isolate.
    Symbol(u32),
}

impl JitKeyAtom {
    /// Required cell tag, header-inclusive offset and exact stored word.
    /// An uncached string must exit before the property effect, even if
    /// its text equals the observed key.
    #[must_use]
    pub fn guard(self, view: &JitCompileSnapshot) -> (u8, u32, u32) {
        match self {
            Self::String(atom) => (
                view.string_layout.string_type_tag,
                view.string_layout.atom_byte,
                atom.checked_add(1).expect("string atom in isolate range"),
            ),
            Self::Symbol(atom) => (
                view.symbol_layout.type_tag,
                view.symbol_layout.atom_byte,
                atom,
            ),
        }
    }
}

/// A symbol body's type tag and the offset of the atom it keys hidden-class
/// slots by.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JitSymbolLayout {
    /// `GcHeader::type_tag` of a symbol body.
    pub type_tag: u8,
    /// Header-inclusive offset of the `u32` atom.
    pub atom_byte: u32,
}

impl JitSymbolLayout {
    /// The current symbol body layout.
    #[must_use]
    pub fn current() -> Self {
        Self {
            type_tag: crate::symbol::SYMBOL_BODY_TYPE_TAG,
            atom_byte: otter_gc::header::HEADER_SIZE as u32
                + std::mem::offset_of!(crate::symbol::SymbolBody, atom) as u32,
        }
    }
}

/// Offsets a generated `.length` read on a typed view uses. The read is the
/// view's own cached element count, which is exact while the view has no
/// named own property (the only state a `length` read consults besides the
/// count), its storage is a fixed-length local buffer (non-null cached element
/// base: neither length-tracking nor shrinkable) and no buffer was ever
/// detached (the isolate's detach protector). A named lookup reads the view's
/// proven lookup start. Zero offsets mean no layout was baked.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JitTypedArrayLengthLayout {
    /// `GcHeader::type_tag` of a typed view body.
    pub type_tag: u8,
    /// 4-byte expando handle, zero while the view owns no named property.
    pub expando_byte: u32,
    /// 4-byte lookup-start handle, zero while none is proven.
    pub lookup_start_byte: u32,
    /// Cached element base, non-null only over a fixed-length local buffer.
    pub data_byte: u32,
    /// `u64` element count.
    pub length_byte: u32,
}

/// Current static offsets needed by native Array guards.
///
/// Logical length and named-storage projection use this view. Indexed native
/// accesses use `JitArrayStorage` / `JitElementAccess` derived from the same body;
/// generated code never infers Rust container geometry.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JitArrayLayout {
    /// `GcHeader::type_tag` of an ordinary `ArrayBody`.
    pub type_tag: u8,
    /// Offset to `ArrayBody.length`, the logical `length` property.
    pub length_byte: u32,
    /// Header-inclusive offset of the nullable compressed named-property bag.
    pub expando_byte: u32,
}

impl JitArrayLayout {
    /// Canonical physical shell offsets; native encoders consume this view.
    pub fn current() -> Self {
        let header = otter_gc::header::HEADER_SIZE as u32;
        Self {
            type_tag: crate::array::ARRAY_BODY_TYPE_TAG,
            length_byte: header + crate::array::ARRAY_BODY_LENGTH_OFFSET as u32,
            expando_byte: header + crate::array::ARRAY_BODY_EXPANDO_OFFSET as u32,
        }
    }
}

/// Where a receiver family keeps the base of its element storage.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum JitElementBase {
    /// No family is described and the site keeps the runtime path.
    #[default]
    None,
    /// An ordinary array's compressed slab handle. Zero denotes no storage.
    /// For a present slab, add [`JitArrayStorage::DATA_BYTE`] to its header.
    Slab {
        /// Offset of the four-byte handle from the receiver's `GcHeader`.
        byte: u32,
    },
    /// A word in a separate buffer cell the receiver names by a compressed
    /// handle, at the receiver's own byte offset into it, as a typed view
    /// keeps. The buffer's own liveness and live byte length are guarded on the
    /// way through, because detach or resizable-buffer shrinkage leaves a fixed
    /// view's cached length untouched and so is invisible to that bounds check.
    ThroughLocalBuffer {
        /// Byte offset, in the receiver body, of the buffer's storage
        /// discriminant.
        storage_tag_byte: u32,
        /// Discriminant value naming an in-heap local buffer. Any other
        /// storage leaves the fast path.
        local_tag: u32,
        /// Byte offset, in the receiver body, of the compressed buffer handle.
        handle_byte: u32,
        /// Byte offset, in the buffer body, of the detached flag.
        detached_byte: u32,
        /// Byte offset, in the buffer body, of the element base pointer.
        data_ptr_byte: u32,
        /// Byte offset, in the buffer body, of the live backing-store byte
        /// length. A fixed view is wholly out of bounds when its complete
        /// construction-time extent no longer fits after a resize.
        byte_len_byte: u32,
        /// Byte offset, in the receiver body, of the view's own byte offset
        /// into the buffer.
        view_offset_byte: u32,
        /// Byte offset, in the receiver body, of the view's cached element
        /// base. Non-null only for a view over a fixed-length local buffer;
        /// while the isolate's detach protector is intact it replaces every
        /// buffer proof above.
        cached_data_byte: u32,
    },
}

/// How one element is stored, which fixes both the address stride and the load.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum JitElementRepr {
    /// A boxed `Value`. A hole is an absent property, so it leaves the fast
    /// path.
    #[default]
    Boxed,
    /// A raw signed 8-bit scalar, sign-extended and boxed as an int32.
    Int8,
    /// A raw unsigned 8-bit scalar, boxed as an int32.
    Uint8,
    /// A raw unsigned 8-bit scalar whose stores clamp to `0..=255`
    /// (§7.1.12 `ToUint8Clamp` over an int32).
    Uint8Clamped,
    /// A raw signed 16-bit scalar, sign-extended and boxed as an int32.
    Int16,
    /// A raw unsigned 16-bit scalar, boxed as an int32.
    Uint16,
    /// A raw signed 32-bit scalar, boxed on the way out.
    Int32,
    /// Ordinary Array integer in a word-sized slot, with a zero high half.
    PackedInt32,
    /// A raw unsigned 32-bit scalar. Values above `i32::MAX` box as doubles.
    Uint32,
    /// A raw IEEE-754 single, widened to a double and boxed on the way out.
    Float32,
    /// A raw IEEE-754 double, canonicalized and boxed on the way out.
    Float64,
}

impl JitElementRepr {
    /// Log2 of the element stride in bytes.
    #[must_use]
    pub const fn stride_shift(self) -> u32 {
        match self {
            Self::Int8 | Self::Uint8 | Self::Uint8Clamped => 0,
            Self::Int16 | Self::Uint16 => 1,
            Self::Int32 | Self::Uint32 | Self::Float32 => 2,
            Self::Boxed | Self::Float64 | Self::PackedInt32 => 3,
        }
    }

    /// Whether a store takes an int32-boxed value and writes its low bits
    /// (modular `ToInt8`/`ToUint16`/… of an int32 is its truncation).
    #[must_use]
    pub const fn stores_int32(self) -> bool {
        matches!(
            self,
            Self::Int8
                | Self::Uint8
                | Self::Uint8Clamped
                | Self::Int16
                | Self::Uint16
                | Self::Int32
                | Self::Uint32
        )
    }

    /// The raw representation of one typed-array element kind, or `None` for
    /// the BigInt and Float16 kinds generated code does not convert.
    #[must_use]
    pub const fn for_typed_kind(kind: crate::binary::TypedArrayKind) -> Option<Self> {
        use crate::binary::TypedArrayKind as Kind;
        Some(match kind {
            Kind::Int8 => Self::Int8,
            Kind::Uint8 => Self::Uint8,
            Kind::Uint8Clamped => Self::Uint8Clamped,
            Kind::Int16 => Self::Int16,
            Kind::Uint16 => Self::Uint16,
            Kind::Int32 => Self::Int32,
            Kind::Uint32 => Self::Uint32,
            Kind::Float32 => Self::Float32,
            Kind::Float64 => Self::Float64,
            Kind::BigInt64 | Kind::BigUint64 | Kind::Float16 => return None,
        })
    }
}

/// Encoded bounded char-code span carried through one allocating Probe.
pub const STRING_CHAR_SPAN_SHIFT: u32 = 7;
/// Low operand bits encode the number of elements, including a scalar step.
pub const STRING_CHAR_SPAN_MASK: u32 = (1 << STRING_CHAR_SPAN_SHIFT) - 1;
/// A chunk never hides more than this many source-loop backedges.
pub const STRING_CHAR_SPAN_MAX: u32 = 64;
/// Limit guarded conversion to the ordinary dense reservation range.
pub const STRING_CHAR_SPAN_MAX_INDEX: u32 = 1 << 20;

/// An ordinary Array's dense storage as a generic keyed store reads it,
/// whatever storage kind the array currently has. Offsets count from the
/// Array's `GcHeader`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JitArrayStorage {
    /// The Array cell tag.
    pub type_tag: u8,
    /// Byte that reads zero while present dense slots have default own data
    /// semantics in private storage: an in-place write requires it zero.
    pub own_guard_byte: u32,
    /// Bit of that byte a read requires clear: storage shared with a literal
    /// boilerplate sets another bit, which only writes reject.
    pub own_exotic_bit: u32,
    /// Compressed exotic-sidecar handle: zero while the array has neither a
    /// custom prototype nor exotic own state, so that, while the realm's
    /// array-index accessor protector also holds, a store into a hole is an
    /// ordinary own addition.
    pub exotic_byte: u32,
    /// `u32` live dense length.
    pub length_byte: u32,
    /// `u32` dense capacity of the current slab.
    pub capacity_byte: u32,
    /// Maximum length a direct dense append may publish.
    pub max_dense_len: u32,
    /// `u32` logical `length` property.
    pub logical_length_byte: u32,
    /// Signed offset of the slab's own `u32` live length from the element base.
    pub slab_length_from_base: i32,
    /// Signed offset of the slab's `u32` dirty interval start from the element
    /// base: the interval holds the slots a remembered slab's next scavenge
    /// re-traces.
    pub slab_dirty_start_from_base: i32,
    /// Signed offset of the slab's `u32` exclusive dirty interval end from the
    /// element base.
    pub slab_dirty_end_from_base: i32,
    /// Signed offset of the slab's `GcHeader` from the element base.
    pub slab_header_from_base: i32,
    /// `u32` compressed handle of the element slab. Zero denotes no storage.
    pub slab_byte: u32,
    /// GC header word of a young tagged element slab with a zero size;
    /// generated code ORs the cell size in at
    /// [`JIT_GC_HEADER_SIZE_BYTES_OFFSET`].
    pub young_slab_header_word: u64,
    /// Largest capacity of a slab allocated young: a bigger cell is a large
    /// object.
    pub max_young_capacity: u32,
    /// Kind byte of tagged storage, whose holes are the hole sentinel.
    pub tagged_kind: u8,
    /// Kind byte of a hole-free Int32 prefix.
    pub packed_int32_kind: u8,
    /// Kind byte of raw Int32 storage with bitmap-selected holes.
    pub holey_int32_kind: u8,
    /// Numeric storage: the cached kind byte, its kinds and hole bitmap.
    pub numeric: JitHoleBitmap,
}

impl JitArrayStorage {
    /// Byte offset of the first element from a non-null slab's `GcHeader`.
    pub const DATA_BYTE: u32 = crate::array::elements::HEADER_FROM_DATA_BYTE.unsigned_abs();

    /// The VM's current Array layout.
    #[must_use]
    pub const fn current() -> Self {
        let header = std::mem::size_of::<otter_gc::GcHeader>() as u32;
        Self {
            type_tag: crate::array::ARRAY_BODY_TYPE_TAG,
            own_guard_byte: header + crate::array::ARRAY_BODY_DENSE_OWN_GUARD_OFFSET as u32,
            own_exotic_bit: crate::array::DENSE_OWN_GUARD_EXOTIC.trailing_zeros(),
            exotic_byte: header + crate::array::ARRAY_BODY_EXOTIC_OFFSET as u32,
            length_byte: header + crate::array::ARRAY_BODY_DENSE_LEN_OFFSET as u32,
            capacity_byte: header + crate::array::ARRAY_BODY_DENSE_CAP_OFFSET as u32,
            max_dense_len: crate::array::MAX_DENSE_INDEX as u32,
            logical_length_byte: header + crate::array::ARRAY_BODY_LENGTH_OFFSET as u32,
            slab_length_from_base: crate::array::elements::LENGTH_FROM_DATA_BYTE,
            slab_dirty_start_from_base: crate::array::elements::DIRTY_START_FROM_DATA_BYTE,
            slab_dirty_end_from_base: crate::array::elements::DIRTY_END_FROM_DATA_BYTE,
            slab_header_from_base: crate::array::elements::HEADER_FROM_DATA_BYTE,
            slab_byte: header + crate::array::ARRAY_BODY_SLAB_OFFSET as u32,
            young_slab_header_word: crate::array::elements::ELEMENT_SLAB_BODY_TYPE_TAG as u64
                | ((JIT_GC_YOUNG_FLAG as u64) << (8 * otter_gc::header::HEADER_FLAGS_BYTE_OFFSET)),
            max_young_capacity: ((otter_gc::page::LARGE_OBJECT_THRESHOLD
                - Self::DATA_BYTE as usize)
                / 8) as u32,
            tagged_kind: crate::array::DENSE_ELEMENT_KIND_TAGGED as u8,
            packed_int32_kind: crate::array::DENSE_ELEMENT_KIND_PACKED_INT32 as u8,
            holey_int32_kind: crate::array::DENSE_ELEMENT_KIND_HOLEY_INT32 as u8,
            numeric: JitHoleBitmap {
                capacity_byte: crate::array::elements::CAPACITY_FROM_DATA_BYTE,
                hole_count_byte: crate::array::elements::HOLE_COUNT_FROM_DATA_BYTE,
                storage_kind_byte: crate::array::elements::KIND_FROM_DATA_BYTE,
                kind_byte: header + crate::array::ARRAY_BODY_DENSE_KIND_OFFSET as u32,
                packed_kind: crate::array::DENSE_ELEMENT_KIND_PACKED_DOUBLE as u8,
                holey_kind: crate::array::DENSE_ELEMENT_KIND_HOLEY_DOUBLE as u8,
            },
        }
    }

    /// The same bitmap geometry, with the integer representation's kinds.
    #[must_use]
    pub const fn int32_holes(self) -> JitHoleBitmap {
        JitHoleBitmap {
            packed_kind: self.packed_int32_kind,
            holey_kind: self.holey_int32_kind,
            ..self.numeric
        }
    }
}

/// A typed view's storage as a generic keyed store reads it, whatever its
/// element kind. Offsets count from the view's `GcHeader`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JitTypedArrayStorage {
    /// The typed view cell tag.
    pub type_tag: u8,
    /// `u64` element count.
    pub length_byte: u32,
    /// Cached element base: non-null only for a view over a fixed-length
    /// local buffer, and trusted only while the isolate's detach protector
    /// holds.
    pub data_byte: u32,
}

impl JitTypedArrayStorage {
    /// Shift to extract the element kind from the checked view's map word.
    pub const KIND_SHIFT: u32 = otter_gc::cell_map::CellMap::VARIANT_SHIFT;

    /// The VM's current typed view layout.
    #[must_use]
    pub const fn current() -> Self {
        use crate::binary::typed_array as view;
        let header = std::mem::size_of::<otter_gc::GcHeader>() as u32;
        Self {
            type_tag: view::TYPED_ARRAY_BODY_TYPE_TAG,
            length_byte: header + view::TYPED_ARRAY_BODY_LENGTH_OFFSET as u32,
            data_byte: header + view::TYPED_ARRAY_BODY_DATA_OFFSET as u32,
        }
    }
}

/// The immutable layout proof of an indexed receiver.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum JitElementReceiver {
    /// No access was described.
    #[default]
    Unsupported,
    /// GC cell type, for ordinary arrays with mutable storage.
    Header(u8),
    /// Exact immutable value map, including a typed view's element kind.
    Map(u32),
}

impl JitElementReceiver {
    /// The one body-word comparison before reading any layout-specific fields.
    #[must_use]
    pub const fn guard(self) -> JitBodyGuard {
        match self {
            Self::Header(tag) => JitBodyGuard {
                byte: 0,
                width: JitGuardWidth::Byte,
                expect: tag as u32,
                mask: JitBodyGuard::WHOLE,
            },
            Self::Map(map) => JitBodyGuard {
                byte: JIT_MAP_WORD_BYTE,
                width: JitGuardWidth::Word32,
                expect: map,
                mask: JitBodyGuard::WHOLE,
            },
            Self::Unsupported => panic!("element receiver proof is absent"),
        }
    }
}

/// One receiver family's indexed-element storage, as the guard program reads it.
///
/// Every element-bearing body answers the same questions: how to prove its
/// layout, what instance state invalidates that layout, where its live element
/// count lives, where its element base lives, and how one element is stored —
/// so the address program is written once and the family is data.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JitElementAccess {
    /// The receiver's immutable layout comparison.
    pub receiver: JitElementReceiver,
    /// Instance state that must hold before the offsets below are trusted.
    /// Read in order; an absent entry ends the list.
    pub guards: [Option<JitBodyGuard>; 2],
    /// Byte offset of the VM-maintained live element count.
    pub length_byte: u32,
    /// Width of that count.
    pub length_width: JitGuardWidth,
    /// How to derive the element address. Recompute it from the rooted
    /// receiver after any collecting or reentrant operation.
    pub base: JitElementBase,
    /// How one element is stored.
    pub element: JitElementRepr,
    /// The side bitmap that marks holes in numeric storage, when the layout
    /// has one. A set bit is an absent element whatever the payload word
    /// holds.
    pub holes: Option<JitHoleBitmap>,
    /// The guards prove a plain Array with no exotic state, so an index its
    /// elements do not hold (a hole, or one past the length) is looked up
    /// only on the realm's %Array.prototype% and %Object.prototype%. While the
    /// array-index protector holds neither owns an index, and such a read is
    /// `undefined`.
    pub reads_absent: bool,
}

/// Numeric dense storage that may have holes: either numeric storage kind
/// applies, and a bitmap marks the holes, one bit per element, in `u64`
/// words that start right after the storage's `capacity` element words. A
/// packed prefix keeps every bit clear, so the one access serves both kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JitHoleBitmap {
    /// Signed byte offset, from the element base, of the storage's `u32`
    /// element capacity.
    pub capacity_byte: i32,
    /// Signed byte offset, from the element base, of the storage's `u32`
    /// count of set bits. Clearing the last one makes the storage packed.
    pub hole_count_byte: i32,
    /// Signed byte offset, from the element base, of the storage's own kind
    /// byte, which a packed transition rewrites with the receiver's.
    pub storage_kind_byte: i32,
    /// Byte offset, from the receiver's `GcHeader`, of its one-byte storage
    /// kind.
    pub kind_byte: u32,
    /// The kind byte of hole-free numeric storage.
    pub packed_kind: u8,
    /// The kind byte of numeric storage with holes.
    pub holey_kind: u8,
}

impl JitElementAccess {
    /// Whether a receiver proved to have this layout also has `wanted`'s:
    /// the same addressing, with every guard `wanted` needs implied by this
    /// one's guard in the same position. A write's proof serves a read.
    #[must_use]
    pub fn implies(&self, wanted: &Self) -> bool {
        self.addresses_like(wanted)
            && self
                .guards
                .iter()
                .zip(wanted.guards)
                .all(|(proved, wanted)| match (proved, wanted) {
                    (_, None) => true,
                    (Some(proved), Some(wanted)) => proved.implies(wanted),
                    (None, Some(_)) => false,
                })
    }

    /// Whether this layout reads its count and elements exactly as `wanted`
    /// does, whatever either one guards.
    #[must_use]
    pub fn addresses_like(&self, wanted: &Self) -> bool {
        Self {
            guards: wanted.guards,
            ..*self
        } == *wanted
    }

    /// Build the VM's complete packed-double own Array access program.
    /// A prototype-only sidecar is legal because every accessed slot is present.
    #[must_use]
    pub fn packed_double_array() -> Self {
        let header = std::mem::size_of::<otter_gc::GcHeader>() as u32;
        Self {
            receiver: JitElementReceiver::Header(crate::array::ARRAY_BODY_TYPE_TAG),
            guards: [
                Some(JitBodyGuard::clear(
                    header + crate::array::ARRAY_BODY_DENSE_OWN_GUARD_OFFSET as u32,
                    JitGuardWidth::Byte,
                )),
                Some(Self::packed_double_kind_guard(
                    header + crate::array::ARRAY_BODY_DENSE_KIND_OFFSET as u32,
                )),
            ],
            length_byte: header + crate::array::ARRAY_BODY_DENSE_LEN_OFFSET as u32,
            length_width: JitGuardWidth::Word32,
            base: JitElementBase::Slab {
                byte: header + crate::array::ARRAY_BODY_SLAB_OFFSET as u32,
            },
            element: JitElementRepr::Float64,
            holes: None,
            reads_absent: false,
        }
    }

    /// Build the exact body guard for the VM's packed-double array storage.
    ///
    /// The byte offset is snapshot data; the physical discriminant remains
    /// owned here instead of leaking the private storage enum to a backend.
    #[must_use]
    pub const fn packed_double_kind_guard(byte: u32) -> JitBodyGuard {
        JitBodyGuard {
            byte,
            width: JitGuardWidth::Byte,
            expect: crate::array::DENSE_ELEMENT_KIND_PACKED_DOUBLE,
            mask: JitBodyGuard::WHOLE,
        }
    }

    /// Whether this immutable guard program proves an Array whose complete
    /// live dense prefix has default own semantics and raw hole-free doubles.
    ///
    /// The physical discriminant remains VM-private; JIT backends consume the
    /// semantic layout through this snapshot-owned predicate.
    #[must_use]
    pub fn is_packed_double_array(&self) -> bool {
        let [Some(own), Some(kind)] = self.guards else {
            return false;
        };
        let header = std::mem::size_of::<otter_gc::GcHeader>() as u32;
        self.receiver == JitElementReceiver::Header(crate::array::ARRAY_BODY_TYPE_TAG)
            && self.element == JitElementRepr::Float64
            && matches!(
                self.base,
                JitElementBase::Slab { byte }
                    if byte == header + crate::array::ARRAY_BODY_SLAB_OFFSET as u32
            )
            && self.length_byte == header + crate::array::ARRAY_BODY_DENSE_LEN_OFFSET as u32
            && self.length_width == JitGuardWidth::Word32
            && own.byte == header + crate::array::ARRAY_BODY_DENSE_OWN_GUARD_OFFSET as u32
            && own.width == JitGuardWidth::Byte
            && own.expect == 0
            && own.mask == JitBodyGuard::WHOLE
            && kind.byte == header + crate::array::ARRAY_BODY_DENSE_KIND_OFFSET as u32
            && kind.width == JitGuardWidth::Byte
            && kind.expect == crate::array::DENSE_ELEMENT_KIND_PACKED_DOUBLE
    }
}

/// Collector header layout used by both native tiers. Inline checks identify
/// an old, unremembered parent of a nursery child or an old white child
/// during marking. The committed, non-collecting barrier owns the effects.
#[derive(Debug, Clone, Copy)]
pub struct JitGcBarrierLayout {
    /// `GcHeader` flag-byte offset from the header base
    /// (`HEADER_FLAGS_BYTE_OFFSET`).
    pub header_flags_byte: u32,
    /// Young-generation flag bit within the flag byte (`GENERATION_YOUNG_FLAG`).
    pub young_flag: u32,
    /// Already-in-the-remembered-set flag bit within the flag byte
    /// (`REMEMBERED_FLAG`). The generational barrier records a parent at most
    /// once per scavenge interval, so a set bit is the barrier's fast out.
    pub remembered_flag: u32,
    /// Mark-color bits within the flag byte (`MARK_COLOR_BITS`): while
    /// marking runs, only a child with none set, white, owes the insertion
    /// barrier's runtime call.
    pub mark_color_bits: u32,
}

impl JitGcBarrierLayout {
    /// Header geometry of the collector linked into this process.
    #[must_use]
    pub const fn current() -> Self {
        Self {
            header_flags_byte: otter_gc::header::HEADER_FLAGS_BYTE_OFFSET as u32,
            young_flag: otter_gc::header::GENERATION_YOUNG_FLAG as u32,
            remembered_flag: otter_gc::header::REMEMBERED_FLAG as u32,
            mark_color_bits: otter_gc::header::MARK_COLOR_BITS as u32,
        }
    }
}

/// Mutable JIT feedback overlay for one authoritative CodeBlock instruction.
#[derive(Debug, Clone)]
pub struct JitInstructionMetadata {
    // Number bits and their presence flag share the normal overlay padding.
    // Keeping the bits preserves all NaN payloads and negative zero.
    number_bits: u64,
    /// Dense instruction index into the owning compile snapshot's CodeBlock.
    pub(crate) instruction_index: u32,
    /// Cold serialized byte PC used by profiling and diagnostics.
    pub byte_pc: u32,
    /// `true` when this instruction is a named-property read of literal
    /// `"length"`. The emitter uses it to try the Array exotic length fast
    /// path before falling back to ordinary property semantics.
    pub load_array_length: bool,
    has_number: bool,
    /// Whether this call-family instruction reached semantic dispatch.
    ///
    /// Recording precedes callable and method-property resolution. `false`
    /// therefore proves a genuinely unattempted cold branch; a throwing,
    /// non-callable, static-native, or otherwise unsupported hot site reports
    /// `true` even when it has no compiler-native direct target.
    pub call_attempted: bool,
    /// Whether this named-property site reached semantic dispatch, independently
    /// of whether its receivers admit an attached CacheIR program.
    pub property_attempted: bool,
    /// Whether this `length` read has run and read only Arrays.
    pub length_reads_arrays_only: bool,
    /// Whether this `length` read has run and read only typed arrays.
    pub length_reads_typed_arrays_only: bool,
    /// Whether this `length` read has run and read only primitive strings.
    pub length_reads_strings_only: bool,
    /// Arithmetic representation observations frozen for this canonical PC.
    pub(crate) arith_feedback: ArithFeedback,
}

const _: () = assert!(std::mem::size_of::<JitInstructionMetadata>() == 24);

impl JitInstructionMetadata {
    pub(crate) fn without_feedback(instruction_index: u32, byte_pc: u32) -> Self {
        Self {
            number_bits: 0,
            instruction_index,
            byte_pc,
            load_array_length: false,
            has_number: false,
            call_attempted: false,
            property_attempted: false,
            length_reads_arrays_only: false,
            length_reads_typed_arrays_only: false,
            length_reads_strings_only: false,
            arith_feedback: ArithFeedback::default(),
        }
    }

    /// Exact constant of a resolved `LoadNumber` in its source module.
    pub fn load_number(&self) -> Option<f64> {
        self.has_number.then_some(f64::from_bits(self.number_bits))
    }

    pub(crate) fn set_number_constant(&mut self, bits: u64) {
        self.has_number = true;
        self.number_bits = bits;
    }
}

/// Transient backend-test instruction input.
///
/// This is consumed while building one authoritative [`CodeBlock`]; it is not
/// retained as an executable or frozen compatibility representation.
#[doc(hidden)]
#[derive(Debug, Clone)]
pub struct JitTestInstruction {
    pub(crate) op: Op,
    pub(crate) instruction_pc: u32,
    pub(crate) byte_pc: u32,
    pub(crate) operands: Vec<Operand>,
}

impl JitTestInstruction {
    /// Build transient input for a backend unit-test CodeBlock.
    #[must_use]
    pub fn new(op: Op, instruction_pc: u32, byte_pc: u32, operands: Vec<Operand>) -> Self {
        Self {
            op,
            instruction_pc,
            byte_pc,
            operands,
        }
    }
}

impl JitCompileSnapshot {
    /// The store program for this source's megamorphic site and proved shape.
    #[must_use]
    pub fn proved_store_program(&self, byte_pc: u32, shape: u32) -> Option<&JitCacheIrProgram> {
        let site = self
            .property_accesses
            .get(&byte_pc)
            .filter(|site| site.shared)?;
        self.proved_store_programs.get(&site.atom)?.get(&shape)
    }

    /// Install one exact-shape store program in a backend fixture.
    #[doc(hidden)]
    pub fn seed_proved_store_for_test(
        &mut self,
        atom: u32,
        shape: u32,
        program: JitCacheIrProgram,
    ) {
        std::sync::Arc::make_mut(&mut self.proved_store_programs)
            .entry(atom)
            .or_default()
            .insert(shape, program);
    }

    /// Named stores delegated to the shared table, with their source atom.
    pub(crate) fn shared_named_store_sites(
        &self,
    ) -> impl Iterator<Item = (&JitInstructionMetadata, &JitPropertyAccess)> {
        self.instructions.iter().filter_map(|instruction| {
            if instruction.op(&self.code_block) != otter_bytecode::Op::StoreProperty {
                return None;
            }
            self.property_accesses
                .get(&instruction.byte_pc)
                .filter(|site| site.shared)
                .map(|site| (instruction, site))
        })
    }

    /// Build a feedback-free snapshot for backend lowering tests.
    ///
    /// Production compilation always starts at
    /// [`CodeBlock::jit_compile_snapshot`]. This fixture still creates one
    /// authoritative `CodeBlock`; its dynamic overlay addresses the same dense
    /// instruction slice by index.
    #[must_use]
    pub fn without_feedback(
        function_id: u32,
        param_count: u16,
        register_count: u16,
        instructions: Vec<JitTestInstruction>,
    ) -> Self {
        Self::without_feedback_with_handlers(
            function_id,
            param_count,
            register_count,
            instructions,
            &[],
        )
    }

    /// [`Self::without_feedback`] for a body with an exception handler
    /// table.
    #[must_use]
    pub fn without_feedback_with_handlers(
        function_id: u32,
        param_count: u16,
        register_count: u16,
        instructions: Vec<JitTestInstruction>,
        handlers: &[otter_bytecode::ExceptionHandler],
    ) -> Self {
        let code_block = CodeBlock::jit_test_stub(
            function_id,
            param_count,
            register_count,
            &instructions,
            handlers,
        );
        let instructions = code_block
            .code
            .iter()
            .enumerate()
            .map(|(index, _)| {
                JitInstructionMetadata::without_feedback(
                    index as u32,
                    code_block
                        .instruction_byte_pc(index)
                        .expect("test CodeBlock metadata matches instructions"),
                )
            })
            .collect();
        Self {
            code_block,
            derived_constructor: false,
            literal_allocations: JitLiteralAllocationPlans::default(),
            cage_base: 0,
            backedge_fuel_cell: 0,
            unit_string_table: 0,
            typeof_string_table: 0,
            array_layout: JitArrayLayout::default(),
            typed_array_length: JitTypedArrayLengthLayout::default(),
            element_accesses: rustc_hash::FxHashMap::default(),
            string_element_sites: rustc_hash::FxHashSet::default(),
            keyed_accesses: rustc_hash::FxHashMap::default(),
            symbol_layout: JitSymbolLayout::current(),
            array_iteration: None,
            unseen_element_sites: rustc_hash::FxHashSet::default(),
            out_of_bounds_element_sites: rustc_hash::FxHashSet::default(),
            string_layout: JitStringLayout::default(),
            object_shape_byte: 0,
            exotic_dictionary_layout_byte: 0,
            exotic_instance_root_byte: 0,
            field_layout: crate::object::FieldLayout::current(),
            shape_property_count_byte: 0,
            shape_lookup: Default::default(),
            object_exotic_handle_byte: 0,
            gc_barrier: JitGcBarrierLayout::current(),
            shape_prototype_byte: 0,
            shape_stable_byte: 0,
            shape_field_type_byte: 0,
            shape_watched_byte: 0,
            dependency_flag: crate::code_dependencies::DependencyFlag::new(),
            shape_id_byte: 0,
            field_types: rustc_hash::FxHashMap::default(),
            stable_shapes: rustc_hash::FxHashSet::default(),
            left_shapes: rustc_hash::FxHashSet::default(),
            shape_state_byte: 0,
            shape_inline_capacity_byte: 0,
            closure_call_layout: JitClosureCallLayout::default(),
            class_constructor_layout: JitClassConstructorLayout::default(),
            constructor_layout: JitConstructorLayout::default(),
            primitive_cell_type_tags: [0; 3],
            global_lexical_value_byte: 0,
            context_layout: JitContextLayout::current(),
            closure_constants: Vec::new(),
            unique_closure_context: None,
            collection_layout: JitCollectionLayout::default(),
            native_call_layout: JitNativeCallLayout::default(),
            array_buffer_detach_protected: false,
            array_index_push_protected: false,
            instructions,
            has_live_feedback: false,
            literal_cells: rustc_hash::FxHashMap::default(),
            native_calls: rustc_hash::FxHashMap::default(),
            direct_callees: rustc_hash::FxHashMap::default(),
            direct_constructs: rustc_hash::FxHashMap::default(),
            method_targets: rustc_hash::FxHashMap::default(),
            inline_callees: rustc_hash::FxHashMap::default(),
            deferred_inline_sites: Default::default(),
            invokes: 0.0,
            inline_frequency: None,
            guarded_method_calls: rustc_hash::FxHashMap::default(),
            function_prototype_calls: rustc_hash::FxHashMap::default(),
            instanceof_cells: rustc_hash::FxHashMap::default(),
            array_instanceof: None,
            forward_apply_native_ref: None,
            property_programs: rustc_hash::FxHashMap::default(),
            proved_store_programs: Default::default(),
            own_receiver_plan: None,
            property_action_cache: None,
            property_accesses: rustc_hash::FxHashMap::default(),
            element_ic_slots: rustc_hash::FxHashMap::default(),
            binding_hit_proofs: rustc_hash::FxHashMap::default(),
            closure_allocations: rustc_hash::FxHashMap::default(),
            optimized_exit_reasons: std::collections::BTreeMap::new(),
            feedback_exits: std::collections::BTreeSet::new(),
            parameter_widening: Box::default(),
            safepoints: rustc_hash::FxHashMap::default(),
        }
    }

    /// Arithmetic feedback frozen for one canonical instruction PC.
    #[must_use]
    pub fn feedback_at(&self, instruction_pc: u32) -> ArithFeedback {
        self.instructions
            .get(instruction_pc as usize)
            .map_or_else(ArithFeedback::default, |instruction| {
                instruction.arith_feedback
            })
    }

    /// Address of the CodeBlock-owned byte Template updates with observed
    /// numeric representations. The CodeBlock retained by native code owns
    /// the address for the entire lifetime of the relocation.
    pub fn arith_feedback_address(&self, pc: u32) -> Option<u64> {
        if !self.has_live_feedback {
            return None;
        }
        self.code_block
            .feedback_at(pc as usize)
            .map(crate::feedback::InstructionFeedback::arith_cell_address)
    }

    /// Address of the CodeBlock-owned, opcode-selected execution counter.
    pub fn call_execution_address(&self, pc: u32) -> Option<u64> {
        if !self.has_live_feedback {
            return None;
        }
        self.code_block.call_execution_address(pc as usize)
    }

    /// Seed a constant normally resolved from the verified source module.
    #[doc(hidden)]
    pub fn seed_number_constant_for_test(&mut self, pc: u32, value: f64) {
        self.instructions[pc as usize].set_number_constant(value.to_bits());
    }

    /// Seed arithmetic feedback in a backend test snapshot.
    ///
    /// This only changes the immutable test overlay; production snapshots are
    /// populated from their owning `CodeBlock` feedback cells.
    #[doc(hidden)]
    pub fn seed_arith_feedback_for_test(&mut self, instruction_pc: u32, feedback: ArithFeedback) {
        self.instructions
            .get_mut(instruction_pc as usize)
            .expect("test feedback PC belongs to the snapshot")
            .arith_feedback = feedback;
    }

    /// Install source descriptors in a backend-test snapshot.
    #[doc(hidden)]
    pub fn seed_scopes_for_test(&mut self, scopes: Vec<otter_bytecode::ScopeDescriptor>) {
        let code = std::sync::Arc::get_mut(&mut self.code_block)
            .expect("backend test snapshot uniquely owns its CodeBlock");
        code.scopes = scopes.into_iter().map(std::sync::Arc::from).collect();
    }

    /// Set compiler-owned argument mapping in a backend-test snapshot.
    #[doc(hidden)]
    pub fn seed_argument_bindings_for_test(
        &mut self,
        kind: otter_bytecode::ArgumentsObjectKind,
        bindings: &[(u16, otter_bytecode::ArgumentBindingStorage)],
    ) {
        let code = std::sync::Arc::get_mut(&mut self.code_block)
            .expect("backend test snapshot uniquely owns its CodeBlock");
        code.arguments_object_kind = kind;
        code.seed_argument_bindings_for_test(bindings);
    }

    /// Mark one backend-test call site as previously attempted.
    ///
    /// Production snapshots obtain this fact from their owning CodeBlock's
    /// dense feedback cell.
    #[doc(hidden)]
    pub fn seed_call_attempted_for_test(&mut self, instruction_pc: u32) {
        self.instructions
            .get_mut(instruction_pc as usize)
            .expect("test feedback PC belongs to the snapshot")
            .call_attempted = true;
    }

    /// Mark one backend-test property site as previously attempted.
    /// Production snapshots read the CodeBlock-owned property's lifecycle state.
    #[doc(hidden)]
    pub fn seed_property_attempted_for_test(&mut self, instruction_pc: u32) {
        self.instructions
            .get_mut(instruction_pc as usize)
            .expect("test feedback PC belongs to the snapshot")
            .property_attempted = true;
    }
}

impl JitInstructionMetadata {
    /// Resolve this overlay entry against its authoritative CodeBlock.
    #[must_use]
    pub fn resolve<'a>(&self, code_block: &'a CodeBlock) -> CodeBlockInstruction<'a> {
        code_block
            .instr_at_index(self.instruction_index as usize)
            .expect("JIT metadata instruction index belongs to its CodeBlock")
    }

    /// Arithmetic feedback recorded for this instruction.
    ///
    /// Read per instruction rather than per compile snapshot: a spliced callee
    /// carries its own overlay, and a snapshot-wide lookup would read the root
    /// body's cell for it.
    #[must_use]
    pub fn arith_feedback(&self) -> ArithFeedback {
        self.arith_feedback
    }

    /// Fold an earlier optimized generation's exit at this instruction into
    /// its baked feedback, so lowering speculates no narrower than the exit
    /// already refuted.
    pub fn note_optimized_exit(&mut self) {
        self.arith_feedback = self.arith_feedback.after_optimized_exit();
    }

    /// Opcode from the authoritative CodeBlock instruction.
    #[must_use]
    pub fn op(&self, code_block: &CodeBlock) -> Op {
        code_block.op(self.resolve(code_block))
    }

    /// Canonical instruction PC from the authoritative CodeBlock instruction.
    #[must_use]
    pub fn instruction_pc(&self, code_block: &CodeBlock) -> u32 {
        self.resolve(code_block).instruction_pc
    }

    /// Cold serialized byte PC retained by the immutable compile snapshot.
    #[must_use]
    pub const fn byte_pc(&self) -> u32 {
        self.byte_pc
    }

    /// Dense property IC site from the authoritative CodeBlock instruction.
    #[must_use]
    pub fn property_ic_site(&self, code_block: &CodeBlock) -> Option<usize> {
        self.resolve(code_block).property_ic_site()
    }

    /// Decode one schema-typed operand from the authoritative CodeBlock.
    #[must_use]
    pub fn operand(&self, code_block: &CodeBlock, index: usize) -> Option<Operand> {
        code_block.operand(self.resolve(code_block), index)
    }

    /// Decode one constant-pool index operand.
    #[must_use]
    pub fn const_index(&self, code_block: &CodeBlock, index: usize) -> Option<u32> {
        code_block.const_index(self.resolve(code_block), index)
    }

    /// Decode one signed immediate operand.
    #[must_use]
    pub fn imm32(&self, code_block: &CodeBlock, index: usize) -> Option<i32> {
        code_block.imm32(self.resolve(code_block), index)
    }

    /// Borrow all schema-typed operands from the authoritative CodeBlock.
    #[must_use]
    pub fn operand_view<'a>(&self, code_block: &'a CodeBlock) -> crate::OperandView<'a> {
        code_block.operand_view(self.resolve(code_block))
    }
}

/// Receiver family observed at one indexed-element site.
///
/// Ordinary arrays are split by their live dense-storage representation. A
/// representation transition is therefore the same material feedback change
/// as switching between an Array and a TypedArray: generated code either
/// proves the exact current layout or leaves through its pre-effect deopt.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum JitElementFamily {
    /// Nothing observed yet, or a receiver no instance describes.
    #[default]
    Unseen,
    /// Ordinary dense arrays whose slots contain boxed [`Value`] words.
    DenseTagged,
    /// Ordinary dense arrays whose complete live prefix contains raw Int32s.
    DenseInt32,
    /// Raw Int32 elements with absent slots in a side bitmap. Also admits
    /// hole-free integer arrays.
    DenseHoleyInt32,
    /// Ordinary dense arrays whose complete live prefix contains raw `f64`s.
    DenseFloat64,
    /// Ordinary dense arrays of raw `f64`s, some of them with holes selected
    /// by a side bitmap. Covers [`Self::DenseFloat64`] receivers as well.
    DenseHoleyFloat64,
    /// Fixed-length typed views of exactly this element kind. BigInt and
    /// Float16 views are recorded as [`Self::Generic`].
    Typed(crate::binary::TypedArrayKind),
    /// An indexed access to a primitive String.
    String,
    /// More than one family, or one no instance describes.
    Generic,
}

/// VM-owned runtime state retained behind [`crate::native_abi::VmThread`]
/// while compiled code can re-enter the VM for typed runtime operations such
/// as closure allocation.
///
/// # Invariants
/// - Pointers are valid only for the duration of one
///   [`JitFunctionCode::run_entry`] call; the JIT must not retain them.
/// - The VM guarantees no live `&mut` aliases these pointers for
///   the call's duration (it forms them from its own borrows and does not touch
///   those borrows until the call returns).
#[repr(C, align(8))]
#[derive(Clone, Copy)]
pub struct VmRuntimeActivation {
    /// Owning interpreter.
    pub(crate) vm: *mut crate::Interpreter,
    /// Active stable-address frame stack.
    pub(crate) stack: *mut crate::ActivationStack,
    /// Optional admitted source context; native-only turns have no bytecode chunk.
    pub(crate) context: *const crate::ExecutionContext,
}

impl VmRuntimeActivation {
    /// Publish one synchronous compiled activation from live VM borrows.
    pub(crate) fn new(
        vm: &mut crate::Interpreter,
        stack: &mut crate::ActivationStack,
        context: Option<&crate::ExecutionContext>,
    ) -> Self {
        Self {
            vm,
            stack,
            context: context.map_or(std::ptr::null(), std::ptr::from_ref),
        }
    }

    /// Owning interpreter address. Dereferencing requires the activation's
    /// dynamic non-aliasing contract.
    #[must_use]
    pub const fn vm_ptr(self) -> *mut crate::Interpreter {
        self.vm
    }

    /// Active stable-address frame-stack address.
    #[must_use]
    pub const fn stack_ptr(self) -> *mut crate::ActivationStack {
        self.stack
    }

    /// Execution context that owns `function_id`. Chunk-local constants,
    /// code and resolutions of a published frame resolve through its owner,
    /// never through the entry's ambient context, which may name another chunk.
    ///
    /// # Safety
    /// The activation retains its optional admitted context throughout the
    /// returned borrow. `vm` is this activation's existing mutator reborrow.
    #[must_use]
    pub unsafe fn owner_context(
        &self,
        vm: &crate::Interpreter,
        function_id: u32,
    ) -> Option<std::borrow::Cow<'_, crate::ExecutionContext>> {
        // SAFETY: the caller retains this admission for the activation borrow.
        let admitted = unsafe { self.context.as_ref() };
        vm.entry_owner(admitted, function_id).ok()
    }

    /// Current VM-owned execution context for this dynamic entry.
    /// Dereferencing requires the activation's exclusive-mutator contract.
    #[doc(hidden)]
    pub fn execution_context_ptr(&self) -> *mut crate::native_abi::JitCtx {
        unsafe { self.stack.as_ref() }
            .map_or(std::ptr::null_mut(), |stack| stack.execution_context())
    }

    #[cfg(test)]
    pub(crate) const fn for_test(vm: *mut crate::Interpreter) -> Self {
        Self {
            vm,
            stack: std::ptr::null_mut(),
            context: std::ptr::null(),
        }
    }
}

const _: [(); 24] = [(); std::mem::size_of::<VmRuntimeActivation>()];
const _: [(); 8] = [(); std::mem::align_of::<VmRuntimeActivation>()];
const _: [(); 0] = [(); std::mem::offset_of!(VmRuntimeActivation, vm)];
const _: [(); 8] = [(); std::mem::offset_of!(VmRuntimeActivation, stack)];
const _: [(); 16] = [(); std::mem::offset_of!(VmRuntimeActivation, context)];

/// Lifetime optimizing exit evidence for one source site.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct JitExitProfile {
    /// Cold policy carried by the generated exit.
    pub action: crate::native_abi::ExitAction,
    /// Exits observed across generations until the owning chunk is evicted.
    pub count: u32,
    /// For a shape-guard exit at a named property site, the receiver
    /// programs its inline cache held when the exit was taken
    /// ([`crate::executable::CodeBlock::property_site_population`]). A cache
    /// that has grown since describes the receiver that left, so the site
    /// speculates again; an unchanged one cannot, so the site stays generic.
    pub feedback_population: Option<u32>,
}

/// Type-erased compiled-code handle owned by the JIT implementation.
///
/// The JIT implementation owns executable memory and the unsafe ABI calls. The
/// VM still needs raw entry metadata for compiled-to-compiled direct branches:
/// emitted callers branch to an already-installed callee through its guarded
/// entry cell.
pub trait JitFunctionCode: std::fmt::Debug + Send + Sync {
    /// Source cell debited by this generation's deferred inline sites.
    fn inline_call_budget(&self) -> Option<&crate::native_abi::SourceWork> {
        None
    }

    /// Immutable metadata for this installed code object.
    fn metadata(&self) -> crate::native_abi::CodeObjectMetadata;

    /// Native activation kind published for this tier.
    fn native_frame_kind(&self) -> NativeFrameKind {
        NativeFrameKind::Baseline
    }

    /// Entry of this generation in the JavaScript call ABI, which builds,
    /// publishes and retires the function's own frame; see
    /// [`crate::native_abi::CodeEntryCell::entry_addr`]. `None` for a body
    /// entered only over an interpreter frame.
    fn call_entry_addr(&self) -> Option<usize> {
        None
    }

    /// Call entry for a caller that proved the receiver an Object; see
    /// [`crate::native_abi::CodeEntryCell::receiver_entry_addr`]. A body
    /// without a receiver test enters at its call entry.
    fn receiver_entry_addr(&self) -> Option<usize> {
        self.call_entry_addr()
    }

    /// Immutable isolate-state dependencies declared by this code object.
    ///
    /// Implementations that record dependencies own the backing slice for the
    /// code object's lifetime and set `metadata().dependency_count` to the
    /// exact slice length. Baseline/template code uses the empty default.
    fn dependencies(&self) -> &[crate::native_abi::CodeDependency] {
        &[]
    }

    /// The flag this code tests before relying on its shape-fact
    /// dependencies; required when it declares any.
    fn dependency_flag(&self) -> Option<&std::sync::Arc<crate::code_dependencies::DependencyFlag>> {
        None
    }

    /// Source functions whose bodies were actually spliced into this code.
    /// The immutable list is sorted, unique, and excludes this code's own
    /// function. It covers bodies with no exits or safepoints. Ordinary
    /// function-cell call targets do not belong here: their tier is selected
    /// independently on each entry.
    fn spliced_functions(&self) -> &[u32] {
        &[]
    }

    /// Base address of the complete executable mapping, retained by this owner.
    /// It is distinct from a tier or call entry address inside that mapping.
    fn native_code_address(&self) -> Option<u64> {
        None
    }

    /// `(address, length, name)` of every shared routine this code calls
    /// that has been placed, for naming them to profilers.
    fn routine_symbols(&self) -> Vec<(u64, usize, &'static str)> {
        Vec::new()
    }

    /// Make these instructions safe to run on the calling thread. Code a
    /// compiler thread finished is prepared on the isolate thread before it
    /// is installed.
    fn prepare_for_execution(&self) {}

    /// Exact sorted associations of real machine returns to source/root records.
    fn return_sites(&self) -> &[crate::native_abi::SafepointEntry] {
        &[]
    }

    /// Size in bytes of the complete finalized native code mapping.
    fn code_len(&self) -> usize;

    /// Total bytes this installed code object retains: the executable
    /// mapping plus owned metadata, safepoint records, IC cells, operand
    /// tables, and deopt maps. The isolate registry charges this amount to
    /// `GeneratedCodeBytes` at installation and releases it at retirement.
    /// The default covers the executable mapping only; tiers with owned
    /// side tables override it with their exact retained sum.
    fn retained_bytes(&self) -> u64 {
        self.code_len() as u64
    }

    /// `true` when this code was compiled with unsupported opcodes emitted as
    /// bail-to-interpreter, making it sound to enter only at a supported loop
    /// header via OSR (not at function entry). The function-entry tier-up path
    /// skips such code; loop OSR uses it. Default `false`.
    fn osr_only(&self) -> bool {
        false
    }

    /// Entry continuing an already published interpreter frame at PC zero
    /// (`JitEntry`): the function-entry tier transfer.
    ///
    /// The pointer is owned by this code object and remains valid while the
    /// object is installed in the VM JIT code table.
    fn entry_addr(&self) -> Option<usize> {
        None
    }

    /// Number of safepoints owned by this installed code object.
    fn safepoint_count(&self) -> u32 {
        0
    }

    /// Resolve one code-object-owned safepoint record by dense id.
    ///
    /// The returned reference is owned by this code object; the isolate code
    /// registry keeps the object alive while any native frame can name it.
    fn safepoint_record(
        &self,
        _safepoint_id: crate::native_abi::SafepointId,
    ) -> Option<&crate::native_abi::SafepointRecord> {
        None
    }

    /// Address of the generated OSR entry for this logical loop header.
    ///
    /// The common trampoline enters it over the published frame after the
    /// interpreter has returned. The code object owns no execution stack.
    fn osr_entry_addr(&self, _logical_pc: u32) -> Option<usize> {
        None
    }

    /// The single loop header admitted by an optimizing OSR compilation.
    /// Deferred body inlining retains this entry in the replacement.
    fn optimized_osr_header(&self) -> Option<u32> {
        None
    }

    /// Whether an optimizing generation can enter this loop header.
    fn enters_optimized_osr_header(&self, logical_pc: u32) -> bool {
        self.native_frame_kind() == NativeFrameKind::Optimizing
            && self.osr_entry_addr(logical_pc).is_some()
    }

    /// Observe a validated compiled completion without VM allocation or reentry.
    ///
    /// Cold compiler measurement uses this scalar notification; production
    /// code objects require no completion bookkeeping here.
    fn note_completion(&self, _status: NativeResultStatus) {}
}

/// On-demand snapshot of executable code retained by one interpreter.
///
/// Code objects are deduplicated by allocation identity across the canonical
/// shared Template cache, the separate optimizing cache, and auxiliary
/// direct-call caches. `code_bytes` sums finalized native buffer lengths, not Rust metadata
/// or page-rounding overhead.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JitCodeResidency {
    /// Queued, active, or finished compilations not yet acknowledged by the
    /// isolate. Their roots/source leases are retained independently of code.
    pub pending_compilations: usize,
    /// Installed optimizing-tier entry bodies.
    pub installed_optimized_bodies: u64,
    /// Canonical Template bodies eligible for ordinary function entry.
    pub installed_entry_bodies: u64,
    /// Canonical Template bodies selected by at least one OSR header. A shared
    /// entry-capable body contributes to both category counts but only once to
    /// `unique_code_objects` and `code_bytes`.
    pub installed_osr_bodies: u64,
    /// Unique executable code objects reachable from all runtime caches.
    pub unique_code_objects: u64,
    /// Sum of finalized executable buffer lengths.
    pub code_bytes: u64,
}

/// Owned cold snapshot of one isolate-local JIT code generation.
///
/// A retired generation remains visible as long as its permanent entry-cell
/// tombstone exists. `dependencies` is `None` only after executable metadata
/// has retired; a registered generation with no dependencies reports
/// `Some(Vec::new())`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JitCodeGenerationSnapshot {
    /// Immutable isolate-local code-object identity.
    pub code_object_id: u64,
    /// Bytecode function implemented by this generation.
    pub function_id: u32,
    /// Native tier that emitted the generation.
    pub tier: NativeFrameKind,
    /// Current executable lifecycle, including retained retired tombstones.
    pub lifecycle: CodeLifetimeState,
    /// Whether the stable entry cell still accepts new leases.
    pub linked: bool,
    /// Whether the permanent function entry cell currently selects this exact
    /// generation. A linked fallback tier can be Installed without being the
    /// current function-cell destination.
    pub current_entry: bool,
    /// Actual private-JavaScript call entry relative to this retained native
    /// mapping, checked against its physical byte length. `None` means there
    /// is no in-mapping call entry or the mapping has retired. This describes
    /// emitted capability independently of the compile trigger and linkage.
    pub call_entry_offset: Option<u32>,
    /// Published native frames executing this generation plus explicit
    /// entry leases.
    pub active_count: u32,
    /// Formal parameter count frozen into the entry cell.
    pub param_count: u16,
    /// Initialized tagged register-window length.
    pub register_count: u16,
    /// Template generated native entries observed for this exact generation.
    /// The Graph backend omits entry accounting, so zero does not prove that
    /// an optimizing generation never ran. Ordinary VM/OSR entries are also
    /// outside this generated-call counter.
    pub generated_entries: u64,
    /// Recorded Template generated entries minus their cold deopts.
    /// Graph generations report zero because their entries are uncounted.
    pub generated_returns: u64,
    /// Generated entries that cold-deoptimized.
    pub generated_deopts: u64,
    /// Exact validity dependencies while executable metadata remains
    /// registered; `None` denotes a retired tombstone.
    pub dependencies: Option<Vec<CodeDependency>>,
}

/// Result of a JIT compile attempt.
#[derive(Debug, Clone)]
pub enum JitCompileStatus {
    /// The request was cancelled before publication. This is transient and
    /// must never enter the unsupported-function or resource-refusal caches.
    Cancelled,
    /// Executable memory or the current target backend is unavailable; the VM
    /// should silently continue in the interpreter.
    Unavailable,
    /// Function is not yet in the baseline-supported opcode subset.
    Unsupported {
        /// Short diagnostic for internal tracing and tests.
        reason: String,
    },
    /// Function compiled successfully.
    Compiled {
        /// Type-erased native-code handle.
        code: Arc<dyn JitFunctionCode>,
        /// Sorted unique stable identity-cell addresses required by emitted
        /// code or its finalized validity dependencies. This transient proof
        /// selects the prepared cell owners at installation; it is independent
        /// of optional artifacts and is not retained on the installed code.
        required_cells: Box<[u64]>,
        /// Optional owned debug sidecar returned independently of installed
        /// executable code.
        artifact: Option<Box<crate::jit_artifact::JitArtifactBundle>>,
        /// Opt-in compiler-emitted events describing actual backend choices.
        diagnostics: Box<[crate::jit_debug::JitCompilerDiagnostic]>,
        /// Number of lowered IR operations presented to native emission.
        ir_node_count: u64,
    },
}

/// Compile-time error from the JIT implementation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JitCompileError {
    /// Human-readable internal diagnostic.
    pub message: String,
}

/// One typed machine entry supplied during explicit JIT installation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JitRuntimeStubBinding {
    /// VM-owned dense descriptor id.
    pub id: crate::native_abi::RuntimeStubId,
    /// Descriptor signature family compiled at the call site.
    pub signature: crate::native_abi::RuntimeStubSignature,
    /// Nonzero machine entry address.
    pub entry_addr: usize,
}

impl JitCompileError {
    /// Construct an internal compile error.
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl std::fmt::Display for JitCompileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for JitCompileError {}

/// Runtime-installed JIT compiler hook.
///
/// `otter-runtime` wires an implementation from `otter-jit`; `otter-vm` only
/// owns this trait object and supplies owned compile-input DTOs.
pub trait JitCompilerHook: Send + Sync {
    /// Whether this hook exposes an optimizing tier in addition to its baseline
    /// compiler. The VM checks this before collecting feedback snapshots or
    /// running promotion policy. Hooks overriding
    /// [`Self::compile_optimized_function`] must also return `true` here.
    fn optimizing_tier_enabled(&self) -> bool {
        false
    }

    /// JIT-owned runtime transitions installed once into the target VM.
    fn runtime_stub_bindings(&self) -> Vec<JitRuntimeStubBinding> {
        Vec::new()
    }

    /// Attempt to compile one function snapshot.
    ///
    /// Returning [`JitCompileStatus::Unavailable`] or
    /// [`JitCompileStatus::Unsupported`] must leave execution semantics
    /// unchanged: the VM falls back to the interpreter without surfacing a JS
    /// error.
    fn compile_function(
        &self,
        request: JitCompileRequest,
    ) -> Result<JitCompileStatus, JitCompileError>;

    /// Attempt the narrow optimizing tier before template compilation.
    ///
    /// Hooks that provide only a baseline compiler keep the default and leave
    /// execution on their existing tier without changing semantics.
    fn compile_optimized_function(
        &self,
        _request: JitCompileRequest,
    ) -> Result<JitCompileStatus, JitCompileError> {
        Ok(JitCompileStatus::Unavailable)
    }
}

#[cfg(test)]
mod layout_tests {
    use super::*;

    /// Every cell a program can hold as a value declares its map word, so a
    /// shape check that loads one word and compares never mistakes another
    /// cell for an object. Only these bodies never reach generated shape
    /// checks: collector-side tables, slabs and records, plus the contexts,
    /// eval extensions, accessor pairs and upvalues the VM wraps in values
    /// that no property access receives.
    #[test]
    fn value_cells_declare_their_map_word() {
        use otter_gc::cell_map::MapWord;
        let internal =
            [
                crate::upvalue::UPVALUE_CELL_TYPE_TAG,
                crate::generator::PARKED_FRAME_BODY_TYPE_TAG,
                crate::context::CONTEXT_BODY_TYPE_TAG,
                crate::eval_env::EVAL_EXTENSION_BODY_TYPE_TAG,
                crate::object::ACCESSOR_CELL_TYPE_TAG,
                crate::closure_construct::CLOSURE_RARE_BODY_TYPE_TAG,
                crate::proxy::PRIVATE_SLOTS_BODY_TYPE_TAG,
                crate::collections::MAP_TABLE_BODY_TYPE_TAG,
                crate::collections::SET_TABLE_BODY_TYPE_TAG,
                crate::object::EXOTIC_SLOTS_TYPE_TAG,
                crate::object::DICT_KEYS_BODY_TYPE_TAG,
                crate::object::SLOT_META_BODY_TYPE_TAG,
                crate::constructor_layout::CONSTRUCTOR_LAYOUT_BODY_TYPE_TAG,
                crate::array::elements::ELEMENT_SLAB_BODY_TYPE_TAG,
                crate::regexp::REGEXP_PATTERN_TYPE_TAG,
                <crate::object::ShapeBody as otter_gc::SafeTraceable>::TYPE_TAG,
                <crate::object::slot_slab::SlotSlabBody as otter_gc::SafeTraceable>::TYPE_TAG,
                <crate::value_slab::ValueSlabBody as otter_gc::SafeTraceable>::TYPE_TAG,
                <crate::array::ArrayExoticSlots as otter_gc::SafeTraceable>::TYPE_TAG,
                <crate::object::shape_keys::ShapeKeysBody as otter_gc::SafeTraceable>::TYPE_TAG,
                <crate::object::symbol_table::SymbolPropsBody as otter_gc::SafeTraceable>::TYPE_TAG,
                <crate::collections::weak_table::WeakTableBody<
                    crate::collections::weak_table::MapKind,
                > as otter_gc::SafeTraceable>::TYPE_TAG,
                <crate::collections::weak_table::WeakTableBody<
                    crate::collections::weak_table::SetKind,
                > as otter_gc::SafeTraceable>::TYPE_TAG,
            ];
        let mut heap = otter_gc::GcHeap::new().expect("heap");
        crate::object::register_gc_traceables(&mut heap);
        let table = heap.trace_table();
        for tag in 0..=u8::MAX {
            let Some(name) = table.name(tag) else {
                continue;
            };
            let declared = table.map_word(tag);
            if tag == crate::object::OBJECT_BODY_TYPE_TAG {
                assert_eq!(declared, MapWord::Shape);
            } else if tag == crate::binary::TYPED_ARRAY_BODY_TYPE_TAG {
                for kind in 0..=crate::binary::TypedArrayKind::Float16 as u32 {
                    let kind = crate::binary::TypedArrayKind::from_u32(kind).unwrap();
                    let map = kind.cell_map().word();
                    assert!(declared.holds(map), "{kind:?} needs a map word");
                    assert!(!MapWord::Shape.holds(map));
                    assert_eq!(kind.cell_map().variant(), kind as u32);
                    assert!(
                        (0..=u8::MAX)
                            .all(|other| other == tag || !MapWord::of_type(other).holds(map))
                    );
                }
            } else if internal.contains(&tag) {
                assert_eq!(declared, MapWord::Internal, "{name}");
            } else {
                assert_eq!(declared, MapWord::of_type(tag), "{name} needs a map word");
            }
        }
    }

    #[test]
    fn array_whole_lookup_has_one_complete_aligned_null_word() {
        let guard = crate::method_ops::array_named_lookup_guard();
        assert_eq!(guard.width, JitGuardWidth::Word64);
        assert_eq!(guard.expect, 0);
        assert!(guard.byte.is_multiple_of(8));
        assert_eq!(guard.byte + 4, JitArrayLayout::current().expando_byte);
        assert_eq!(std::mem::size_of::<crate::array::ArrayBody>(), 32);
        assert_eq!(std::mem::align_of::<crate::array::ArrayBody>(), 8);
        assert_eq!(JitEmptyArrayAllocationPlan::default().cell_bytes, 40);
        let header = otter_gc::header::HEADER_SIZE;
        assert_eq!(header + crate::array::ARRAY_BODY_LENGTH_OFFSET, 12);
        assert_eq!(header + crate::array::ARRAY_BODY_EXOTIC_OFFSET, 16);
        assert_eq!(header + crate::array::ARRAY_BODY_EXPANDO_OFFSET, 20);
        assert_eq!(header + crate::array::ARRAY_BODY_SLAB_OFFSET, 24);
        assert_eq!(header + crate::array::ARRAY_BODY_DENSE_LEN_OFFSET, 28);
        assert_eq!(header + crate::array::ARRAY_BODY_DENSE_CAP_OFFSET, 32);
        assert_eq!(header + crate::array::ARRAY_BODY_DENSE_KIND_OFFSET, 36);
        assert_eq!(header + crate::array::ARRAY_BODY_DENSE_OWN_GUARD_OFFSET, 37);
        assert_eq!(JitArrayStorage::current().exotic_byte, guard.byte);
        assert_eq!(JitArrayStorage::DATA_BYTE, 32);
        assert_eq!(JitArrayStorage::current().slab_byte, 24);
        assert_eq!(
            JitElementAccess::packed_double_array().base,
            JitElementBase::Slab { byte: 24 }
        );
        let proof = JitIntrinsicPrototype {
            type_tag: crate::array::ARRAY_BODY_TYPE_TAG,
            guard: Some(guard),
            proto_offset: 128,
            active_realm: None,
        };
        assert!(proof.is_generated_receiver());
        for guard in [
            None,
            Some(JitBodyGuard {
                width: JitGuardWidth::Word32,
                ..guard
            }),
            Some(JitBodyGuard {
                byte: guard.byte + 4,
                ..guard
            }),
            Some(JitBodyGuard { expect: 1, ..guard }),
        ] {
            assert!(!JitIntrinsicPrototype { guard, ..proof }.is_generated_receiver());
        }
    }

    #[test]
    fn body_slots_admit_only_the_declared_regexp_last_index() {
        let load = crate::method_ops::regexp_last_index_slot(false);
        let store = crate::method_ops::regexp_last_index_slot(true);
        let header = otter_gc::header::HEADER_SIZE as u32;
        assert_eq!(
            load.byte,
            header + crate::regexp::REGEXP_BODY_LAST_INDEX_OFFSET as u32
        );
        assert!(load.byte.is_multiple_of(8));
        assert!(load.is_generated(false) && store.is_generated(true));
        // A write without the writable guard, or a read that demands one,
        // is not the declared access.
        assert!(!load.is_generated(true) && !store.is_generated(false));
        assert!(
            !JitBodySlot {
                byte: load.byte + 8,
                ..load
            }
            .is_generated(false)
        );
        assert!(
            !JitBodySlot {
                type_tag: crate::closure::JS_CLOSURE_BODY_TYPE_TAG,
                ..load
            }
            .is_generated(false)
        );
    }

    #[test]
    fn closure_call_layout_has_stable_c_field_offsets() {
        assert_eq!(std::mem::size_of::<JitClosureCallLayout>(), 60);
        assert_eq!(std::mem::align_of::<JitClosureCallLayout>(), 4);
        let fields = [
            std::mem::offset_of!(JitClosureCallLayout, function_id_byte),
            std::mem::offset_of!(JitClosureCallLayout, flags_byte),
            std::mem::offset_of!(JitClosureCallLayout, context_byte),
            std::mem::offset_of!(JitClosureCallLayout, bound_this_byte),
            std::mem::offset_of!(JitClosureCallLayout, bound_new_target_byte),
            std::mem::offset_of!(JitClosureCallLayout, bound_this_flag),
            std::mem::offset_of!(JitClosureCallLayout, bound_new_target_flag),
            std::mem::offset_of!(JitClosureCallLayout, runtime_setup_flags),
            std::mem::offset_of!(JitClosureCallLayout, rare_byte),
            std::mem::offset_of!(JitClosureCallLayout, own_props_byte),
            std::mem::offset_of!(JitClosureCallLayout, prototype_byte),
            std::mem::offset_of!(JitClosureCallLayout, constructor_layouts_byte),
            std::mem::offset_of!(JitClosureCallLayout, prototype_ordinary_byte),
            std::mem::offset_of!(JitClosureCallLayout, instanceof_cached_byte),
        ];
        assert_eq!(
            fields,
            [0, 4, 8, 12, 16, 20, 24, 28, 32, 36, 40, 44, 48, 52]
        );
    }

    #[test]
    fn context_layout_names_header_relative_words() {
        let layout = JitContextLayout::current();
        let header = otter_gc::header::HEADER_SIZE as u32;
        assert_eq!(layout.type_tag, crate::context::CONTEXT_BODY_TYPE_TAG);
        assert_eq!(layout.scope_function_id_byte, header);
        assert_eq!(layout.scope_index_byte, header + 4);
        assert_eq!(layout.slot_count_byte, header + 6);
        assert_eq!(layout.parent_byte, header + 8);
        assert_eq!(layout.watch_byte, header + 16);
        assert_eq!(layout.slots_byte, header + 24);
    }

    #[test]
    fn runtime_activation_contains_only_execution_services() {
        assert_eq!(std::mem::size_of::<VmRuntimeActivation>(), 24);
        assert_eq!(std::mem::align_of::<VmRuntimeActivation>(), 8);
        assert_eq!(std::mem::offset_of!(VmRuntimeActivation, context), 16);
    }
}
