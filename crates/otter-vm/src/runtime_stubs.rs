//! VM-native runtime stub entrypoints and the isolate-owned entry table.
//!
//! These functions are the machine-callable implementation layer behind
//! [`crate::native_abi`] descriptors. The interpreter calls them directly and
//! generated code calls the same entrypoints, resolved by descriptor id at
//! compile time.
//!
//! # Contents
//! - Leaf/no-allocation collection probes for `Map.get`, `Map.has`, and
//!   `Set.has`.
//! - Isolate-aware property membership on arrays and ordinary objects.
//! - Guarded boxed-value leaves for numeric bootstrap natives, including the
//!   primitive `parseInt` decimal parsing and int32 identity.
//! - Unboxed binary64 math and scalar-conversion leaves for typed numeric
//!   machine code.
//! - Allocating collection, string-concat, and length-array entries.
//! - Non-allocating defining-field observation shared by generated stores.
//! - JIT transition-binding validation against the static descriptor inventory.
//!
//! # Invariants
//! - Value-family arguments are boxed [`crate::Value`] raw ABI bits; typed
//!   numeric leaves use the platform's unboxed floating-point ABI.
//! - Machine and Rust-facing helpers use the same two-register
//!   [`crate::native_abi::NativeResultPair`]; no unpacked result DTO exists.
//! - Signature families are never mixed behind one untyped address array.
//! - `LeafNoAlloc` stubs must not allocate, trigger GC, call JS, flatten
//!   strings, or retain unrooted inputs. Explicitly mutating leaves perform
//!   their own barriers; scalar constructor feedback reuses admitted cells.
//! - `Alloc` stubs must publish their current safepoint roots before any
//!   allocation and must not hold untracked raw `Value` bits across GC.
//! - Once the callable is proven, dense Array method bodies check indexed
//!   state only; named expando storage cannot alter those indexed effects.
//!
//! # See also
//! - [`crate::native_abi`]
//! - [`crate::method_ops`]

use crate::native_abi::{
    CodeRegistryView, NO_SAFEPOINT, NativeResultDomain, NativeResultPair, RuntimeStubAllocContext,
    RuntimeStubDescriptor, RuntimeStubId, STUB_ARRAY_CONSTRUCT_ALLOC, STUB_ARRAY_POP_LEAF,
    STUB_ARRAY_PUSH_ALLOC, STUB_ARRAY_PUSH_LEAF, STUB_ARRAY_SHIFT_LEAF, STUB_ARRAY_UNSHIFT_ALLOC,
    STUB_BIGINT_BINARY_ALLOC, STUB_COLLECTION_MAP_DELETE_ALLOC, STUB_COLLECTION_MAP_GET_ALLOC,
    STUB_COLLECTION_MAP_GET_LEAF, STUB_COLLECTION_MAP_HAS_ALLOC, STUB_COLLECTION_MAP_HAS_LEAF,
    STUB_COLLECTION_MAP_SET_ALLOC, STUB_COLLECTION_MAP_SET_MUTATING, STUB_COLLECTION_SET_ADD_ALLOC,
    STUB_COLLECTION_SET_DELETE_ALLOC, STUB_COLLECTION_SET_HAS_ALLOC, STUB_COLLECTION_SET_HAS_LEAF,
    STUB_COPY_CONTEXT_ALLOC, STUB_CREATE_CONTEXT_ALLOC, STUB_INSTANCEOF_LEAF,
    STUB_JIT_MAKE_CLOSURE, STUB_JIT_MAKE_FN, STUB_KEYED_NAMED_LOAD_LEAF, STUB_MATH_ABS_LEAF,
    STUB_MATH_ATAN_LEAF, STUB_MATH_ATAN2_LEAF, STUB_MATH_CEIL_LEAF, STUB_MATH_COS_LEAF,
    STUB_MATH_EXP_LEAF, STUB_MATH_FLOOR_LEAF, STUB_MATH_IMUL_LEAF, STUB_MATH_LOG_LEAF,
    STUB_MATH_MAX_LEAF, STUB_MATH_MIN_LEAF, STUB_MATH_POW_LEAF, STUB_MATH_ROUND_LEAF,
    STUB_MATH_SIN_LEAF, STUB_MATH_SQRT_LEAF, STUB_MATH_TAN_LEAF, STUB_MATH_TRUNC_LEAF,
    STUB_NUMBER_POW_F64_LEAF, STUB_NUMBER_REM_F64_LEAF, STUB_NUMBER_REM_LEAF,
    STUB_NUMBER_TO_INT32_F64_LEAF, STUB_PARSE_INT_LEAF, STUB_REST_ARRAY_ALLOC, STUB_STRICT_EQ_LEAF,
    STUB_STRING_CHAR_CODE_AT_LEAF, STUB_STRING_CODE_POINT_AT_LEAF, STUB_STRING_CONCAT_ALLOC,
    STUB_STRING_ENDS_WITH_LEAF, STUB_STRING_INCLUDES_LEAF, STUB_STRING_INDEX_OF_LEAF,
    STUB_STRING_KEY_ATOM_LEAF, STUB_STRING_STARTS_WITH_LEAF, STUB_TO_BOOLEAN_LEAF,
    STUB_TYPEOF_TEST_LEAF, SafepointId, SafepointRecord, validate_stub_descriptor,
};
use crate::{Interpreter, Value, collections};
use std::cell::UnsafeCell;

mod spread;

/// Two-argument leaf/no-allocation runtime stub ABI.
///
/// The heap pointer is opaque to generated code. It must name the current
/// isolate heap and must remain valid for the duration of the call. The callee
/// must not allocate, trigger GC, or retain the pointer. The result is the
/// two-register [`NativeResultPair`] encoding, so generated code never
/// needs a memory-returned record for a leaf probe.
pub type LeafNoAllocStub2Fn = extern "C" fn(*const otter_gc::GcHeap, u64, u64) -> NativeResultPair;

/// Callable leaf/no-allocation stub entry with its ABI descriptor.
#[derive(Clone, Copy)]
pub struct LeafNoAllocStub2 {
    /// Passive descriptor shared with profiler/JIT metadata.
    pub descriptor: RuntimeStubDescriptor,
    /// Machine-callable Rust entrypoint with the descriptor's fixed ABI shape.
    pub entry: LeafNoAllocStub2Fn,
}

impl LeafNoAllocStub2 {
    /// `true` when descriptor metadata matches this callable ABI shape.
    #[must_use]
    pub const fn is_valid(self) -> bool {
        validate_stub_descriptor(self.descriptor, NO_SAFEPOINT)
            && self.descriptor.argument_count == 2
    }

    /// Raw native entry address for generated code.
    #[must_use]
    pub fn entry_addr(self) -> usize {
        self.entry as usize
    }

    /// Invoke this entry with raw ABI bits.
    #[must_use]
    pub fn invoke_raw(
        self,
        heap: *const otter_gc::GcHeap,
        a0_bits: u64,
        a1_bits: u64,
    ) -> NativeResultPair {
        (self.entry)(heap, a0_bits, a1_bits)
    }
}

/// Read-only actual-family admission through the existing boxed leaf ABI.
/// The private numeric result is borrowed until the no-GC ticket publication.
pub const CONSTRUCTOR_RECEIVER_PROBE: LeafNoAllocStub2 = LeafNoAllocStub2 {
    descriptor: crate::native_abi::STUB_CONSTRUCTOR_RECEIVER_PROBE,
    entry: crate::constructor_layout::constructor_receiver_probe,
};

/// Pure two-argument unboxed binary64 runtime stub ABI.
pub type Float64LeafStub2Fn = extern "C" fn(f64, f64) -> f64;

/// Pure unboxed `Math` method ABI: the method's `MathMethod` discriminant and
/// up to two operands.
pub type Float64MathLeafStubFn = extern "C" fn(u32, f64, f64) -> f64;

/// Callable unboxed `Math` leaf with its shared ABI descriptor.
#[derive(Clone, Copy)]
pub struct Float64MathLeafStub {
    /// Passive descriptor shared with profiler/JIT metadata.
    pub descriptor: RuntimeStubDescriptor,
    /// Machine-callable entrypoint: the method in the first integer argument
    /// register, the operands and result in FP registers.
    pub entry: Float64MathLeafStubFn,
}

impl Float64MathLeafStub {
    /// `true` when descriptor metadata matches this callable ABI shape.
    #[must_use]
    pub const fn is_valid(self) -> bool {
        validate_stub_descriptor(self.descriptor, NO_SAFEPOINT)
            && self.descriptor.argument_count == 3
    }

    /// Raw native entry address for generated code.
    #[must_use]
    pub fn entry_addr(self) -> usize {
        self.entry as usize
    }

    /// Invoke the typed leaf without boxing or a status channel.
    #[must_use]
    pub fn invoke(
        self,
        method: otter_bytecode::method_id::MathMethod,
        left: f64,
        right: f64,
    ) -> f64 {
        (self.entry)(method.as_u32(), left, right)
    }
}

/// Callable unboxed binary64 leaf with its shared ABI descriptor.
#[derive(Clone, Copy)]
pub struct Float64LeafStub2 {
    /// Passive descriptor shared with profiler/JIT metadata.
    pub descriptor: RuntimeStubDescriptor,
    /// Machine-callable entrypoint using FP argument and result registers.
    pub entry: Float64LeafStub2Fn,
}

impl Float64LeafStub2 {
    /// `true` when descriptor metadata matches this callable ABI shape.
    #[must_use]
    pub const fn is_valid(self) -> bool {
        validate_stub_descriptor(self.descriptor, NO_SAFEPOINT)
            && self.descriptor.argument_count == 2
    }

    /// Raw native entry address for generated code.
    #[must_use]
    pub fn entry_addr(self) -> usize {
        self.entry as usize
    }

    /// Invoke the typed leaf without boxing or a status channel.
    #[must_use]
    pub fn invoke(self, left: f64, right: f64) -> f64 {
        (self.entry)(left, right)
    }
}

/// Pure one-argument binary64-to-word runtime stub ABI.
pub type Float64ToWordLeafStub1Fn = extern "C" fn(f64) -> u64;

/// Callable binary64-to-word leaf with its shared ABI descriptor.
#[derive(Clone, Copy)]
pub struct Float64ToWordLeafStub1 {
    /// Passive descriptor shared with profiler/JIT metadata.
    pub descriptor: RuntimeStubDescriptor,
    /// Machine-callable entrypoint using one FP argument and one word result.
    pub entry: Float64ToWordLeafStub1Fn,
}

impl Float64ToWordLeafStub1 {
    /// `true` when descriptor metadata matches this callable ABI shape.
    #[must_use]
    pub const fn is_valid(self) -> bool {
        validate_stub_descriptor(self.descriptor, NO_SAFEPOINT)
            && self.descriptor.argument_count == 1
    }

    /// Raw native entry address for generated code.
    #[must_use]
    pub fn entry_addr(self) -> usize {
        self.entry as usize
    }

    /// Invoke the typed conversion without boxing or a status channel.
    #[must_use]
    pub fn invoke(self, value: f64) -> u64 {
        (self.entry)(value)
    }
}

/// Two-argument mutating leaf runtime stub ABI.
///
/// Identical to [`LeafNoAllocStub2Fn`] with a mutable heap: the entry rewrites
/// GC-managed state in place and runs any required write barrier, but still
/// must not allocate, trigger collection, or re-enter JS, so the call site
/// publishes no safepoint and no rooting packet.
pub type MutatingLeafStub2Fn = extern "C" fn(*mut otter_gc::GcHeap, u64, u64) -> NativeResultPair;

/// Callable mutating-leaf stub entry with its ABI descriptor.
#[derive(Clone, Copy)]
pub struct MutatingLeafStub2 {
    /// Passive descriptor shared with profiler/JIT metadata.
    pub descriptor: RuntimeStubDescriptor,
    /// Machine-callable Rust entrypoint with the descriptor's fixed ABI shape.
    pub entry: MutatingLeafStub2Fn,
}

impl MutatingLeafStub2 {
    /// `true` when descriptor metadata matches this callable ABI shape.
    #[must_use]
    pub const fn is_valid(self) -> bool {
        validate_stub_descriptor(self.descriptor, NO_SAFEPOINT)
            && self.descriptor.argument_count == 2
    }

    /// Raw native entry address for generated code.
    #[must_use]
    pub fn entry_addr(self) -> usize {
        self.entry as usize
    }

    /// Invoke this entry with raw ABI bits.
    #[must_use]
    pub fn invoke_raw(
        self,
        heap: *mut otter_gc::GcHeap,
        a0_bits: u64,
        a1_bits: u64,
    ) -> NativeResultPair {
        (self.entry)(heap, a0_bits, a1_bits)
    }
}

/// Two-argument isolate leaf runtime stub ABI.
///
/// [`LeafNoAllocStub2Fn`] handed the published [`crate::native_abi::VmThread`]
/// instead of the heap: the entry reaches the isolate state beside the heap
/// through the thread's runtime activation. It may carve cells the nursery
/// buffer already holds and never collects, throws or reenters JavaScript;
/// a miss precedes every effect.
pub type IsolateLeafStub2Fn =
    extern "C" fn(*const crate::native_abi::VmThread, u64, u64) -> NativeResultPair;

/// Callable isolate-leaf stub entry with its ABI descriptor.
#[derive(Clone, Copy)]
pub struct IsolateLeafStub2 {
    /// Passive descriptor shared with profiler/JIT metadata.
    pub descriptor: RuntimeStubDescriptor,
    /// Machine-callable Rust entrypoint with the descriptor's fixed ABI shape.
    pub entry: IsolateLeafStub2Fn,
}

impl IsolateLeafStub2 {
    /// `true` when descriptor metadata matches this callable ABI shape.
    #[must_use]
    pub const fn is_valid(self) -> bool {
        validate_stub_descriptor(self.descriptor, NO_SAFEPOINT)
            && self.descriptor.argument_count == 2
            && matches!(
                self.descriptor.signature,
                crate::native_abi::RuntimeStubSignature::IsolateLeafValue2
            )
    }

    /// Raw native entry address for generated code.
    #[must_use]
    pub fn entry_addr(self) -> usize {
        self.entry as usize
    }
}

/// Resolve an isolate leaf entry by descriptor id.
#[must_use]
pub const fn isolate_leaf_stub2_by_id(id: RuntimeStubId) -> Option<IsolateLeafStub2> {
    if id == crate::native_abi::STUB_REGEXP_EXEC_LEAF.id {
        return Some(REGEXP_EXEC_LEAF);
    }
    if id == crate::native_abi::STUB_REGEXP_TEST_LEAF.id {
        return Some(REGEXP_TEST_LEAF);
    }
    if id == crate::native_abi::STUB_REGEXP_CAPTURE_LENGTH_SUM.id {
        return Some(REGEXP_CAPTURE_LENGTH_SUM);
    }
    if id == crate::native_abi::STUB_REGEXP_DELETE_LENGTH.id {
        return Some(REGEXP_DELETE_LENGTH);
    }
    if id == STUB_INSTANCEOF_LEAF.id {
        return Some(INSTANCEOF_LEAF);
    }
    if id == HAS_PROPERTY_LEAF.descriptor.id {
        return Some(HAS_PROPERTY_LEAF);
    }
    None
}

/// `receiver.exec(subject)` in the isolate, without a frame.
pub const REGEXP_EXEC_LEAF: IsolateLeafStub2 = IsolateLeafStub2 {
    descriptor: crate::native_abi::STUB_REGEXP_EXEC_LEAF,
    entry: regexp_exec_leaf,
};

/// `receiver.test(subject)` in the isolate, without a frame.
pub const REGEXP_TEST_LEAF: IsolateLeafStub2 = IsolateLeafStub2 {
    descriptor: crate::native_abi::STUB_REGEXP_TEST_LEAF,
    entry: regexp_test_leaf,
};

/// An original exec whose only result use sums the capture lengths.
pub const REGEXP_CAPTURE_LENGTH_SUM: IsolateLeafStub2 = IsolateLeafStub2 {
    descriptor: crate::native_abi::STUB_REGEXP_CAPTURE_LENGTH_SUM,
    entry: regexp_capture_length_sum,
};

/// A proved empty-string replacement whose only result use reads its length.
pub const REGEXP_DELETE_LENGTH: IsolateLeafStub2 = IsolateLeafStub2 {
    descriptor: crate::native_abi::STUB_REGEXP_DELETE_LENGTH,
    entry: regexp_delete_length,
};

/// The interpreter the thread's runtime activation publishes, while one is.
/// Leaf callers pass the live thread record of the calling compiled
/// activation, whose runtime context is published for its dynamic extent;
/// the activation's interpreter is exclusive for the duration of the leaf,
/// which binds no runtime call.
fn thread_interpreter(
    thread: *const crate::native_abi::VmThread,
) -> Option<&'static mut Interpreter> {
    if thread.is_null() {
        return None;
    }
    // SAFETY: as [`heap_mut`], for the thread record and the activation it
    // names.
    unsafe {
        let activation = (*thread).runtime_context as *const crate::jit::VmRuntimeActivation;
        if activation.is_null() {
            return None;
        }
        (*activation).vm.as_mut()
    }
}

/// Leaf `%RegExp.prototype.exec%`: the complete method for a RegExp whose
/// `lastIndex` is a plain non-negative int32 and a contiguous string, its
/// match array carved from the ready nursery buffer. Any other operand, a
/// cold layout or buffer without room, and `hasIndices` or named groups
/// miss before committing the match.
#[must_use]
pub extern "C" fn regexp_exec_leaf(
    thread: *const crate::native_abi::VmThread,
    receiver_bits: u64,
    subject_bits: u64,
) -> NativeResultPair {
    let Some(vm) = thread_interpreter(thread) else {
        return NativeResultPair::miss();
    };
    match crate::regexp_fast::exec_leaf::<false, false>(
        vm,
        Value::from_abi_bits(receiver_bits),
        Value::from_abi_bits(subject_bits),
    ) {
        Some(value) => NativeResultPair::success(value),
        None => NativeResultPair::miss(),
    }
}

/// Leaf `%RegExp.prototype.test%`: [`regexp_exec_leaf`] reporting only a
/// hit, for a receiver whose protocol is the built-in one.
#[must_use]
pub extern "C" fn regexp_test_leaf(
    thread: *const crate::native_abi::VmThread,
    receiver_bits: u64,
    subject_bits: u64,
) -> NativeResultPair {
    let Some(vm) = thread_interpreter(thread) else {
        return NativeResultPair::miss();
    };
    match crate::regexp_fast::exec_leaf::<true, false>(
        vm,
        Value::from_abi_bits(receiver_bits),
        Value::from_abi_bits(subject_bits),
    ) {
        Some(value) => NativeResultPair::success(value),
        None => NativeResultPair::miss(),
    }
}

/// The original RegExp exec, reduced to the checked UTF-16 lengths of all
/// its participating groups, including the full match. A miss yields zero.
/// A declined probe leaves the original source call to the interpreter.
#[must_use]
pub extern "C" fn regexp_capture_length_sum(
    thread: *const crate::native_abi::VmThread,
    receiver_bits: u64,
    subject_bits: u64,
) -> NativeResultPair {
    let Some(vm) = thread_interpreter(thread) else {
        return NativeResultPair::miss();
    };
    match crate::regexp_fast::exec_leaf::<false, true>(
        vm,
        Value::from_abi_bits(receiver_bits),
        Value::from_abi_bits(subject_bits),
    ) {
        Some(value) => NativeResultPair::success(value),
        None => NativeResultPair::miss(),
    }
}

/// A frame-free RegExp replacement that publishes only the resulting length.
pub extern "C" fn regexp_delete_length(
    thread: *const crate::native_abi::VmThread,
    receiver_bits: u64,
    subject_bits: u64,
) -> NativeResultPair {
    let Some(vm) = thread_interpreter(thread) else {
        return NativeResultPair::miss();
    };
    crate::regexp_fast::delete_length_leaf(
        vm,
        Value::from_abi_bits(receiver_bits),
        Value::from_abi_bits(subject_bits),
    )
    .map_or_else(NativeResultPair::miss, NativeResultPair::success)
}

/// Three-argument mutating leaf runtime stub ABI.
///
/// [`MutatingLeafStub2Fn`] with one more operand word, for an in-place write
/// whose receiver and two arguments do not fit two words. The same rules
/// apply: rewrite GC-managed state in place, run every required write barrier,
/// and never allocate, collect, or re-enter JS, so the call site publishes no
/// safepoint and no rooting packet.
pub type MutatingLeafStub3Fn =
    extern "C" fn(*mut otter_gc::GcHeap, u64, u64, u64) -> NativeResultPair;

/// Callable three-argument mutating-leaf stub entry with its ABI descriptor.
#[derive(Clone, Copy)]
pub struct MutatingLeafStub3 {
    /// Passive descriptor shared with profiler/JIT metadata.
    pub descriptor: RuntimeStubDescriptor,
    /// Machine-callable Rust entrypoint with the descriptor's fixed ABI shape.
    pub entry: MutatingLeafStub3Fn,
}

impl MutatingLeafStub3 {
    /// `true` when descriptor metadata matches this callable ABI shape.
    #[must_use]
    pub const fn is_valid(self) -> bool {
        validate_stub_descriptor(self.descriptor, NO_SAFEPOINT)
            && self.descriptor.argument_count == 3
    }

    /// Raw native entry address for generated code.
    #[must_use]
    pub fn entry_addr(self) -> usize {
        self.entry as usize
    }

    /// Invoke this entry with raw ABI bits.
    #[must_use]
    pub fn invoke_raw(
        self,
        heap: *mut otter_gc::GcHeap,
        a0_bits: u64,
        a1_bits: u64,
        a2_bits: u64,
    ) -> NativeResultPair {
        (self.entry)(heap, a0_bits, a1_bits, a2_bits)
    }
}

/// Machine-callable fixed-value allocating runtime stub entry shape.
///
/// Generated code supplies the VM-native allocation/rooting context separately
/// from the raw `Value` arguments:
/// `(alloc_ctx, safepoint_id, receiver_bits, arg0_bits, arg1_bits)`.
/// `safepoint_id` must identify a precise map for the current call site.
pub type AllocValueStubFn =
    extern "C" fn(*mut RuntimeStubAllocContext, SafepointId, u64, u64, u64) -> NativeResultPair;

/// Fixed-value allocating runtime stub ABI record.
///
/// Generated code supplies the VM-native allocation/rooting context separately
/// from the raw `Value` arguments:
/// `(alloc_ctx, safepoint_id, receiver_bits, arg0_bits, arg1_bits)`.
/// `safepoint_id` must identify a precise map for the current call site.
#[derive(Clone, Copy)]
pub struct AllocValueStub {
    /// Passive descriptor shared with profiler/JIT metadata.
    pub descriptor: RuntimeStubDescriptor,
    /// Machine-callable Rust entrypoint once a concrete stub has a proven
    /// safepoint/rooting implementation.
    pub entry: Option<AllocValueStubFn>,
}

impl AllocValueStub {
    /// `true` when descriptor metadata matches this callable ABI shape for a
    /// concrete allocating call site.
    #[must_use]
    pub const fn is_valid_for_safepoint(self, safepoint: SafepointId) -> bool {
        validate_stub_descriptor(self.descriptor, safepoint) && self.descriptor.argument_count == 3
    }

    /// Whether this ABI record currently has executable machine-call code.
    #[must_use]
    pub const fn has_entry(self) -> bool {
        self.entry.is_some()
    }

    /// Raw native entry address for generated code.
    #[must_use]
    pub fn entry_addr(self) -> Option<usize> {
        self.entry.map(|entry| entry as usize)
    }

    /// Invoke this entry with raw ABI bits when executable code is installed.
    #[must_use]
    pub fn invoke_raw(
        self,
        ctx: *mut RuntimeStubAllocContext,
        safepoint: SafepointId,
        recv_bits: u64,
        arg0_bits: u64,
        arg1_bits: u64,
    ) -> Option<NativeResultPair> {
        self.entry
            .map(|entry| entry(ctx, safepoint, recv_bits, arg0_bits, arg1_bits))
    }
}

/// Validation failure for publishing an allocating-stub safepoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AllocSafepointRootError {
    /// Allocating stubs must name a concrete safepoint.
    NoSafepoint,
    /// The context packet does not include a safepoint-record table.
    MissingSafepointRecords,
    /// The supplied safepoint id is not present in the context table.
    UnknownSafepoint {
        /// Requested safepoint id.
        id: SafepointId,
    },
    /// No current frame is published.
    MissingFrame,
    /// A safepoint names a native spill-slot root but the packet exposes no
    /// spill/save-area window.
    MissingSpillSlots,
    /// A spill-slot root points outside the context packet's spill window.
    SpillSlotOutOfBounds {
        /// Safepoint spill-slot index.
        index: u16,
        /// Spill-slot count supplied by the context packet.
        spill_slot_count: u16,
    },
}

/// Resolve an allocating-stub safepoint through the active code registry.
///
/// # Safety
///
/// The thread, code-registry view, resolver context, and returned record must
/// remain alive for the duration of the allocating stub call.
pub unsafe fn alloc_safepoint_record(
    ctx: &RuntimeStubAllocContext,
    safepoint: SafepointId,
) -> Result<&SafepointRecord, AllocSafepointRootError> {
    if safepoint == NO_SAFEPOINT || safepoint != ctx.safepoint_id {
        return Err(AllocSafepointRootError::NoSafepoint);
    }
    if !ctx.has_safepoint_records() {
        return Err(AllocSafepointRootError::MissingSafepointRecords);
    }
    // SAFETY: guaranteed by the caller's published-thread contract.
    let thread = unsafe { &*ctx.thread };
    if thread.code_registry == 0 {
        return Err(AllocSafepointRootError::MissingSafepointRecords);
    }
    // SAFETY: the thread publishes a live CodeRegistryView for this entry.
    let registry = unsafe { *(thread.code_registry as *const CodeRegistryView) };
    // SAFETY: the registry publisher retains its resolver and records for the
    // native entry's dynamic extent.
    let Some(record) = (unsafe { registry.resolve(ctx.code_object_id(), safepoint) }) else {
        return Err(AllocSafepointRootError::UnknownSafepoint { id: safepoint });
    };
    // SAFETY: resolver contract above.
    Ok(unsafe { &*record })
}

/// Validate that `safepoint` can be published from `ctx`'s native spill
/// window.
///
/// Every allocating-stub packet requires a published frame, whose canonical
/// window the collector traces itself. A record names only initialized
/// canonical homes in the packet's rewriteable spill window. Raw register
/// roots remain invalid because the collector cannot rewrite a live register
/// directly.
pub fn validate_alloc_safepoint_frame_roots(
    ctx: &RuntimeStubAllocContext,
    safepoint: &SafepointRecord,
) -> Result<(), AllocSafepointRootError> {
    if safepoint.id == NO_SAFEPOINT {
        return Err(AllocSafepointRootError::NoSafepoint);
    }
    let frame = ctx.current_frame();
    if frame.is_null() {
        return Err(AllocSafepointRootError::MissingFrame);
    }
    let end = safepoint.spill_roots.end();
    if end != 0 {
        if !ctx.has_spill_slots() {
            return Err(AllocSafepointRootError::MissingSpillSlots);
        }
        if end > usize::from(ctx.spill_slot_count) {
            return Err(AllocSafepointRootError::SpillSlotOutOfBounds {
                index: (end - 1) as u16,
                spill_slot_count: ctx.spill_slot_count,
            });
        }
    }
    Ok(())
}

/// Root publisher for an allocating runtime-stub safepoint backed by frame or
/// native spill slots.
///
/// This type is the VM-native equivalent of the ad hoc native-call root scopes:
/// it exposes each frame or spill slot named by a [`SafepointRecord`] to the
/// moving collector, so a GC can both trace and rewrite those slots while an
/// `Alloc` stub is executing. The record is resolved only when a collection
/// actually visits the roots, as a stack walk would: a stub call that does not
/// collect never looks its safepoint up.
pub struct AllocSafepointFrameRoots<'a> {
    ctx: &'a RuntimeStubAllocContext,
    safepoint: SafepointId,
}

impl<'a> AllocSafepointFrameRoots<'a> {
    /// Build a root publisher for the packet's current safepoint.
    ///
    /// # Safety
    ///
    /// `ctx` must retain its published current frame and every writable frame
    /// or spill window named by the record for the entire root registration.
    pub unsafe fn new(
        ctx: &'a RuntimeStubAllocContext,
        safepoint: SafepointId,
    ) -> Result<Self, AllocSafepointRootError> {
        if safepoint == NO_SAFEPOINT || safepoint != ctx.safepoint_id {
            return Err(AllocSafepointRootError::NoSafepoint);
        }
        if !ctx.has_safepoint_records() {
            return Err(AllocSafepointRootError::MissingSafepointRecords);
        }
        // Each encoder publishes the exact window named by its record: frame
        // slots for baseline, initialized canonical spill homes for Graph. The
        // release path trusts that compiler contract. Diagnose a debug failure
        // with one validation walk and the actual published source/window shape.
        #[cfg(debug_assertions)]
        {
            // SAFETY: forwarded from this constructor's caller.
            let record = unsafe { alloc_safepoint_record(ctx, safepoint) };
            let validation =
                record.and_then(|record| validate_alloc_safepoint_frame_roots(ctx, record));
            // SAFETY: this constructor requires a live thread-published frame;
            // a null frame remains observable as None for failure diagnostics.
            let frame = unsafe { ctx.current_frame().as_ref() };
            debug_assert!(
                validation.is_ok(),
                "allocation safepoint roots: {validation:?}; safepoint={safepoint}; frame={:?}; spill_present={}; spill_count={}",
                frame.map(|frame| (
                    frame.header.function_id,
                    frame.header.pc,
                    frame.header.kind,
                    frame.header.register_count,
                    frame.register_base() != 0,
                    frame.call_site,
                )),
                !ctx.spill_slots.is_null(),
                ctx.spill_slot_count,
            );
        }
        Ok(Self { ctx, safepoint })
    }

    /// Safepoint id being published.
    #[must_use]
    pub fn safepoint_id(&self) -> SafepointId {
        self.safepoint
    }
}

impl otter_gc::ExtraRootSource for AllocSafepointFrameRoots<'_> {
    fn visit_extra_roots(
        &self,
        _roots: otter_gc::RootSet,
        visitor: &mut dyn FnMut(*mut otter_gc::raw::RawGc),
    ) {
        // SAFETY: the constructor's contract keeps the packet's frame and
        // registry published while this source is registered.
        let record = unsafe { alloc_safepoint_record(self.ctx, self.safepoint) }
            .expect("a published allocation safepoint names its compiled record");
        for slot in record.spill_roots.iter() {
            debug_assert!(slot < self.ctx.spill_slot_count);
            // SAFETY: the compiler names only initialized slots of the spill
            // window, which callers keep alive and writable while this root
            // source is registered. A moving collector both traces and
            // rewrites the pointer in place through the `&mut Value`.
            let value =
                unsafe { &mut *(self.ctx.spill_slots.add(usize::from(slot)) as *mut Value) };
            value.trace_value_slot_mut(visitor);
        }
    }
}

/// Root publisher for values passed in ABI registers to an allocating stub.
///
/// The safepoint map publishes the caller's frame slots. This publisher also
/// roots the value copies held by the stub itself, so receiver/arguments remain
/// valid if the stub allocates before it reloads from its local ABI variables.
struct AllocValueStubCallRoots<'a> {
    frame_roots: AllocSafepointFrameRoots<'a>,
    values: [UnsafeCell<Value>; 3],
}

impl<'a> AllocValueStubCallRoots<'a> {
    fn new(frame_roots: AllocSafepointFrameRoots<'a>, values: [Value; 3]) -> Self {
        Self {
            frame_roots,
            values: [
                UnsafeCell::new(values[0]),
                UnsafeCell::new(values[1]),
                UnsafeCell::new(values[2]),
            ],
        }
    }

    fn value(&self, index: usize) -> Value {
        // SAFETY: values are only rewritten by the stop-the-world collector
        // while this root source is synchronously visiting roots.
        unsafe { *self.values[index].get() }
    }

    /// Address of rooted argument `index`: a slot the collector rewrites in
    /// place while this root source is registered.
    fn value_slot(&self, index: usize) -> *const Value {
        self.values[index].get().cast_const()
    }
}

impl otter_gc::ExtraRootSource for AllocValueStubCallRoots<'_> {
    fn visit_extra_roots(
        &self,
        roots: otter_gc::RootSet,
        visitor: &mut dyn FnMut(*mut otter_gc::raw::RawGc),
    ) {
        self.frame_roots.visit_extra_roots(roots, visitor);
        for value in &self.values {
            // SAFETY: `UnsafeCell` makes these stub-local ABI value copies
            // legitimate mutable root slots for a moving collection.
            unsafe { (&mut *value.get()).trace_value_slot_mut(visitor) };
        }
    }
}

/// Callable ABI entry for `Map.prototype.get`.
pub const COLLECTION_MAP_GET_LEAF: LeafNoAllocStub2 = LeafNoAllocStub2 {
    descriptor: STUB_COLLECTION_MAP_GET_LEAF,
    entry: collection_map_get_leaf,
};

/// Callable ABI entry for the generational/insertion write barrier.
pub const WRITE_BARRIER_MUTATING: MutatingLeafStub2 = MutatingLeafStub2 {
    descriptor: crate::native_abi::STUB_WRITE_BARRIER,
    entry: write_barrier_mutating,
};

/// Callable metadata observer for a shape-owned ordinary data field.
pub const FIELD_TYPE_OBSERVE: MutatingLeafStub2 = MutatingLeafStub2 {
    descriptor: crate::native_abi::STUB_FIELD_TYPE_OBSERVE,
    entry: crate::object::field_type::observe_native,
};

/// Callable entry for an object leaving a watched shape.
pub const SHAPE_LEFT: MutatingLeafStub2 = MutatingLeafStub2 {
    descriptor: crate::native_abi::STUB_SHAPE_LEFT,
    entry: crate::code_dependencies::note_left_native,
};

/// Callable entry for a store into a watched context slot.
pub const CONTEXT_SLOT_WRITTEN: MutatingLeafStub2 = MutatingLeafStub2 {
    descriptor: crate::native_abi::STUB_CONTEXT_SLOT_WRITTEN,
    entry: crate::code_dependencies::context_slot_written_native,
};

/// Callable ABI entry for the generated tagged element-store barrier.
pub const ELEMENT_WRITE_BARRIER_MUTATING: MutatingLeafStub3 = MutatingLeafStub3 {
    descriptor: crate::native_abi::STUB_ELEMENT_WRITE_BARRIER,
    entry: element_write_barrier_mutating,
};

/// Callable ABI entry for in-place `Map.prototype.set`.
pub const COLLECTION_MAP_SET_MUTATING: MutatingLeafStub3 = MutatingLeafStub3 {
    descriptor: STUB_COLLECTION_MAP_SET_MUTATING,
    entry: collection_map_set_mutating,
};

/// Callable ABI entry for stores into an ordinary dictionary's reserved banks.
pub const DICTIONARY_STRING_STORE_LEAF: MutatingLeafStub3 = MutatingLeafStub3 {
    descriptor: crate::native_abi::STUB_DICTIONARY_STRING_STORE_LEAF,
    entry: dictionary_string_store_leaf,
};

/// Callable ABI entry for `Math.abs`.
pub const MATH_ABS_LEAF: LeafNoAllocStub2 = LeafNoAllocStub2 {
    descriptor: STUB_MATH_ABS_LEAF,
    entry: math_abs_leaf,
};

/// Callable ABI entry for `Math.floor`.
pub const MATH_FLOOR_LEAF: LeafNoAllocStub2 = LeafNoAllocStub2 {
    descriptor: STUB_MATH_FLOOR_LEAF,
    entry: math_floor_leaf,
};

/// Callable ABI entry for `Math.sqrt`.
pub const MATH_SQRT_LEAF: LeafNoAllocStub2 = LeafNoAllocStub2 {
    descriptor: STUB_MATH_SQRT_LEAF,
    entry: math_sqrt_leaf,
};

/// Callable ABI entry for two-argument `Math.max`.
pub const MATH_MAX_LEAF: LeafNoAllocStub2 = LeafNoAllocStub2 {
    descriptor: STUB_MATH_MAX_LEAF,
    entry: math_max_leaf,
};

/// Callable ABI entry for two-argument `Math.min`.
pub const MATH_MIN_LEAF: LeafNoAllocStub2 = LeafNoAllocStub2 {
    descriptor: STUB_MATH_MIN_LEAF,
    entry: math_min_leaf,
};

/// Callable ABI entry for `Math.sin`.
pub const MATH_SIN_LEAF: LeafNoAllocStub2 = LeafNoAllocStub2 {
    descriptor: STUB_MATH_SIN_LEAF,
    entry: math_sin_leaf,
};

/// Callable ABI entry for `Math.cos`.
pub const MATH_COS_LEAF: LeafNoAllocStub2 = LeafNoAllocStub2 {
    descriptor: STUB_MATH_COS_LEAF,
    entry: math_cos_leaf,
};

/// Callable ABI entry for `Math.tan`.
pub const MATH_TAN_LEAF: LeafNoAllocStub2 = LeafNoAllocStub2 {
    descriptor: STUB_MATH_TAN_LEAF,
    entry: math_tan_leaf,
};

/// Callable ABI entry for `Math.atan`.
pub const MATH_ATAN_LEAF: LeafNoAllocStub2 = LeafNoAllocStub2 {
    descriptor: STUB_MATH_ATAN_LEAF,
    entry: math_atan_leaf,
};

/// Callable ABI entry for `Math.exp`.
pub const MATH_EXP_LEAF: LeafNoAllocStub2 = LeafNoAllocStub2 {
    descriptor: STUB_MATH_EXP_LEAF,
    entry: math_exp_leaf,
};

/// Callable ABI entry: leaf `Number.isNaN`: no coercion, every argument answers.
pub const NUMBER_IS_NAN_LEAF: LeafNoAllocStub2 = LeafNoAllocStub2 {
    descriptor: crate::native_abi::STUB_NUMBER_IS_NAN_LEAF,
    entry: number_is_nan_leaf,
};

/// Callable ABI entry: leaf `Number.isFinite`: no coercion, every argument answers.
pub const NUMBER_IS_FINITE_LEAF: LeafNoAllocStub2 = LeafNoAllocStub2 {
    descriptor: crate::native_abi::STUB_NUMBER_IS_FINITE_LEAF,
    entry: number_is_finite_leaf,
};

/// Callable ABI entry: leaf `Number.isInteger`: no coercion, every argument answers.
pub const NUMBER_IS_INTEGER_LEAF: LeafNoAllocStub2 = LeafNoAllocStub2 {
    descriptor: crate::native_abi::STUB_NUMBER_IS_INTEGER_LEAF,
    entry: number_is_integer_leaf,
};

/// Callable ABI entry: leaf `Number.isSafeInteger`: no coercion, every argument answers.
pub const NUMBER_IS_SAFE_INTEGER_LEAF: LeafNoAllocStub2 = LeafNoAllocStub2 {
    descriptor: crate::native_abi::STUB_NUMBER_IS_SAFE_INTEGER_LEAF,
    entry: number_is_safe_integer_leaf,
};

/// Callable ABI entry: leaf `Array.isArray`; a Proxy misses.
pub const ARRAY_IS_ARRAY_LEAF: LeafNoAllocStub2 = LeafNoAllocStub2 {
    descriptor: crate::native_abi::STUB_ARRAY_IS_ARRAY_LEAF,
    entry: array_is_array_leaf,
};

/// Callable ABI entry: leaf `Object.getPrototypeOf` of an ordinary object; anything else misses.
pub const OBJECT_GET_PROTOTYPE_OF_LEAF: LeafNoAllocStub2 = LeafNoAllocStub2 {
    descriptor: crate::native_abi::STUB_OBJECT_GET_PROTOTYPE_OF_LEAF,
    entry: object_get_prototype_of_leaf,
};

/// Callable ABI entry: leaf `Object.is`; every argument pair answers.
pub const OBJECT_IS_LEAF: LeafNoAllocStub2 = LeafNoAllocStub2 {
    descriptor: crate::native_abi::STUB_OBJECT_IS_LEAF,
    entry: object_is_leaf,
};

/// Callable ABI entry: leaf `String.prototype.charAt` of a shared unit.
pub const STRING_CHAR_AT_LEAF: LeafNoAllocStub2 = LeafNoAllocStub2 {
    descriptor: crate::native_abi::STUB_STRING_CHAR_AT_LEAF,
    entry: string_char_at_leaf,
};

/// Callable ABI entry: leaf `String.fromCharCode` of a shared unit.
pub const STRING_FROM_CHAR_CODE_LEAF: LeafNoAllocStub2 = LeafNoAllocStub2 {
    descriptor: crate::native_abi::STUB_STRING_FROM_CHAR_CODE_LEAF,
    entry: string_from_char_code_leaf,
};

/// Callable ABI entry: leaf `Array.prototype.indexOf` of a dense array.
pub const ARRAY_INDEX_OF_LEAF: LeafNoAllocStub2 = LeafNoAllocStub2 {
    descriptor: crate::native_abi::STUB_ARRAY_INDEX_OF_LEAF,
    entry: array_index_of_leaf,
};

/// Callable ABI entry: leaf `Array.prototype.includes` of a dense array.
pub const ARRAY_INCLUDES_LEAF: LeafNoAllocStub2 = LeafNoAllocStub2 {
    descriptor: crate::native_abi::STUB_ARRAY_INCLUDES_LEAF,
    entry: array_includes_leaf,
};

/// Callable ABI entry: leaf `Object.prototype.hasOwnProperty` of a string key.
pub const OBJECT_HAS_OWN_PROPERTY_LEAF: LeafNoAllocStub2 = LeafNoAllocStub2 {
    descriptor: crate::native_abi::STUB_OBJECT_HAS_OWN_PROPERTY_LEAF,
    entry: object_has_own_property_leaf,
};

/// Callable ABI entry: leaf `Number(value)` call of a non-string primitive; anything else misses.
pub const NUMBER_CALL_LEAF: LeafNoAllocStub2 = LeafNoAllocStub2 {
    descriptor: crate::native_abi::STUB_NUMBER_CALL_LEAF,
    entry: number_call_leaf,
};

/// Callable ABI entry for `Math.log`.
pub const MATH_LOG_LEAF: LeafNoAllocStub2 = LeafNoAllocStub2 {
    descriptor: STUB_MATH_LOG_LEAF,
    entry: math_log_leaf,
};

/// Callable ABI entry for `Math.ceil`.
pub const MATH_CEIL_LEAF: LeafNoAllocStub2 = LeafNoAllocStub2 {
    descriptor: STUB_MATH_CEIL_LEAF,
    entry: math_ceil_leaf,
};

/// Callable ABI entry for `Math.round`.
pub const MATH_ROUND_LEAF: LeafNoAllocStub2 = LeafNoAllocStub2 {
    descriptor: STUB_MATH_ROUND_LEAF,
    entry: math_round_leaf,
};

/// Callable ABI entry for `Math.trunc`.
pub const MATH_TRUNC_LEAF: LeafNoAllocStub2 = LeafNoAllocStub2 {
    descriptor: STUB_MATH_TRUNC_LEAF,
    entry: math_trunc_leaf,
};

/// Callable ABI entry for `Math.atan2`.
pub const MATH_ATAN2_LEAF: LeafNoAllocStub2 = LeafNoAllocStub2 {
    descriptor: STUB_MATH_ATAN2_LEAF,
    entry: math_atan2_leaf,
};

/// Callable ABI entry for `Math.imul`.
pub const MATH_IMUL_LEAF: LeafNoAllocStub2 = LeafNoAllocStub2 {
    descriptor: STUB_MATH_IMUL_LEAF,
    entry: math_imul_leaf,
};

/// Callable ABI entry for `Math.pow`.
pub const MATH_POW_LEAF: LeafNoAllocStub2 = LeafNoAllocStub2 {
    descriptor: STUB_MATH_POW_LEAF,
    entry: math_pow_leaf,
};

/// Callable ABI entry for `parseInt` of an Int32 or decimal primitive string.
pub const PARSE_INT_LEAF: LeafNoAllocStub2 = LeafNoAllocStub2 {
    descriptor: STUB_PARSE_INT_LEAF,
    entry: parse_int_leaf,
};

/// Callable ABI entry for `String.prototype.charCodeAt`.
pub const STRING_CHAR_CODE_AT_LEAF: LeafNoAllocStub2 = LeafNoAllocStub2 {
    descriptor: STUB_STRING_CHAR_CODE_AT_LEAF,
    entry: string_char_code_at_leaf,
};

/// Callable ABI entry for `String.prototype.codePointAt`.
pub const STRING_CODE_POINT_AT_LEAF: LeafNoAllocStub2 = LeafNoAllocStub2 {
    descriptor: STUB_STRING_CODE_POINT_AT_LEAF,
    entry: string_code_point_at_leaf,
};

/// Callable ABI entry for `String.prototype.indexOf`.
pub const STRING_INDEX_OF_LEAF: LeafNoAllocStub2 = LeafNoAllocStub2 {
    descriptor: STUB_STRING_INDEX_OF_LEAF,
    entry: string_index_of_leaf,
};

/// Callable ABI entry for `String.prototype.includes`.
pub const STRING_INCLUDES_LEAF: LeafNoAllocStub2 = LeafNoAllocStub2 {
    descriptor: STUB_STRING_INCLUDES_LEAF,
    entry: string_includes_leaf,
};

/// Callable ABI entry for `String.prototype.startsWith`.
pub const STRING_STARTS_WITH_LEAF: LeafNoAllocStub2 = LeafNoAllocStub2 {
    descriptor: STUB_STRING_STARTS_WITH_LEAF,
    entry: string_starts_with_leaf,
};

/// Callable ABI entry for `String.prototype.endsWith`.
pub const STRING_ENDS_WITH_LEAF: LeafNoAllocStub2 = LeafNoAllocStub2 {
    descriptor: STUB_STRING_ENDS_WITH_LEAF,
    entry: string_ends_with_leaf,
};

/// Callable ABI entry for the strict-equality probe.
pub const STRICT_EQ_LEAF: LeafNoAllocStub2 = LeafNoAllocStub2 {
    descriptor: STUB_STRICT_EQ_LEAF,
    entry: strict_eq_leaf,
};

/// Callable ABI entry for the isolate-aware `instanceof` probe.
pub const INSTANCEOF_LEAF: IsolateLeafStub2 = IsolateLeafStub2 {
    descriptor: STUB_INSTANCEOF_LEAF,
    entry: instanceof_leaf,
};

/// Callable ABI entry for the keyed-access string interning probe.
pub const STRING_KEY_ATOM_LEAF: LeafNoAllocStub2 = LeafNoAllocStub2 {
    descriptor: STUB_STRING_KEY_ATOM_LEAF,
    entry: string_key_atom_leaf,
};

/// Callable ABI entry for the keyed named-property load probe.
pub const KEYED_NAMED_LOAD_LEAF: LeafNoAllocStub2 = LeafNoAllocStub2 {
    descriptor: STUB_KEYED_NAMED_LOAD_LEAF,
    entry: keyed_named_load_leaf,
};

/// Callable ABI entry for the ToBoolean probe.
pub const TO_BOOLEAN_LEAF: LeafNoAllocStub2 = LeafNoAllocStub2 {
    descriptor: STUB_TO_BOOLEAN_LEAF,
    entry: to_boolean_leaf,
};

/// Noncollecting indexed and named membership. A miss precedes
/// coercion or any proxy trap and resumes at the original `in` operation.
pub const HAS_PROPERTY_LEAF: IsolateLeafStub2 = IsolateLeafStub2 {
    descriptor: crate::native_abi::STUB_HAS_PROPERTY_LEAF,
    entry: has_property_leaf,
};

extern "C" fn has_property_leaf(
    thread: *const crate::native_abi::VmThread,
    key: u64,
    receiver: u64,
) -> NativeResultPair {
    let Some(vm) = thread_interpreter(thread) else {
        return NativeResultPair::miss();
    };
    let _guard = LeafNoAllocGuard::new(&vm.gc_heap);
    crate::object::membership::probe(
        vm,
        Value::from_abi_bits(key),
        Value::from_abi_bits(receiver),
    )
    .map_or_else(NativeResultPair::miss, |has| {
        NativeResultPair::success(Value::boolean(has))
    })
}

/// Read a fast iterator's present own element without committing its cursor.
pub const ITERATOR_DENSE_VALUE_LEAF: LeafNoAllocStub2 = LeafNoAllocStub2 {
    descriptor: crate::native_abi::STUB_ITERATOR_DENSE_VALUE_LEAF,
    entry: iterator_dense_value_leaf,
};

extern "C" fn iterator_dense_value_leaf(
    heap: *const otter_gc::GcHeap,
    array: u64,
    index: u64,
) -> NativeResultPair {
    let _guard = LeafNoAllocGuard::new(heap);
    let (Some(heap), Some(array), Some(index)) = (
        heap_ref(heap),
        Value::from_abi_bits(array).as_array(),
        Value::from_abi_bits(index).as_i32(),
    ) else {
        return NativeResultPair::miss();
    };
    crate::array::plain_dense_element(array, heap, index as usize)
        .map_or_else(NativeResultPair::miss, NativeResultPair::success)
}

/// Total classification of a JS value, including callable proxies and HTMLDDA.
pub const TYPEOF_KIND_LEAF: LeafNoAllocStub2 = LeafNoAllocStub2 {
    descriptor: crate::native_abi::STUB_TYPEOF_KIND_LEAF,
    entry: typeof_kind_leaf,
};

extern "C" fn typeof_kind_leaf(
    heap: *const otter_gc::GcHeap,
    value: u64,
    _: u64,
) -> NativeResultPair {
    let _guard = LeafNoAllocGuard::new(heap);
    let Some(heap) = heap_ref(heap) else {
        return NativeResultPair::miss();
    };
    let kind = Value::from_abi_bits(value).typeof_kind_with_heap(heap);
    NativeResultPair::success(Value::number_i32(kind as i32))
}

/// Callable ABI entry for the fused `typeof` test.
pub const TYPEOF_TEST_LEAF: LeafNoAllocStub2 = LeafNoAllocStub2 {
    descriptor: STUB_TYPEOF_TEST_LEAF,
    entry: typeof_test_leaf,
};

/// Callable ABI entry for the numeric-remainder probe.
pub const NUMBER_REM_LEAF: LeafNoAllocStub2 = LeafNoAllocStub2 {
    descriptor: STUB_NUMBER_REM_LEAF,
    entry: number_rem_leaf,
};

/// Callable typed ABI entry for Number remainder.
pub const NUMBER_REM_F64_LEAF: Float64LeafStub2 = Float64LeafStub2 {
    descriptor: STUB_NUMBER_REM_F64_LEAF,
    entry: number_rem_f64_leaf,
};

/// Callable typed ABI entry for Number exponentiation.
pub const NUMBER_POW_F64_LEAF: Float64LeafStub2 = Float64LeafStub2 {
    descriptor: STUB_NUMBER_POW_F64_LEAF,
    entry: number_pow_f64_leaf,
};

/// Callable typed ABI entry for the `Math` methods on unboxed doubles.
pub const MATH_F64_LEAF: Float64MathLeafStub = Float64MathLeafStub {
    descriptor: crate::native_abi::STUB_MATH_F64_LEAF,
    entry: math_f64_leaf,
};

/// Callable typed ABI entry for ECMAScript ToInt32.
pub const NUMBER_TO_INT32_F64_LEAF: Float64ToWordLeafStub1 = Float64ToWordLeafStub1 {
    descriptor: STUB_NUMBER_TO_INT32_F64_LEAF,
    entry: number_to_int32_f64_leaf,
};

/// Callable ABI entry for `Map.prototype.has`.
pub const COLLECTION_MAP_HAS_LEAF: LeafNoAllocStub2 = LeafNoAllocStub2 {
    descriptor: STUB_COLLECTION_MAP_HAS_LEAF,
    entry: collection_map_has_leaf,
};

/// Callable ABI entry for `Set.prototype.has`.
pub const COLLECTION_SET_HAS_LEAF: LeafNoAllocStub2 = LeafNoAllocStub2 {
    descriptor: STUB_COLLECTION_SET_HAS_LEAF,
    entry: collection_set_has_leaf,
};

/// ABI descriptor for `Map.prototype.set` collection mutation.
pub const COLLECTION_MAP_SET_ALLOC: AllocValueStub = AllocValueStub {
    descriptor: STUB_COLLECTION_MAP_SET_ALLOC,
    entry: Some(collection_map_set_alloc),
};

/// ABI descriptor for `Set.prototype.add` collection mutation.
pub const COLLECTION_SET_ADD_ALLOC: AllocValueStub = AllocValueStub {
    descriptor: STUB_COLLECTION_SET_ADD_ALLOC,
    entry: Some(collection_set_add_alloc),
};

/// ABI descriptor for materializing `Map.prototype.get` collection lookup.
pub const COLLECTION_MAP_GET_ALLOC: AllocValueStub = AllocValueStub {
    descriptor: STUB_COLLECTION_MAP_GET_ALLOC,
    entry: Some(collection_map_get_alloc),
};

/// ABI descriptor for materializing `Map.prototype.has` collection lookup.
pub const COLLECTION_MAP_HAS_ALLOC: AllocValueStub = AllocValueStub {
    descriptor: STUB_COLLECTION_MAP_HAS_ALLOC,
    entry: Some(collection_map_has_alloc),
};

/// ABI descriptor for materializing `Set.prototype.has` collection lookup.
pub const COLLECTION_SET_HAS_ALLOC: AllocValueStub = AllocValueStub {
    descriptor: STUB_COLLECTION_SET_HAS_ALLOC,
    entry: Some(collection_set_has_alloc),
};

/// ABI descriptor for materializing `Map.prototype.delete`.
pub const COLLECTION_MAP_DELETE_ALLOC: AllocValueStub = AllocValueStub {
    descriptor: STUB_COLLECTION_MAP_DELETE_ALLOC,
    entry: Some(collection_map_delete_alloc),
};

/// ABI descriptor for materializing `Set.prototype.delete`.
pub const COLLECTION_SET_DELETE_ALLOC: AllocValueStub = AllocValueStub {
    descriptor: STUB_COLLECTION_SET_DELETE_ALLOC,
    entry: Some(collection_set_delete_alloc),
};

/// ABI descriptor for primitive string concatenation.
pub const STRING_CONCAT_ALLOC: AllocValueStub = AllocValueStub {
    descriptor: STUB_STRING_CONCAT_ALLOC,
    entry: Some(string_concat_alloc),
};

/// ABI descriptor for a Number's cached decimal string.
pub const NUMBER_TO_STRING_ALLOC: AllocValueStub = AllocValueStub {
    descriptor: crate::native_abi::STUB_NUMBER_TO_STRING_ALLOC,
    entry: Some(number_to_string_alloc),
};

/// ABI descriptor for `String.prototype.slice` of a primitive string.
pub const STRING_SLICE_ALLOC: AllocValueStub = AllocValueStub {
    descriptor: crate::native_abi::STUB_STRING_SLICE_ALLOC,
    entry: Some(string_slice_alloc),
};

/// ABI descriptor for `String.prototype.substring` of a primitive string.
pub const STRING_SUBSTRING_ALLOC: AllocValueStub = AllocValueStub {
    descriptor: crate::native_abi::STUB_STRING_SUBSTRING_ALLOC,
    entry: Some(string_substring_alloc),
};

/// ABI descriptor for code-unit and code-point reads that can flatten a rope.
pub const STRING_CODE_AT_ALLOC: AllocValueStub = AllocValueStub {
    descriptor: crate::native_abi::STUB_STRING_CODE_AT_ALLOC,
    entry: Some(string::string_code_at_alloc),
};

/// Collecting flatten of a primitive subject before the capture-length sum.
pub const REGEXP_CAPTURE_LENGTH_SUM_ALLOC: AllocValueStub = AllocValueStub {
    descriptor: crate::native_abi::STUB_REGEXP_CAPTURE_LENGTH_SUM_ALLOC,
    entry: Some(regexp::capture_length_sum_alloc),
};

/// The collecting subject preparation for the deletion-length projection.
pub const REGEXP_DELETE_LENGTH_ALLOC: AllocValueStub = AllocValueStub {
    descriptor: crate::native_abi::STUB_REGEXP_DELETE_LENGTH_ALLOC,
    entry: Some(regexp::delete_length_alloc),
};

/// Collecting miss of a packed Latin-1 string allocation.
pub const STRING_LATIN1_PACKET_ALLOC: AllocValueStub = AllocValueStub {
    descriptor: crate::native_abi::STUB_STRING_LATIN1_PACKET_ALLOC,
    entry: Some(string::string_latin1_packet_alloc),
};

/// ABI descriptor for concatenating ordinary packed Array code units.
pub const STRING_ARRAY_SPAN_ALLOC: AllocValueStub = AllocValueStub {
    descriptor: crate::native_abi::STUB_STRING_ARRAY_SPAN_ALLOC,
    entry: Some(string::string_array_span_alloc),
};

/// ABI descriptor for guarded `Array(length)` allocation.
pub const ARRAY_CONSTRUCT_ALLOC: AllocValueStub = AllocValueStub {
    descriptor: STUB_ARRAY_CONSTRUCT_ALLOC,
    entry: Some(array_construct_alloc),
};

/// ABI descriptor for a rest parameter's Array.
pub const REST_ARRAY_ALLOC: AllocValueStub = AllocValueStub {
    descriptor: STUB_REST_ARRAY_ALLOC,
    entry: Some(rest_array_alloc),
};

mod array_code_units;
mod regexp;
mod string;
pub(crate) use string::primitive_string_order;
pub use string::{
    number_to_string_alloc, string_concat_alloc, string_slice_alloc, string_substring_alloc,
};
mod bigint;
pub use bigint::bigint_binary_alloc;

/// ABI descriptor for the BigInt binary operators.
pub const BIGINT_BINARY_ALLOC: AllocValueStub = AllocValueStub {
    descriptor: STUB_BIGINT_BINARY_ALLOC,
    entry: Some(bigint_binary_alloc),
};
mod allocation_group;
pub use allocation_group::alloc_group_ensure;

/// Callable canonical allocation-group admission Probe.
pub const ALLOC_GROUP_ENSURE: AllocValueStub = AllocValueStub {
    descriptor: crate::native_abi::STUB_ALLOC_GROUP_ENSURE,
    entry: Some(alloc_group_ensure),
};
/// Callable pure primitive comparison Probe.
pub const PRIMITIVE_STRING_ORDER: LeafNoAllocStub2 = LeafNoAllocStub2 {
    descriptor: crate::native_abi::STUB_PRIMITIVE_STRING_ORDER,
    entry: primitive_string_order,
};

mod closure;
pub use closure::{make_closure_alloc, make_function_alloc};

/// ABI descriptor for capture-free function allocation.
pub const MAKE_FUNCTION_ALLOC: AllocValueStub = AllocValueStub {
    descriptor: STUB_JIT_MAKE_FN,
    entry: Some(make_function_alloc),
};
/// ABI descriptor for explicit lexical closure allocation.
pub const MAKE_CLOSURE_ALLOC: AllocValueStub = AllocValueStub {
    descriptor: STUB_JIT_MAKE_CLOSURE,
    entry: Some(make_closure_alloc),
};

/// ABI descriptor for `CreateContext` allocation.
pub const CREATE_CONTEXT_ALLOC: AllocValueStub = AllocValueStub {
    descriptor: STUB_CREATE_CONTEXT_ALLOC,
    entry: Some(create_context_alloc),
};

/// ABI descriptor for `CopyContext` allocation.
pub const COPY_CONTEXT_ALLOC: AllocValueStub = AllocValueStub {
    descriptor: STUB_COPY_CONTEXT_ALLOC,
    entry: Some(copy_context_alloc),
};

/// Callable ABI entry for `Array.prototype.pop` over a dense array.
pub const ARRAY_POP_LEAF: MutatingLeafStub2 = MutatingLeafStub2 {
    descriptor: STUB_ARRAY_POP_LEAF,
    entry: array_pop_leaf,
};

/// Callable ABI entry for `Array.prototype.push` into spare dense capacity.
pub const ARRAY_PUSH_LEAF: MutatingLeafStub2 = MutatingLeafStub2 {
    descriptor: STUB_ARRAY_PUSH_LEAF,
    entry: array_push_leaf,
};

/// Callable ABI entry for `Array.prototype.shift` over a dense array.
pub const ARRAY_SHIFT_LEAF: MutatingLeafStub2 = MutatingLeafStub2 {
    descriptor: STUB_ARRAY_SHIFT_LEAF,
    entry: array_shift_leaf,
};

/// ABI descriptor for `Array.prototype.push` growing a dense array.
pub const ARRAY_PUSH_ALLOC: AllocValueStub = AllocValueStub {
    descriptor: STUB_ARRAY_PUSH_ALLOC,
    entry: Some(array_push_alloc),
};

/// ABI descriptor for `Array.prototype.unshift` over a dense array.
pub const ARRAY_UNSHIFT_ALLOC: AllocValueStub = AllocValueStub {
    descriptor: STUB_ARRAY_UNSHIFT_ALLOC,
    entry: Some(array_unshift_alloc),
};

/// Operand shape of a declared entry that can neither allocate, collect,
/// throw nor reenter JavaScript: the pure `LeafNoAllocStub2` family and the
/// in-place `MutatingLeafStub2` / `MutatingLeafStub3` families.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LeafEntryShape {
    /// Operand words the entry reads after the heap pointer.
    pub words: u8,
    /// Whether the entry writes the heap (with its own write barrier).
    pub mutates: bool,
    /// Whether the entry's precondition includes the isolate's intact
    /// array-index accessor protector. The entry cannot read that latch, so
    /// generated code must test the published protector cell first.
    pub array_index_protector: bool,
}

/// Shape of a valid non-allocating leaf entry, or `None` for any other id.
#[must_use]
pub const fn leaf_entry_shape(id: RuntimeStubId) -> Option<LeafEntryShape> {
    if let Some(stub) = leaf_no_alloc_stub2_by_id(id)
        && stub.is_valid()
    {
        return Some(LeafEntryShape {
            words: 2,
            mutates: false,
            array_index_protector: false,
        });
    }
    if let Some(stub) = mutating_leaf_stub2_by_id(id)
        && stub.is_valid()
    {
        return Some(LeafEntryShape {
            words: 2,
            mutates: true,
            array_index_protector: id == STUB_ARRAY_PUSH_LEAF.id,
        });
    }
    if let Some(stub) = mutating_leaf_stub3_by_id(id)
        && stub.is_valid()
    {
        return Some(LeafEntryShape {
            words: 3,
            mutates: true,
            array_index_protector: false,
        });
    }
    None
}

/// Resolve a two-argument mutating leaf stub by ABI descriptor id.
#[must_use]
pub const fn mutating_leaf_stub2_by_id(id: RuntimeStubId) -> Option<MutatingLeafStub2> {
    match id {
        id if id == STUB_ARRAY_POP_LEAF.id => Some(ARRAY_POP_LEAF),
        id if id == STUB_ARRAY_PUSH_LEAF.id => Some(ARRAY_PUSH_LEAF),
        id if id == STUB_ARRAY_SHIFT_LEAF.id => Some(ARRAY_SHIFT_LEAF),
        id if id == crate::native_abi::STUB_WRITE_BARRIER.id => Some(WRITE_BARRIER_MUTATING),
        id if id == crate::native_abi::STUB_FIELD_TYPE_OBSERVE.id => Some(FIELD_TYPE_OBSERVE),
        id if id == crate::native_abi::STUB_SHAPE_LEFT.id => Some(SHAPE_LEFT),
        id if id == crate::native_abi::STUB_CONTEXT_SLOT_WRITTEN.id => Some(CONTEXT_SLOT_WRITTEN),
        _ => None,
    }
}

/// Resolve a three-argument mutating-leaf entry by descriptor id.
#[must_use]
pub const fn mutating_leaf_stub3_by_id(id: RuntimeStubId) -> Option<MutatingLeafStub3> {
    match id {
        id if id == STUB_COLLECTION_MAP_SET_MUTATING.id => Some(COLLECTION_MAP_SET_MUTATING),
        id if id == crate::native_abi::STUB_ELEMENT_WRITE_BARRIER.id => {
            Some(ELEMENT_WRITE_BARRIER_MUTATING)
        }
        id if id == crate::native_abi::STUB_DICTIONARY_STRING_STORE_LEAF.id => {
            Some(DICTIONARY_STRING_STORE_LEAF)
        }
        _ => None,
    }
}

/// Resolve a fixed two-argument leaf/no-allocation stub by ABI descriptor id.
#[must_use]
pub const fn leaf_no_alloc_stub2_by_id(id: RuntimeStubId) -> Option<LeafNoAllocStub2> {
    match id {
        id if id == STUB_COLLECTION_MAP_GET_LEAF.id => Some(COLLECTION_MAP_GET_LEAF),
        id if id == STUB_MATH_ABS_LEAF.id => Some(MATH_ABS_LEAF),
        id if id == STUB_MATH_FLOOR_LEAF.id => Some(MATH_FLOOR_LEAF),
        id if id == STUB_MATH_SQRT_LEAF.id => Some(MATH_SQRT_LEAF),
        id if id == STUB_MATH_MAX_LEAF.id => Some(MATH_MAX_LEAF),
        id if id == STUB_MATH_MIN_LEAF.id => Some(MATH_MIN_LEAF),
        id if id == STUB_MATH_SIN_LEAF.id => Some(MATH_SIN_LEAF),
        id if id == STUB_MATH_COS_LEAF.id => Some(MATH_COS_LEAF),
        id if id == STUB_MATH_TAN_LEAF.id => Some(MATH_TAN_LEAF),
        id if id == STUB_MATH_ATAN_LEAF.id => Some(MATH_ATAN_LEAF),
        id if id == STUB_MATH_EXP_LEAF.id => Some(MATH_EXP_LEAF),
        id if id == STUB_MATH_LOG_LEAF.id => Some(MATH_LOG_LEAF),
        id if id == STUB_MATH_CEIL_LEAF.id => Some(MATH_CEIL_LEAF),
        id if id == STUB_MATH_ROUND_LEAF.id => Some(MATH_ROUND_LEAF),
        id if id == STUB_MATH_TRUNC_LEAF.id => Some(MATH_TRUNC_LEAF),
        id if id == crate::native_abi::STUB_NUMBER_IS_NAN_LEAF.id => Some(NUMBER_IS_NAN_LEAF),
        id if id == crate::native_abi::STUB_NUMBER_IS_FINITE_LEAF.id => Some(NUMBER_IS_FINITE_LEAF),
        id if id == crate::native_abi::STUB_NUMBER_IS_INTEGER_LEAF.id => {
            Some(NUMBER_IS_INTEGER_LEAF)
        }
        id if id == crate::native_abi::STUB_NUMBER_IS_SAFE_INTEGER_LEAF.id => {
            Some(NUMBER_IS_SAFE_INTEGER_LEAF)
        }
        id if id == crate::native_abi::STUB_ARRAY_IS_ARRAY_LEAF.id => Some(ARRAY_IS_ARRAY_LEAF),
        id if id == crate::native_abi::STUB_OBJECT_IS_LEAF.id => Some(OBJECT_IS_LEAF),
        id if id == crate::native_abi::STUB_STRING_CHAR_AT_LEAF.id => Some(STRING_CHAR_AT_LEAF),
        id if id == crate::native_abi::STUB_STRING_FROM_CHAR_CODE_LEAF.id => {
            Some(STRING_FROM_CHAR_CODE_LEAF)
        }
        id if id == crate::native_abi::STUB_ARRAY_INDEX_OF_LEAF.id => Some(ARRAY_INDEX_OF_LEAF),
        id if id == crate::native_abi::STUB_ARRAY_INCLUDES_LEAF.id => Some(ARRAY_INCLUDES_LEAF),
        id if id == crate::native_abi::STUB_OBJECT_HAS_OWN_PROPERTY_LEAF.id => {
            Some(OBJECT_HAS_OWN_PROPERTY_LEAF)
        }
        id if id == crate::native_abi::STUB_OBJECT_GET_PROTOTYPE_OF_LEAF.id => {
            Some(OBJECT_GET_PROTOTYPE_OF_LEAF)
        }
        id if id == crate::native_abi::STUB_NUMBER_CALL_LEAF.id => Some(NUMBER_CALL_LEAF),
        id if id == STUB_MATH_ATAN2_LEAF.id => Some(MATH_ATAN2_LEAF),
        id if id == STUB_MATH_IMUL_LEAF.id => Some(MATH_IMUL_LEAF),
        id if id == STUB_MATH_POW_LEAF.id => Some(MATH_POW_LEAF),
        id if id == STUB_PARSE_INT_LEAF.id => Some(PARSE_INT_LEAF),
        id if id == STUB_COLLECTION_MAP_HAS_LEAF.id => Some(COLLECTION_MAP_HAS_LEAF),
        id if id == STUB_COLLECTION_SET_HAS_LEAF.id => Some(COLLECTION_SET_HAS_LEAF),
        id if id == STUB_STRICT_EQ_LEAF.id => Some(STRICT_EQ_LEAF),
        id if id == STUB_STRING_KEY_ATOM_LEAF.id => Some(STRING_KEY_ATOM_LEAF),
        id if id == STUB_KEYED_NAMED_LOAD_LEAF.id => Some(KEYED_NAMED_LOAD_LEAF),
        id if id == STUB_TO_BOOLEAN_LEAF.id => Some(TO_BOOLEAN_LEAF),
        id if id == STUB_TYPEOF_TEST_LEAF.id => Some(TYPEOF_TEST_LEAF),
        id if id == ITERATOR_DENSE_VALUE_LEAF.descriptor.id => Some(ITERATOR_DENSE_VALUE_LEAF),
        id if id == TYPEOF_KIND_LEAF.descriptor.id => Some(TYPEOF_KIND_LEAF),
        id if id == STUB_NUMBER_REM_LEAF.id => Some(NUMBER_REM_LEAF),
        id if id == STUB_STRING_CHAR_CODE_AT_LEAF.id => Some(STRING_CHAR_CODE_AT_LEAF),
        id if id == STUB_STRING_CODE_POINT_AT_LEAF.id => Some(STRING_CODE_POINT_AT_LEAF),
        id if id == STUB_STRING_INDEX_OF_LEAF.id => Some(STRING_INDEX_OF_LEAF),
        id if id == STUB_STRING_INCLUDES_LEAF.id => Some(STRING_INCLUDES_LEAF),
        id if id == STUB_STRING_STARTS_WITH_LEAF.id => Some(STRING_STARTS_WITH_LEAF),
        id if id == STUB_STRING_ENDS_WITH_LEAF.id => Some(STRING_ENDS_WITH_LEAF),
        id if id == crate::native_abi::STUB_PRIMITIVE_STRING_ORDER.id => {
            Some(PRIMITIVE_STRING_ORDER)
        }
        id if id == crate::native_abi::STUB_CONSTRUCTOR_RECEIVER_PROBE.id => {
            Some(CONSTRUCTOR_RECEIVER_PROBE)
        }
        _ => None,
    }
}

/// Resolve a pure unboxed binary64 leaf by ABI descriptor id.
#[must_use]
pub const fn float64_leaf_stub2_by_id(id: RuntimeStubId) -> Option<Float64LeafStub2> {
    match id {
        id if id == STUB_NUMBER_REM_F64_LEAF.id => Some(NUMBER_REM_F64_LEAF),
        id if id == STUB_NUMBER_POW_F64_LEAF.id => Some(NUMBER_POW_F64_LEAF),
        _ => None,
    }
}

/// Resolve the pure unboxed `Math` leaf by ABI descriptor id.
#[must_use]
pub const fn float64_math_leaf_stub_by_id(id: RuntimeStubId) -> Option<Float64MathLeafStub> {
    match id {
        id if id == crate::native_abi::STUB_MATH_F64_LEAF.id => Some(MATH_F64_LEAF),
        _ => None,
    }
}

/// Resolve a pure binary64-to-word leaf by ABI descriptor id.
#[must_use]
pub const fn float64_to_word_leaf_stub1_by_id(id: RuntimeStubId) -> Option<Float64ToWordLeafStub1> {
    if id == STUB_NUMBER_TO_INT32_F64_LEAF.id {
        return Some(NUMBER_TO_INT32_F64_LEAF);
    }
    None
}

/// Resolve a fixed-value allocating stub descriptor by ABI descriptor id.
#[must_use]
pub const fn alloc_value_stub_by_id(id: RuntimeStubId) -> Option<AllocValueStub> {
    match id {
        id if id == crate::native_abi::STUB_SPREAD_DENSE_ALLOC.id => Some(AllocValueStub {
            descriptor: crate::native_abi::STUB_SPREAD_DENSE_ALLOC,
            entry: Some(spread::append),
        }),
        id if id == STUB_COLLECTION_MAP_SET_ALLOC.id => Some(COLLECTION_MAP_SET_ALLOC),
        id if id == STUB_COLLECTION_SET_ADD_ALLOC.id => Some(COLLECTION_SET_ADD_ALLOC),
        id if id == STUB_COLLECTION_MAP_GET_ALLOC.id => Some(COLLECTION_MAP_GET_ALLOC),
        id if id == STUB_COLLECTION_MAP_HAS_ALLOC.id => Some(COLLECTION_MAP_HAS_ALLOC),
        id if id == STUB_COLLECTION_SET_HAS_ALLOC.id => Some(COLLECTION_SET_HAS_ALLOC),
        id if id == STUB_COLLECTION_MAP_DELETE_ALLOC.id => Some(COLLECTION_MAP_DELETE_ALLOC),
        id if id == STUB_COLLECTION_SET_DELETE_ALLOC.id => Some(COLLECTION_SET_DELETE_ALLOC),
        id if id == STUB_STRING_CONCAT_ALLOC.id => Some(STRING_CONCAT_ALLOC),
        id if id == crate::native_abi::STUB_NUMBER_TO_STRING_ALLOC.id => {
            Some(NUMBER_TO_STRING_ALLOC)
        }
        id if id == crate::native_abi::STUB_STRING_SLICE_ALLOC.id => Some(STRING_SLICE_ALLOC),
        id if id == crate::native_abi::STUB_STRING_SUBSTRING_ALLOC.id => {
            Some(STRING_SUBSTRING_ALLOC)
        }
        id if id == crate::native_abi::STUB_STRING_CODE_AT_ALLOC.id => Some(STRING_CODE_AT_ALLOC),
        id if id == crate::native_abi::STUB_REGEXP_CAPTURE_LENGTH_SUM_ALLOC.id => {
            Some(REGEXP_CAPTURE_LENGTH_SUM_ALLOC)
        }
        id if id == crate::native_abi::STUB_REGEXP_DELETE_LENGTH_ALLOC.id => {
            Some(REGEXP_DELETE_LENGTH_ALLOC)
        }
        id if id == crate::native_abi::STUB_STRING_LATIN1_PACKET_ALLOC.id => {
            Some(STRING_LATIN1_PACKET_ALLOC)
        }
        id if id == crate::native_abi::STUB_STRING_ARRAY_SPAN_ALLOC.id => {
            Some(STRING_ARRAY_SPAN_ALLOC)
        }
        id if id == crate::native_abi::STUB_ARRAY_APPEND_CODE_UNITS.id => {
            Some(array_code_units::ENTRY)
        }

        id if id == crate::native_abi::STUB_ALLOC_GROUP_ENSURE.id => Some(ALLOC_GROUP_ENSURE),
        id if id == STUB_ARRAY_CONSTRUCT_ALLOC.id => Some(ARRAY_CONSTRUCT_ALLOC),
        id if id == STUB_REST_ARRAY_ALLOC.id => Some(REST_ARRAY_ALLOC),
        id if id == STUB_JIT_MAKE_FN.id => Some(MAKE_FUNCTION_ALLOC),
        id if id == STUB_JIT_MAKE_CLOSURE.id => Some(MAKE_CLOSURE_ALLOC),
        id if id == STUB_CREATE_CONTEXT_ALLOC.id => Some(CREATE_CONTEXT_ALLOC),
        id if id == STUB_COPY_CONTEXT_ALLOC.id => Some(COPY_CONTEXT_ALLOC),
        id if id == STUB_ARRAY_UNSHIFT_ALLOC.id => Some(ARRAY_UNSHIFT_ALLOC),
        id if id == STUB_ARRAY_PUSH_ALLOC.id => Some(ARRAY_PUSH_ALLOC),
        id if id == STUB_BIGINT_BINARY_ALLOC.id => Some(BIGINT_BINARY_ALLOC),
        _ => None,
    }
}

/// Whether a descriptor is implemented by a statically typed VM entry.
#[must_use]
pub(crate) fn is_vm_owned_runtime_stub(id: RuntimeStubId) -> bool {
    leaf_no_alloc_stub2_by_id(id).is_some()
        || isolate_leaf_stub2_by_id(id).is_some()
        || float64_leaf_stub2_by_id(id).is_some()
        || float64_math_leaf_stub_by_id(id).is_some()
        || float64_to_word_leaf_stub1_by_id(id).is_some()
        || mutating_leaf_stub2_by_id(id).is_some()
        || mutating_leaf_stub3_by_id(id).is_some()
        || alloc_value_stub_by_id(id)
            .and_then(|stub| stub.entry)
            .is_some()
}

/// Validate the compiler-owned transition inventory once at hook install.
///
/// Runtime calls use their statically typed VM/JIT entrypoints directly; this
/// check exists only to prove that the installed compiler's transition table
/// covers every active non-VM descriptor exactly once with the declared
/// signature.
pub(crate) fn validate_jit_runtime_stub_bindings(bindings: &[crate::jit::JitRuntimeStubBinding]) {
    let mut seen = [false; crate::native_abi::RUNTIME_STUB_DESCRIPTORS.len()];

    for binding in bindings {
        let index = binding
            .id
            .checked_sub(1)
            .map(|index| index as usize)
            .expect("JIT runtime-stub id is 1-based");
        let descriptor = crate::native_abi::RUNTIME_STUB_DESCRIPTORS
            .get(index)
            .expect("JIT runtime-stub id names a VM descriptor");
        assert_eq!(descriptor.id, binding.id);
        assert_eq!(
            descriptor.signature, binding.signature,
            "JIT runtime-stub binding {} declares the descriptor signature family",
            binding.id
        );
        assert_ne!(binding.entry_addr, 0);
        assert!(
            !is_vm_owned_runtime_stub(binding.id),
            "JIT runtime-stub binding {} may only fill a JIT-owned slot",
            binding.id
        );
        assert!(
            !std::mem::replace(&mut seen[index], true),
            "JIT runtime-stub binding {} is duplicated",
            binding.id
        );
    }

    for (index, descriptor) in crate::native_abi::RUNTIME_STUB_DESCRIPTORS
        .iter()
        .enumerate()
    {
        if !is_vm_owned_runtime_stub(descriptor.id) {
            assert!(
                seen[index],
                "runtime stub {} left vacant after JIT installation",
                index + 1
            );
        }
    }
}

/// Invoke a fixed two-argument leaf/no-allocation stub by ABI descriptor id.
///
/// Rust-facing dynamic-id dispatch over the static typed inventory, used by
/// interpreter fast paths that carry a stub id in feedback. Generated code
/// resolves the id at compile time instead and calls the typed entry directly.
/// It intentionally takes no root scope or safepoint because the descriptor
/// class is `LeafNoAlloc`.
#[must_use]
pub fn invoke_leaf_no_alloc_stub2(
    heap: &otter_gc::GcHeap,
    id: RuntimeStubId,
    a0: Value,
    a1: Value,
) -> NativeResultPair {
    let Some(stub) = leaf_no_alloc_stub2_by_id(id) else {
        return NativeResultPair::miss();
    };
    stub.invoke_raw(
        heap as *const otter_gc::GcHeap,
        a0.to_abi_bits(),
        a1.to_abi_bits(),
    )
}

/// Invoke a three-argument mutating-leaf entry by descriptor id.
///
/// The interpreter reaches the same entry generated code calls, so an in-place
/// write has one implementation and one set of preconditions.
#[must_use]
pub fn invoke_mutating_leaf_stub3(
    heap: &mut otter_gc::GcHeap,
    id: RuntimeStubId,
    a0: Value,
    a1: Value,
    a2: Value,
) -> NativeResultPair {
    let Some(stub) = mutating_leaf_stub3_by_id(id) else {
        return NativeResultPair::miss();
    };
    stub.invoke_raw(
        heap as *mut otter_gc::GcHeap,
        a0.to_abi_bits(),
        a1.to_abi_bits(),
        a2.to_abi_bits(),
    )
}

fn record_alloc_value_stub_result(
    ctx: *mut RuntimeStubAllocContext,
    result: NativeResultPair,
) -> NativeResultPair {
    let status = match result.validate(NativeResultDomain::Probe) {
        Some(status) => status,
        None => return NativeResultPair::fatal_internal(),
    };
    if let Some(ctx) = alloc_context_mut(ctx)
        && let Some(interp) = alloc_interpreter_mut(ctx)
    {
        interp.record_jit_alloc_value_stub_status(status);
    }
    result
}

/// Allocating `Map.prototype.set` mutation stub.
///
/// This entry roots the caller frame through `safepoint` and roots its own ABI
/// value copies before flattening string keys or mutating the collection.
#[must_use]
pub extern "C" fn collection_map_set_alloc(
    ctx: *mut RuntimeStubAllocContext,
    safepoint: SafepointId,
    recv_bits: u64,
    key_bits: u64,
    value_bits: u64,
) -> NativeResultPair {
    record_alloc_value_stub_result(
        ctx,
        collection_map_set_alloc_inner(ctx, safepoint, recv_bits, key_bits, value_bits),
    )
}

/// Allocating `Set.prototype.add` mutation stub.
#[must_use]
pub extern "C" fn collection_set_add_alloc(
    ctx: *mut RuntimeStubAllocContext,
    safepoint: SafepointId,
    recv_bits: u64,
    value_bits: u64,
    unused_bits: u64,
) -> NativeResultPair {
    record_alloc_value_stub_result(
        ctx,
        collection_set_add_alloc_inner(ctx, safepoint, recv_bits, value_bits, unused_bits),
    )
}

/// Allocating `Map.prototype.get` lookup stub.
#[must_use]
pub extern "C" fn collection_map_get_alloc(
    ctx: *mut RuntimeStubAllocContext,
    safepoint: SafepointId,
    recv_bits: u64,
    key_bits: u64,
    unused_bits: u64,
) -> NativeResultPair {
    record_alloc_value_stub_result(
        ctx,
        collection_map_get_alloc_inner(ctx, safepoint, recv_bits, key_bits, unused_bits),
    )
}

/// Allocating `Map.prototype.has` lookup stub.
#[must_use]
pub extern "C" fn collection_map_has_alloc(
    ctx: *mut RuntimeStubAllocContext,
    safepoint: SafepointId,
    recv_bits: u64,
    key_bits: u64,
    unused_bits: u64,
) -> NativeResultPair {
    record_alloc_value_stub_result(
        ctx,
        collection_map_has_alloc_inner(ctx, safepoint, recv_bits, key_bits, unused_bits),
    )
}

/// Allocating `Set.prototype.has` lookup stub.
#[must_use]
pub extern "C" fn collection_set_has_alloc(
    ctx: *mut RuntimeStubAllocContext,
    safepoint: SafepointId,
    recv_bits: u64,
    value_bits: u64,
    unused_bits: u64,
) -> NativeResultPair {
    record_alloc_value_stub_result(
        ctx,
        collection_set_has_alloc_inner(ctx, safepoint, recv_bits, value_bits, unused_bits),
    )
}

/// Allocating `Map.prototype.delete` mutation stub.
#[must_use]
pub extern "C" fn collection_map_delete_alloc(
    ctx: *mut RuntimeStubAllocContext,
    safepoint: SafepointId,
    recv_bits: u64,
    key_bits: u64,
    unused_bits: u64,
) -> NativeResultPair {
    record_alloc_value_stub_result(
        ctx,
        collection_map_delete_alloc_inner(ctx, safepoint, recv_bits, key_bits, unused_bits),
    )
}

/// Allocating `Set.prototype.delete` mutation stub.
#[must_use]
pub extern "C" fn collection_set_delete_alloc(
    ctx: *mut RuntimeStubAllocContext,
    safepoint: SafepointId,
    recv_bits: u64,
    value_bits: u64,
    unused_bits: u64,
) -> NativeResultPair {
    record_alloc_value_stub_result(
        ctx,
        collection_set_delete_alloc_inner(ctx, safepoint, recv_bits, value_bits, unused_bits),
    )
}

/// Allocating `Array(length)` stub for an exact nonnegative int32 length.
#[must_use]
pub extern "C" fn array_construct_alloc(
    ctx: *mut RuntimeStubAllocContext,
    safepoint: SafepointId,
    length_bits: u64,
    padding0_bits: u64,
    padding1_bits: u64,
) -> NativeResultPair {
    record_alloc_value_stub_result(
        ctx,
        array_construct_alloc_inner(ctx, safepoint, length_bits, padding0_bits, padding1_bits),
    )
}

/// Rest parameter stub: `(formal count, _, _)` as boxed words. The Array
/// holds the current frame's actual arguments from the formal count on,
/// read after the packet's roots are published; the copies ride the
/// allocation's own roots.
#[must_use]
pub extern "C" fn rest_array_alloc(
    ctx: *mut RuntimeStubAllocContext,
    safepoint: SafepointId,
    formals_bits: u64,
    padding0_bits: u64,
    padding1_bits: u64,
) -> NativeResultPair {
    record_alloc_value_stub_result(
        ctx,
        rest_array_alloc_inner(ctx, safepoint, formals_bits, padding0_bits, padding1_bits),
    )
}

/// `CreateContext` stub: `(parent, function id, scope index)` as boxed words.
///
/// The ids are int32 values; a malformed word is a pre-effect miss. The
/// parent is rooted in the stub's call roots and carried by the pending
/// context body, so a collection rewrites it before it is stored.
#[must_use]
pub extern "C" fn create_context_alloc(
    ctx: *mut RuntimeStubAllocContext,
    safepoint: SafepointId,
    parent_bits: u64,
    function_id_bits: u64,
    scope_index_bits: u64,
) -> NativeResultPair {
    record_alloc_value_stub_result(
        ctx,
        create_context_alloc_inner(
            ctx,
            safepoint,
            parent_bits,
            function_id_bits,
            scope_index_bits,
        ),
    )
}

/// `CopyContext` stub: `(source, _, _)` as boxed words.
///
/// The source is rooted in the stub's call roots and read back through that
/// root after the allocation.
#[must_use]
pub extern "C" fn copy_context_alloc(
    ctx: *mut RuntimeStubAllocContext,
    safepoint: SafepointId,
    source_bits: u64,
    padding0_bits: u64,
    padding1_bits: u64,
) -> NativeResultPair {
    record_alloc_value_stub_result(
        ctx,
        copy_context_alloc_inner(ctx, safepoint, source_bits, padding0_bits, padding1_bits),
    )
}

fn create_context_alloc_inner(
    ctx: *mut RuntimeStubAllocContext,
    safepoint: SafepointId,
    parent_bits: u64,
    function_id_bits: u64,
    scope_index_bits: u64,
) -> NativeResultPair {
    let parent = Value::from_abi_bits(parent_bits);
    if crate::context_ops::context_operand(parent).is_err() {
        return NativeResultPair::miss();
    }
    let (Some(function_id), Some(scope_index)) = (
        Value::from_abi_bits(function_id_bits)
            .as_i32()
            .and_then(|id| u32::try_from(id).ok()),
        Value::from_abi_bits(scope_index_bits)
            .as_i32()
            .and_then(|index| u32::try_from(index).ok()),
    ) else {
        return NativeResultPair::miss();
    };
    let Some(ctx) = alloc_context_mut(ctx) else {
        return NativeResultPair::miss();
    };
    let Some(execution_context) = alloc_execution_context(ctx) else {
        return NativeResultPair::miss();
    };
    let Some(interp) = alloc_interpreter_mut(ctx) else {
        return NativeResultPair::miss();
    };
    // SAFETY: `ctx` is the current allocating-stub call packet. Its safepoint
    // table and frame/spill windows stay published for this synchronous call.
    let Ok(roots) = (unsafe {
        alloc_value_stub_call_roots(
            ctx,
            safepoint,
            [
                parent,
                Value::from_abi_bits(function_id_bits),
                Value::from_abi_bits(scope_index_bits),
            ],
        )
    }) else {
        return NativeResultPair::miss();
    };
    let _call_roots_guard = interp
        .gc_heap
        .register_extra_roots(otter_gc::ExtraRoots::new(&roots));
    let owns_this = crate::context_ops::with_scope(
        execution_context,
        function_id,
        match u16::try_from(scope_index) {
            Ok(index) => index,
            Err(_) => return NativeResultPair::miss(),
        },
        crate::context_ops::derived_this_slot,
    );
    let Ok(Ok(owns_this)) = owns_this else {
        return NativeResultPair::miss();
    };
    match interp.create_context_value(execution_context, function_id, scope_index, roots.value(0)) {
        Ok(value) => {
            if owns_this.is_some() {
                // SAFETY: the typed call root provider keeps this current frame
                // published. Allocation finished; this store cannot GC/reenter.
                if let Some(frame) = unsafe { ctx.current_frame().as_mut() }
                    && let Some(handle) = value.as_context()
                {
                    frame.publish_derived_this_context(function_id, handle);
                }
            }
            NativeResultPair::success(value)
        }
        Err(crate::VmError::OutOfMemory { .. }) => NativeResultPair::out_of_memory(),
        Err(_) => NativeResultPair::miss(),
    }
}

fn copy_context_alloc_inner(
    ctx: *mut RuntimeStubAllocContext,
    safepoint: SafepointId,
    source_bits: u64,
    padding0_bits: u64,
    padding1_bits: u64,
) -> NativeResultPair {
    if Value::from_abi_bits(source_bits).as_context().is_none() {
        return NativeResultPair::miss();
    }
    let Some(ctx) = alloc_context_mut(ctx) else {
        return NativeResultPair::miss();
    };
    let Some(interp) = alloc_interpreter_mut(ctx) else {
        return NativeResultPair::miss();
    };
    // SAFETY: `ctx` is the current allocating-stub call packet. Its safepoint
    // table and frame/spill windows stay published for this synchronous call.
    let Ok(roots) = (unsafe {
        alloc_value_stub_call_roots(
            ctx,
            safepoint,
            [
                Value::from_abi_bits(source_bits),
                Value::from_abi_bits(padding0_bits),
                Value::from_abi_bits(padding1_bits),
            ],
        )
    }) else {
        return NativeResultPair::miss();
    };
    let _call_roots_guard = interp
        .gc_heap
        .register_extra_roots(otter_gc::ExtraRoots::new(&roots));
    // SAFETY: the rooted argument slot stays registered with the heap for the
    // whole copy and holds the source context.
    match unsafe { interp.copy_context_from_slot(roots.value_slot(0)) } {
        Ok(context) => NativeResultPair::success(context),
        Err(crate::VmError::OutOfMemory { .. }) => NativeResultPair::out_of_memory(),
        Err(_) => NativeResultPair::miss(),
    }
}

/// Debug guard proving a `LeafNoAlloc` entry neither allocated nor triggered
/// a collection: the young/old allocation extents must be byte-identical on
/// exit. Release builds compile it away.
struct LeafNoAllocGuard {
    #[cfg(debug_assertions)]
    heap: *const otter_gc::GcHeap,
    #[cfg(debug_assertions)]
    extents: Option<(u64, u64)>,
}

impl LeafNoAllocGuard {
    #[cfg_attr(not(debug_assertions), allow(unused_variables))]
    fn new(heap: *const otter_gc::GcHeap) -> Self {
        Self {
            #[cfg(debug_assertions)]
            heap,
            #[cfg(debug_assertions)]
            extents: heap_ref(heap).map(Self::extents),
        }
    }

    #[cfg(debug_assertions)]
    fn extents(heap: &otter_gc::GcHeap) -> (u64, u64) {
        let stats = heap.stats();
        (
            stats.new_allocated_bytes as u64,
            stats.old_allocated_bytes as u64,
        )
    }
}

impl Drop for LeafNoAllocGuard {
    fn drop(&mut self) {
        #[cfg(debug_assertions)]
        {
            let after = heap_ref(self.heap).map(Self::extents);
            debug_assert_eq!(
                self.extents, after,
                "LeafNoAlloc stub allocated or triggered a collection"
            );
        }
    }
}

/// §7.1.2 ToBoolean over one raw operand word (`rhs_bits` is ignored).
/// Total for every value including heap cells; the only miss is a null heap
/// pointer (probe harnesses without a live isolate).
#[must_use]
pub extern "C" fn to_boolean_leaf(
    heap: *const otter_gc::GcHeap,
    value_bits: u64,
    _ignored: u64,
) -> NativeResultPair {
    let _guard = LeafNoAllocGuard::new(heap);
    let Some(heap) = heap_ref(heap) else {
        return NativeResultPair::miss();
    };
    let value = Value::from_abi_bits(value_bits);
    let truthy = value.to_boolean(heap);
    NativeResultPair::success(Value::boolean(truthy))
}

/// String internalization lookup for a keyed access: the atom the isolate's
/// name interner, read from the heap, holds for the content of the flat
/// string `key_bits` (the second argument is ignored), as a raw atom id. The
/// caller records it in the string's atom word. Flat content the interner
/// never saw answers [`UNINTERNED_KEY`]: no shaped object has that property,
/// and the caller records nothing. A rope (its units are not contiguous), a
/// lone surrogate or a heap no isolate owns misses; nothing allocates.
#[must_use]
pub extern "C" fn string_key_atom_leaf(
    heap: *const otter_gc::GcHeap,
    key_bits: u64,
    _ignored: u64,
) -> NativeResultPair {
    let _guard = LeafNoAllocGuard::new(heap);
    let Some(heap) = heap_ref(heap) else {
        return NativeResultPair::miss();
    };
    let Some(isolate) = crate::isolate_names::IsolateNames::get(heap) else {
        return NativeResultPair::miss();
    };
    let Some(key) = Value::from_abi_bits(key_bits).as_string(heap) else {
        return NativeResultPair::miss();
    };
    match crate::string::gc_body::lookup_atom_in_place(heap, key.handle(), isolate.names()) {
        Some(atom) if atom != crate::property_atom::AtomId::NONE => {
            NativeResultPair::success_bits(u64::from(atom.raw()))
        }
        Some(_) => NativeResultPair::success_bits(UNINTERNED_KEY),
        None => NativeResultPair::miss(),
    }
}

/// [`string_key_atom_leaf`]'s answer for flat key content the interner never
/// saw.
pub const UNINTERNED_KEY: u64 = u32::MAX as u64;

/// Complete a keyed load on a dictionary receiver by its String's already
/// recorded atom. Generated code owns the uninterned-name case, avoiding
/// a second content hash. Opaque receivers, accessors, indexed-looking
/// names and non-ordinary prototypes leave to the normal property owner.
#[must_use]
pub extern "C" fn keyed_named_load_leaf(
    heap: *const otter_gc::GcHeap,
    receiver_bits: u64,
    key_bits: u64,
) -> NativeResultPair {
    let _guard = LeafNoAllocGuard::new(heap);
    let Some(heap) = heap_ref(heap) else {
        return NativeResultPair::miss();
    };
    let (Some(object), Some(key)) = (
        Value::from_abi_bits(receiver_bits).as_object(),
        Value::from_abi_bits(key_bits).as_string(heap),
    ) else {
        return NativeResultPair::miss();
    };
    if !crate::object::is_dictionary(object, heap) {
        return NativeResultPair::miss();
    }
    let Some(atom) = heap.read_payload(key.handle(), crate::string::JsStringBody::cached_atom)
    else {
        return NativeResultPair::miss();
    };
    let Some(name) = crate::isolate_names::IsolateNames::get(heap)
        .and_then(|isolate| isolate.names().spelling(atom))
    else {
        return NativeResultPair::miss();
    };
    if name
        .as_bytes()
        .first()
        .is_none_or(|byte| byte.is_ascii_digit() || *byte == b'-')
    {
        return NativeResultPair::miss();
    }
    let key = crate::property_atom::AtomizedPropertyKey::new(
        crate::property_atom::PropertyAtom::new(atom),
        name,
    );
    crate::object::get_data_atom(object, heap, key)
        .map_or_else(NativeResultPair::miss, NativeResultPair::success)
}

/// A generated dictionary store already found and recorded the spelling's
/// atom. Complete the write without a collecting Set boundary if the receiver
/// and its reserved storage permit it.
extern "C" fn dictionary_string_store_leaf(
    heap: *mut otter_gc::GcHeap,
    receiver_bits: u64,
    key_bits: u64,
    value_bits: u64,
) -> NativeResultPair {
    let _guard = LeafNoAllocGuard::new(heap);
    let Some(heap) = heap_mut(heap) else {
        return NativeResultPair::miss();
    };
    let (Some(object), Some(key)) = (
        Value::from_abi_bits(receiver_bits).as_object(),
        Value::from_abi_bits(key_bits).as_string(heap),
    ) else {
        return NativeResultPair::miss();
    };
    let Some(atom) = heap.read_payload(key.handle(), crate::string::JsStringBody::cached_atom)
    else {
        return NativeResultPair::miss();
    };
    let Some(store) = crate::object::DictionaryStringStore::prepare(object, heap, atom) else {
        return NativeResultPair::miss();
    };
    store.commit(heap, atom, Value::from_abi_bits(value_bits));
    NativeResultPair::success(Value::undefined())
}

/// `typeof value === kind` (or its negation) for an `Op::TestTypeOf`
/// immediate: the cases generated code cannot decide from the value bits and
/// the cell's type tag alone (a callable plain object, a native function
/// that may be `[[IsHTMLDDA]]`, a proxy).
#[must_use]
pub extern "C" fn typeof_test_leaf(
    heap: *const otter_gc::GcHeap,
    value_bits: u64,
    test_word: u64,
) -> NativeResultPair {
    let _guard = LeafNoAllocGuard::new(heap);
    let Some(heap) = heap_ref(heap) else {
        return NativeResultPair::miss();
    };
    let Some(test) = otter_bytecode::TypeOfTest::decode(test_word as u32 as i32) else {
        return NativeResultPair::miss();
    };
    let kind = Value::from_abi_bits(value_bits).typeof_kind_with_heap(heap);
    NativeResultPair::success(Value::boolean((kind == test.kind) != test.negate))
}

/// Full f64 remainder over two operand words already guarded to be numbers
/// (the emitted int32 fast path handles the representable cases; this owns
/// doubles, zero divisors, and the `-0` results int32 cannot express).
/// A non-number operand misses so the interpreter owns coercion.
#[must_use]
pub extern "C" fn number_rem_leaf(
    heap: *const otter_gc::GcHeap,
    lhs_bits: u64,
    rhs_bits: u64,
) -> NativeResultPair {
    let _guard = LeafNoAllocGuard::new(heap);
    let lhs = Value::from_abi_bits(lhs_bits);
    let rhs = Value::from_abi_bits(rhs_bits);
    let (Some(a), Some(b)) = (lhs.as_number(), rhs.as_number()) else {
        return NativeResultPair::miss();
    };
    let rem = a.as_f64() % b.as_f64();
    NativeResultPair::success(Value::number(crate::NumberValue::Double(rem)))
}

/// Pure unboxed Number remainder for typed numeric machine code.
#[must_use]
pub extern "C" fn number_rem_f64_leaf(left: f64, right: f64) -> f64 {
    left % right
}

/// Pure unboxed ECMAScript Number exponentiation for typed machine code.
#[must_use]
/// `Math.<method>(left, right)` on doubles, as the native computes it; a
/// unary method reads `left` only. A discriminant that names no method, or
/// `Math.random` (not a pure function), answers NaN: generated code never
/// passes either.
pub extern "C" fn math_f64_leaf(method: u32, left: f64, right: f64) -> f64 {
    use otter_bytecode::method_id::MathMethod;
    match MathMethod::from_u32(method) {
        Some(MathMethod::Random) | None => f64::NAN,
        // The transcendental methods are the platform functions on doubles,
        // as the call path computes them.
        Some(MathMethod::Sin) => left.sin(),
        Some(MathMethod::Cos) => left.cos(),
        Some(MathMethod::Tan) => left.tan(),
        Some(MathMethod::Atan) => left.atan(),
        Some(MathMethod::Exp) => left.exp(),
        Some(MathMethod::Log) => left.ln(),
        Some(MathMethod::Atan2) => left.atan2(right),
        Some(
            method @ (MathMethod::Pow
            | MathMethod::Max
            | MathMethod::Min
            | MathMethod::Hypot
            | MathMethod::Imul),
        ) => crate::math::apply_f64(method, &[left, right]),
        Some(method) => crate::math::apply_f64(method, &[left]),
    }
}

pub extern "C" fn number_pow_f64_leaf(base: f64, exponent: f64) -> f64 {
    crate::number::pow(
        crate::NumberValue::Double(base),
        crate::NumberValue::Double(exponent),
    )
    .as_f64()
}

/// Pure unboxed ECMAScript ToInt32 conversion for typed machine code.
#[must_use]
pub extern "C" fn number_to_int32_f64_leaf(value: f64) -> u64 {
    u64::from(crate::number::to_int32(crate::NumberValue::Double(value)) as u32)
}

/// `String.prototype.charCodeAt` over a string receiver and an integral index.
/// Walks the body to the requested code unit without allocating; a non-string
/// receiver, a non-integral index, or an index outside `[0, len)` misses so the
/// general method path owns coercion and the NaN result.
#[must_use]
pub extern "C" fn string_char_code_at_leaf(
    heap: *const otter_gc::GcHeap,
    receiver_bits: u64,
    index_bits: u64,
) -> NativeResultPair {
    let _guard = LeafNoAllocGuard::new(heap);
    let Some(heap) = heap_ref(heap) else {
        return NativeResultPair::miss();
    };
    let receiver = Value::from_abi_bits(receiver_bits);
    let index = Value::from_abi_bits(index_bits);
    let (Some(string), Some(index)) = (receiver.as_string(heap), index.as_i32()) else {
        return NativeResultPair::miss();
    };
    // A rope must not be descended per index: the full path flattens it once.
    if index < 0 || !string.is_contiguous(heap) {
        return NativeResultPair::miss();
    }
    let Some(unit) = string.char_code_at(index as u32, heap) else {
        return NativeResultPair::miss();
    };
    NativeResultPair::success(Value::number(crate::NumberValue::from_i32(i32::from(unit))))
}

/// `String.prototype.charAt` over a contiguous string receiver and an int32
/// index: past either end the empty string, inside it the unit's string,
/// both the heap's shared bodies. A unit above Latin-1, which would
/// allocate, a non-int32 index or another receiver misses.
#[must_use]
pub extern "C" fn string_char_at_leaf(
    heap: *const otter_gc::GcHeap,
    receiver_bits: u64,
    index_bits: u64,
) -> NativeResultPair {
    let _guard = LeafNoAllocGuard::new(heap);
    let Some(heap) = heap_ref(heap) else {
        return NativeResultPair::miss();
    };
    let receiver = Value::from_abi_bits(receiver_bits);
    let index = Value::from_abi_bits(index_bits);
    let (Some(string), Some(index)) = (receiver.as_string(heap), index.as_i32()) else {
        return NativeResultPair::miss();
    };
    if !string.is_contiguous(heap) {
        return NativeResultPair::miss();
    }
    let unit = u32::try_from(index)
        .ok()
        .and_then(|index| string.char_code_at(index, heap));
    let shared = match unit {
        Some(unit) => crate::JsString::shared_unit_string(1, Some(unit), heap),
        None => crate::JsString::shared_unit_string(0, None, heap),
    };
    shared.map_or_else(NativeResultPair::miss, |shared| {
        NativeResultPair::success(Value::string(shared))
    })
}

/// `String.fromCharCode` of one Number: ToUint16 of it, whose one-unit
/// string is the heap's shared body when the unit is Latin-1. Any other
/// code misses.
#[must_use]
pub extern "C" fn string_from_char_code_leaf(
    heap: *const otter_gc::GcHeap,
    code_bits: u64,
    _unused: u64,
) -> NativeResultPair {
    let _guard = LeafNoAllocGuard::new(heap);
    let Some(heap) = heap_ref(heap) else {
        return NativeResultPair::miss();
    };
    let Some(code) = Value::from_abi_bits(code_bits).as_number() else {
        return NativeResultPair::miss();
    };
    crate::JsString::shared_unit_string(
        1,
        Some(crate::string::statics::number_code_unit(code)),
        heap,
    )
    .map_or_else(NativeResultPair::miss, |shared| {
        NativeResultPair::success(Value::string(shared))
    })
}

/// Resolve two operand words to a string receiver and a string argument, the
/// shape every two-string leaf probe below shares.
fn string_pair(
    heap: &otter_gc::GcHeap,
    receiver_bits: u64,
    arg_bits: u64,
) -> Option<(crate::JsString, crate::JsString)> {
    let receiver = Value::from_abi_bits(receiver_bits).as_string(heap)?;
    let argument = Value::from_abi_bits(arg_bits).as_string(heap)?;
    Some((receiver, argument))
}

/// `String.prototype.codePointAt` over a string receiver and an integral
/// index, resolving a surrogate pair to its scalar value. A non-string
/// receiver, a non-integral index, or an index outside `[0, len)` misses so
/// the general path owns coercion and the `undefined` result.
#[must_use]
pub extern "C" fn string_code_point_at_leaf(
    heap: *const otter_gc::GcHeap,
    receiver_bits: u64,
    index_bits: u64,
) -> NativeResultPair {
    let _guard = LeafNoAllocGuard::new(heap);
    let Some(heap) = heap_ref(heap) else {
        return NativeResultPair::miss();
    };
    let (Some(string), Some(index)) = (
        Value::from_abi_bits(receiver_bits).as_string(heap),
        Value::from_abi_bits(index_bits).as_i32(),
    ) else {
        return NativeResultPair::miss();
    };
    if index < 0 {
        return NativeResultPair::miss();
    }
    let index = index as u32;
    let Some(code_point) = string.code_point_at(index, heap) else {
        return NativeResultPair::miss();
    };
    NativeResultPair::success(Value::number(crate::NumberValue::from_i32(
        code_point as i32,
    )))
}

/// `String.prototype.indexOf` over two string operands, searching from index
/// zero. A non-string operand misses so the general path owns coercion.
#[must_use]
pub extern "C" fn string_index_of_leaf(
    heap: *const otter_gc::GcHeap,
    receiver_bits: u64,
    needle_bits: u64,
) -> NativeResultPair {
    let _guard = LeafNoAllocGuard::new(heap);
    let Some(heap) = heap_ref(heap) else {
        return NativeResultPair::miss();
    };
    let Some((haystack, needle)) = string_pair(heap, receiver_bits, needle_bits) else {
        return NativeResultPair::miss();
    };
    let Ok(found) = haystack.index_of(needle, 0, None, heap) else {
        return NativeResultPair::miss();
    };
    let position = found.map_or(-1, |index| index as i32);
    NativeResultPair::success(Value::number(crate::NumberValue::from_i32(position)))
}

/// `String.prototype.includes` over two string operands, searching from index
/// zero. A non-string operand misses so the general path owns coercion and the
/// RegExp-argument rejection.
#[must_use]
pub extern "C" fn string_includes_leaf(
    heap: *const otter_gc::GcHeap,
    receiver_bits: u64,
    needle_bits: u64,
) -> NativeResultPair {
    let _guard = LeafNoAllocGuard::new(heap);
    let Some(heap) = heap_ref(heap) else {
        return NativeResultPair::miss();
    };
    let Some((haystack, needle)) = string_pair(heap, receiver_bits, needle_bits) else {
        return NativeResultPair::miss();
    };
    let Ok(found) = haystack.index_of(needle, 0, None, heap) else {
        return NativeResultPair::miss();
    };
    NativeResultPair::success(Value::boolean(found.is_some()))
}

/// `String.prototype.startsWith` over two string operands, anchored at index
/// zero. A non-string operand misses so the general path owns coercion and the
/// RegExp-argument rejection.
#[must_use]
pub extern "C" fn string_starts_with_leaf(
    heap: *const otter_gc::GcHeap,
    receiver_bits: u64,
    prefix_bits: u64,
) -> NativeResultPair {
    let _guard = LeafNoAllocGuard::new(heap);
    let Some(heap) = heap_ref(heap) else {
        return NativeResultPair::miss();
    };
    let Some((string, prefix)) = string_pair(heap, receiver_bits, prefix_bits) else {
        return NativeResultPair::miss();
    };
    NativeResultPair::success(Value::boolean(string.starts_with(prefix, 0, heap)))
}

/// `String.prototype.endsWith` over two string operands, anchored at the
/// receiver's end. A non-string operand misses so the general path owns
/// coercion and the RegExp-argument rejection.
#[must_use]
pub extern "C" fn string_ends_with_leaf(
    heap: *const otter_gc::GcHeap,
    receiver_bits: u64,
    suffix_bits: u64,
) -> NativeResultPair {
    let _guard = LeafNoAllocGuard::new(heap);
    let Some(heap) = heap_ref(heap) else {
        return NativeResultPair::miss();
    };
    let Some((string, suffix)) = string_pair(heap, receiver_bits, suffix_bits) else {
        return NativeResultPair::miss();
    };
    let end = string.len();
    NativeResultPair::success(Value::boolean(string.ends_with(suffix, end, heap)))
}

/// §7.2.15 IsStrictlyEqual over two raw operand words. Total for every value
/// pair — numbers, strings (code-unit content), BigInts, and identity for
/// the remaining heap shapes — so the only miss is a null heap pointer
/// (probe harnesses without a live isolate).
#[must_use]
pub extern "C" fn strict_eq_leaf(
    heap: *const otter_gc::GcHeap,
    lhs_bits: u64,
    rhs_bits: u64,
) -> NativeResultPair {
    let _guard = LeafNoAllocGuard::new(heap);
    let Some(heap) = heap_ref(heap) else {
        return NativeResultPair::miss();
    };
    let lhs = Value::from_abi_bits(lhs_bits);
    let rhs = Value::from_abi_bits(rhs_bits);
    let eq = crate::abstract_ops::is_strictly_equal(&lhs, &rhs, heap);
    NativeResultPair::success(Value::boolean(eq))
}

/// §13.10.2 InstanceofOperator without running JavaScript. Use the
/// interpreter's default-handler proof and read the live Array prototype
/// even when its owner is an exotic object. A Proxy or any unresolved link
/// leaves the whole operation to the committed caller.
#[must_use]
pub extern "C" fn instanceof_leaf(
    thread: *const crate::native_abi::VmThread,
    value_bits: u64,
    target_bits: u64,
) -> NativeResultPair {
    let Some(vm) = thread_interpreter(thread) else {
        return NativeResultPair::miss();
    };
    let heap = &vm.gc_heap;
    let _guard = LeafNoAllocGuard::new(heap);
    let value = Value::from_abi_bits(value_bits);
    let target = Value::from_abi_bits(target_bits);
    if !value.is_object_type() {
        return if vm.inherits_default_has_instance(&target) {
            NativeResultPair::success(Value::boolean(false))
        } else {
            NativeResultPair::miss()
        };
    }
    let Some(prototype) = vm.fixed_has_instance_prototype(&target) else {
        return NativeResultPair::miss();
    };
    let mut current = value;
    for _ in 0..crate::object::PROTO_CHAIN_HARD_CAP {
        let next = if let Some(array) = current.as_array() {
            vm.array_prototype_value(array)
        } else if let Some(object) = current.as_object() {
            // A legacy callable object may resolve a separate function
            // prototype in the full object protocol.
            if crate::object_has_construct_slot(&current, heap) {
                return NativeResultPair::miss();
            }
            crate::object::prototype_value(object, heap).unwrap_or_else(Value::null)
        } else if let Some(next) = current
            .as_typed_array(heap)
            .and_then(|array| array.custom_proto(heap))
        {
            next
        } else {
            return NativeResultPair::miss();
        };
        if next == prototype || next.is_null() {
            return NativeResultPair::success(Value::boolean(next == prototype));
        }
        current = next;
    }
    NativeResultPair::miss()
}

/// One numeric unary builtin, reached through the declared leaf ABI.
///
/// The argument arrives already boxed; a non-numeric argument misses so the
/// call site falls through to ordinary dispatch rather than performing
/// coercion here, which could observe user code and is not a leaf operation.
fn math_unary_leaf(arg_bits: u64, op: fn(f64) -> f64) -> NativeResultPair {
    let Some(value) = Value::from_abi_bits(arg_bits).as_f64() else {
        return NativeResultPair::miss();
    };
    NativeResultPair::success(Value::number_f64(op(value)))
}

/// One numeric binary builtin, reached through the declared leaf ABI.
///
/// Both arguments arrive already boxed; either one non-numeric misses, for the
/// same reason the unary entry does — coercion can observe user code.
fn math_binary_leaf(lhs_bits: u64, rhs_bits: u64, op: fn(f64, f64) -> f64) -> NativeResultPair {
    let (Some(lhs), Some(rhs)) = (
        Value::from_abi_bits(lhs_bits).as_f64(),
        Value::from_abi_bits(rhs_bits).as_f64(),
    ) else {
        return NativeResultPair::miss();
    };
    NativeResultPair::success(Value::number_f64(op(lhs, rhs)))
}

/// §21.3.2.24 `Math.max` over two numbers.
///
/// `f64::max` is IEEE `maxNum`: it swallows a NaN operand and picks either
/// zero when the operands compare equal. JavaScript propagates NaN and orders
/// `-0` below `+0`, so the comparison is written out rather than delegated.
fn js_math_max(lhs: f64, rhs: f64) -> f64 {
    if lhs.is_nan() || rhs.is_nan() {
        return f64::NAN;
    }
    if rhs > lhs || (rhs == 0.0 && lhs == 0.0 && lhs.is_sign_negative()) {
        rhs
    } else {
        lhs
    }
}

/// §21.3.2.25 `Math.min` over two numbers, mirroring [`js_math_max`].
fn js_math_min(lhs: f64, rhs: f64) -> f64 {
    if lhs.is_nan() || rhs.is_nan() {
        return f64::NAN;
    }
    if rhs < lhs || (rhs == 0.0 && lhs == 0.0 && rhs.is_sign_negative()) {
        rhs
    } else {
        lhs
    }
}

/// Leaf ABI entry for `Math.abs`.
pub extern "C" fn math_abs_leaf(
    heap: *const otter_gc::GcHeap,
    arg_bits: u64,
    _unused: u64,
) -> NativeResultPair {
    let _guard = LeafNoAllocGuard::new(heap);
    math_unary_leaf(arg_bits, f64::abs)
}

/// Leaf ABI entry for `Math.floor`.
pub extern "C" fn math_floor_leaf(
    heap: *const otter_gc::GcHeap,
    arg_bits: u64,
    _unused: u64,
) -> NativeResultPair {
    let _guard = LeafNoAllocGuard::new(heap);
    math_unary_leaf(arg_bits, f64::floor)
}

/// Leaf ABI entry for `Math.sqrt`.
pub extern "C" fn math_sqrt_leaf(
    heap: *const otter_gc::GcHeap,
    arg_bits: u64,
    _unused: u64,
) -> NativeResultPair {
    let _guard = LeafNoAllocGuard::new(heap);
    math_unary_leaf(arg_bits, f64::sqrt)
}

/// Leaf ABI entry for two-argument `Math.max`.
pub extern "C" fn math_max_leaf(
    heap: *const otter_gc::GcHeap,
    lhs_bits: u64,
    rhs_bits: u64,
) -> NativeResultPair {
    let _guard = LeafNoAllocGuard::new(heap);
    math_binary_leaf(lhs_bits, rhs_bits, js_math_max)
}

/// Leaf ABI entry for two-argument `Math.min`.
pub extern "C" fn math_min_leaf(
    heap: *const otter_gc::GcHeap,
    lhs_bits: u64,
    rhs_bits: u64,
) -> NativeResultPair {
    let _guard = LeafNoAllocGuard::new(heap);
    math_binary_leaf(lhs_bits, rhs_bits, js_math_min)
}

/// One `Math` method over number arguments, reached through the declared
/// leaf ABI: the same arithmetic the native runs. A non-number argument
/// misses, because its coercion can observe user code.
fn math_method_leaf(
    method: otter_bytecode::method_id::MathMethod,
    words: &[u64],
) -> NativeResultPair {
    let mut numbers = smallvec::SmallVec::<[crate::number::NumberValue; 2]>::new();
    for &bits in words {
        let Some(number) = Value::from_abi_bits(bits).as_number() else {
            return NativeResultPair::miss();
        };
        numbers.push(number);
    }
    NativeResultPair::success(Value::number(crate::math::apply_numbers(method, &numbers)))
}

/// Leaf ABI entry for `Math.sin`.
pub extern "C" fn math_sin_leaf(
    heap: *const otter_gc::GcHeap,
    arg_bits: u64,
    _unused: u64,
) -> NativeResultPair {
    let _guard = LeafNoAllocGuard::new(heap);
    math_method_leaf(otter_bytecode::method_id::MathMethod::Sin, &[arg_bits])
}

/// Leaf ABI entry for `Math.cos`.
pub extern "C" fn math_cos_leaf(
    heap: *const otter_gc::GcHeap,
    arg_bits: u64,
    _unused: u64,
) -> NativeResultPair {
    let _guard = LeafNoAllocGuard::new(heap);
    math_method_leaf(otter_bytecode::method_id::MathMethod::Cos, &[arg_bits])
}

/// Leaf ABI entry for `Math.tan`.
pub extern "C" fn math_tan_leaf(
    heap: *const otter_gc::GcHeap,
    arg_bits: u64,
    _unused: u64,
) -> NativeResultPair {
    let _guard = LeafNoAllocGuard::new(heap);
    math_method_leaf(otter_bytecode::method_id::MathMethod::Tan, &[arg_bits])
}

/// Leaf ABI entry for `Math.atan`.
pub extern "C" fn math_atan_leaf(
    heap: *const otter_gc::GcHeap,
    arg_bits: u64,
    _unused: u64,
) -> NativeResultPair {
    let _guard = LeafNoAllocGuard::new(heap);
    math_method_leaf(otter_bytecode::method_id::MathMethod::Atan, &[arg_bits])
}

/// Leaf ABI entry for `Math.exp`.
pub extern "C" fn math_exp_leaf(
    heap: *const otter_gc::GcHeap,
    arg_bits: u64,
    _unused: u64,
) -> NativeResultPair {
    let _guard = LeafNoAllocGuard::new(heap);
    math_method_leaf(otter_bytecode::method_id::MathMethod::Exp, &[arg_bits])
}

/// Leaf ABI entry for `Math.log`.
pub extern "C" fn math_log_leaf(
    heap: *const otter_gc::GcHeap,
    arg_bits: u64,
    _unused: u64,
) -> NativeResultPair {
    let _guard = LeafNoAllocGuard::new(heap);
    math_method_leaf(otter_bytecode::method_id::MathMethod::Log, &[arg_bits])
}

/// Leaf ABI entry for `Math.ceil`.
pub extern "C" fn math_ceil_leaf(
    heap: *const otter_gc::GcHeap,
    arg_bits: u64,
    _unused: u64,
) -> NativeResultPair {
    let _guard = LeafNoAllocGuard::new(heap);
    math_method_leaf(otter_bytecode::method_id::MathMethod::Ceil, &[arg_bits])
}

/// Leaf ABI entry for `Math.round`.
pub extern "C" fn math_round_leaf(
    heap: *const otter_gc::GcHeap,
    arg_bits: u64,
    _unused: u64,
) -> NativeResultPair {
    let _guard = LeafNoAllocGuard::new(heap);
    math_method_leaf(otter_bytecode::method_id::MathMethod::Round, &[arg_bits])
}

/// Leaf ABI entry for `Math.trunc`.
pub extern "C" fn math_trunc_leaf(
    heap: *const otter_gc::GcHeap,
    arg_bits: u64,
    _unused: u64,
) -> NativeResultPair {
    let _guard = LeafNoAllocGuard::new(heap);
    math_method_leaf(otter_bytecode::method_id::MathMethod::Trunc, &[arg_bits])
}

/// Leaf ABI entry for two-argument `Math.atan2`.
pub extern "C" fn math_atan2_leaf(
    heap: *const otter_gc::GcHeap,
    lhs_bits: u64,
    rhs_bits: u64,
) -> NativeResultPair {
    let _guard = LeafNoAllocGuard::new(heap);
    math_method_leaf(
        otter_bytecode::method_id::MathMethod::Atan2,
        &[lhs_bits, rhs_bits],
    )
}

/// Leaf ABI entry for two-argument `Math.imul`.
pub extern "C" fn math_imul_leaf(
    heap: *const otter_gc::GcHeap,
    lhs_bits: u64,
    rhs_bits: u64,
) -> NativeResultPair {
    let _guard = LeafNoAllocGuard::new(heap);
    math_method_leaf(
        otter_bytecode::method_id::MathMethod::Imul,
        &[lhs_bits, rhs_bits],
    )
}

/// Leaf ABI entry for two-argument `Math.pow`.
pub extern "C" fn math_pow_leaf(
    heap: *const otter_gc::GcHeap,
    lhs_bits: u64,
    rhs_bits: u64,
) -> NativeResultPair {
    let _guard = LeafNoAllocGuard::new(heap);
    math_method_leaf(
        otter_bytecode::method_id::MathMethod::Pow,
        &[lhs_bits, rhs_bits],
    )
}

/// Leaf `parseInt` of an Int32 or a primitive string with a numeric radix.
/// A string's invalid spelling is a completed NaN. Wide magnitudes and
/// conversions that can reenter miss before effects.
pub extern "C" fn parse_int_leaf(
    heap: *const otter_gc::GcHeap,
    arg_bits: u64,
    radix_bits: u64,
) -> NativeResultPair {
    let _guard = LeafNoAllocGuard::new(heap);
    let radix = Value::from_abi_bits(radix_bits);
    let radix = if radix.is_undefined() {
        0
    } else if let Some(radix) = radix.as_number() {
        crate::number::bitwise::to_int32(radix)
    } else {
        return NativeResultPair::miss();
    };
    let value = Value::from_abi_bits(arg_bits);
    if matches!(radix, 0 | 10) && value.is_int32() {
        return NativeResultPair::success_bits(arg_bits);
    }
    let Some(heap) = heap_ref(heap) else {
        return NativeResultPair::miss();
    };
    let Some(string) = value.as_string(heap) else {
        return NativeResultPair::miss();
    };
    crate::number::parse::parse_int_string_exact(string, heap, radix)
        .map_or_else(NativeResultPair::miss, |number| {
            NativeResultPair::success(Value::number(number))
        })
}

/// Leaf `Number.isNaN`.
pub extern "C" fn number_is_nan_leaf(
    heap: *const otter_gc::GcHeap,
    arg_bits: u64,
    _unused: u64,
) -> NativeResultPair {
    let _guard = LeafNoAllocGuard::new(heap);
    number_predicate_leaf(arg_bits, f64::is_nan)
}

/// Leaf `Number.isFinite`.
pub extern "C" fn number_is_finite_leaf(
    heap: *const otter_gc::GcHeap,
    arg_bits: u64,
    _unused: u64,
) -> NativeResultPair {
    let _guard = LeafNoAllocGuard::new(heap);
    number_predicate_leaf(arg_bits, f64::is_finite)
}

/// Leaf `Number.isInteger`.
pub extern "C" fn number_is_integer_leaf(
    heap: *const otter_gc::GcHeap,
    arg_bits: u64,
    _unused: u64,
) -> NativeResultPair {
    let _guard = LeafNoAllocGuard::new(heap);
    number_predicate_leaf(arg_bits, |x| x.is_finite() && x.trunc() == x)
}

/// Leaf `Number.isSafeInteger`.
pub extern "C" fn number_is_safe_integer_leaf(
    heap: *const otter_gc::GcHeap,
    arg_bits: u64,
    _unused: u64,
) -> NativeResultPair {
    let _guard = LeafNoAllocGuard::new(heap);
    number_predicate_leaf(arg_bits, |x| {
        x.is_finite() && x.trunc() == x && x.abs() <= 9_007_199_254_740_991.0
    })
}

/// §21.1.2.{2,3,4,5}: a non-Number argument answers `false`; a Number
/// answers `test`.
fn number_predicate_leaf(arg_bits: u64, test: fn(f64) -> bool) -> NativeResultPair {
    let value = Value::from_abi_bits(arg_bits);
    NativeResultPair::success(Value::boolean(value.as_f64().is_some_and(test)))
}

/// Leaf `Array.isArray` (§7.2.2 IsArray); a Proxy, whose answer may throw,
/// misses.
pub extern "C" fn array_is_array_leaf(
    heap: *const otter_gc::GcHeap,
    arg_bits: u64,
    _unused: u64,
) -> NativeResultPair {
    let _guard = LeafNoAllocGuard::new(heap);
    let value = Value::from_abi_bits(arg_bits);
    if value.is_proxy() {
        return NativeResultPair::miss();
    }
    NativeResultPair::success(Value::boolean(value.as_array().is_some()))
}

/// Leaf `Object.is`: §7.2.11 SameValue, string and BigInt content compared
/// in place.
pub extern "C" fn object_is_leaf(
    heap: *const otter_gc::GcHeap,
    lhs_bits: u64,
    rhs_bits: u64,
) -> NativeResultPair {
    let _guard = LeafNoAllocGuard::new(heap);
    let Some(heap) = heap_ref(heap) else {
        return NativeResultPair::miss();
    };
    let lhs = Value::from_abi_bits(lhs_bits);
    let rhs = Value::from_abi_bits(rhs_bits);
    NativeResultPair::success(Value::boolean(crate::abstract_ops::same_value(
        &lhs, &rhs, heap,
    )))
}

/// Leaf `Object.getPrototypeOf` of an ordinary object whose
/// `[[GetPrototypeOf]]` is its stored prototype; anything else misses.
pub extern "C" fn object_get_prototype_of_leaf(
    heap: *const otter_gc::GcHeap,
    arg_bits: u64,
    _unused: u64,
) -> NativeResultPair {
    let _guard = LeafNoAllocGuard::new(heap);
    let Some(heap) = heap_ref(heap) else {
        return NativeResultPair::miss();
    };
    let Some(object) = Value::from_abi_bits(arg_bits).as_object() else {
        return NativeResultPair::miss();
    };
    if crate::object::state(object, heap).is_opaque()
        || crate::interp::helpers::object_has_construct_slot(&Value::object(object), heap)
    {
        return NativeResultPair::miss();
    }
    NativeResultPair::success(crate::object::prototype_value(object, heap).unwrap_or(Value::NULL))
}

/// Leaf `Number(value)` called on a Number, Boolean, `undefined` or `null`:
/// §21.1.1.1 ToNumeric without user code. Strings, BigInts, Symbols and
/// objects miss.
pub extern "C" fn number_call_leaf(
    heap: *const otter_gc::GcHeap,
    arg_bits: u64,
    _unused: u64,
) -> NativeResultPair {
    let _guard = LeafNoAllocGuard::new(heap);
    let value = Value::from_abi_bits(arg_bits);
    let number = if value.as_f64().is_some() {
        return NativeResultPair::success_bits(arg_bits);
    } else if let Some(flag) = value.as_boolean() {
        Value::number_i32(i32::from(flag))
    } else if value.is_undefined() {
        Value::number(crate::NumberValue::from_f64(f64::NAN))
    } else if value.is_null() {
        Value::number_i32(0)
    } else {
        return NativeResultPair::miss();
    };
    NativeResultPair::success(number)
}

/// Leaf `Map.prototype.get` probe.
///
/// Returns `Miss` when the receiver is not a Map or the key would need string
/// materialisation/flattening before a no-GC lookup is safe.
#[must_use]
pub extern "C" fn collection_map_get_leaf(
    heap: *const otter_gc::GcHeap,
    recv_bits: u64,
    key_bits: u64,
) -> NativeResultPair {
    let _guard = LeafNoAllocGuard::new(heap);
    collection_map_get_leaf_inner(heap, recv_bits, key_bits)
}

fn collection_map_get_leaf_inner(
    heap: *const otter_gc::GcHeap,
    recv_bits: u64,
    key_bits: u64,
) -> NativeResultPair {
    let Some(heap) = heap_ref(heap) else {
        return NativeResultPair::miss();
    };
    let recv = Value::from_abi_bits(recv_bits);
    let key = Value::from_abi_bits(key_bits);
    if !leaf_key_is_materialized(heap, key) {
        return NativeResultPair::miss();
    }
    let Some(map) = recv.as_map() else {
        return NativeResultPair::miss();
    };
    NativeResultPair::success(
        collections::map_get(map, heap, &key).unwrap_or_else(Value::undefined),
    )
}

/// Record one pointer store's write barrier from the parent's header address.
///
/// Generated code has already proven that the store needs the runtime: either
/// a marking cycle is in progress or the parent is an old, unrecorded object
/// with a nursery child. Nothing here allocates or re-enters, so the call site
/// publishes no safepoint.
pub extern "C" fn write_barrier_mutating(
    heap: *mut otter_gc::GcHeap,
    parent_header: u64,
    child_bits: u64,
) -> NativeResultPair {
    let Some(heap) = heap_mut(heap) else {
        return NativeResultPair::miss();
    };
    let child = Value::from_abi_bits(child_bits);
    // SAFETY: the emitted barrier derived this header from the receiver it is
    // storing into, under the same guard that proved the receiver's class.
    unsafe {
        heap.record_write_at(parent_header as *mut otter_gc::header::GcHeader, &child);
    }
    NativeResultPair::success(Value::undefined())
}

/// Barrier for a tagged element store generated code made into an ordinary
/// array's slab: `data` is the slab's element base, `index` the written slot.
pub extern "C" fn element_write_barrier_mutating(
    heap: *mut otter_gc::GcHeap,
    data: u64,
    index: u64,
    child_bits: u64,
) -> NativeResultPair {
    let Some(heap) = heap_mut(heap) else {
        return NativeResultPair::miss();
    };
    let child = Value::from_abi_bits(child_bits);
    // SAFETY: the emitted store proved the receiver an ordinary array with a
    // tagged dense prefix and `index` below its length, and read `data` from
    // its cached element base with no allocation in between.
    unsafe {
        crate::array::elements::record_generated_write(
            heap,
            data as *mut u8,
            index as usize,
            &child,
        );
    }
    NativeResultPair::success(Value::undefined())
}

/// Insert or overwrite one `Map` entry in place.
pub extern "C" fn collection_map_set_mutating(
    heap: *mut otter_gc::GcHeap,
    recv_bits: u64,
    key_bits: u64,
    value_bits: u64,
) -> NativeResultPair {
    collection_map_set_mutating_inner(heap, recv_bits, key_bits, value_bits)
}

fn collection_map_set_mutating_inner(
    heap: *mut otter_gc::GcHeap,
    recv_bits: u64,
    key_bits: u64,
    value_bits: u64,
) -> NativeResultPair {
    let Some(heap) = heap_mut(heap) else {
        return NativeResultPair::miss();
    };
    let recv = Value::from_abi_bits(recv_bits);
    let key = Value::from_abi_bits(key_bits);
    // A key needing materialization for SameValueZero would flatten a string,
    // which a leaf entry may not do.
    if !leaf_key_is_materialized(heap, key) {
        return NativeResultPair::miss();
    }
    let Some(map) = recv.as_map() else {
        return NativeResultPair::miss();
    };
    if collections::map_set_if_room(map, heap, key, Value::from_abi_bits(value_bits)) {
        NativeResultPair::success(recv)
    } else {
        NativeResultPair::miss()
    }
}

/// Leaf `Map.prototype.has` probe.
///
/// Returns `Miss` when the receiver is not a Map or the key would need string
/// materialisation/flattening before a no-GC lookup is safe.
#[must_use]
pub extern "C" fn collection_map_has_leaf(
    heap: *const otter_gc::GcHeap,
    recv_bits: u64,
    key_bits: u64,
) -> NativeResultPair {
    let _guard = LeafNoAllocGuard::new(heap);
    collection_map_has_leaf_inner(heap, recv_bits, key_bits)
}

fn collection_map_has_leaf_inner(
    heap: *const otter_gc::GcHeap,
    recv_bits: u64,
    key_bits: u64,
) -> NativeResultPair {
    let Some(heap) = heap_ref(heap) else {
        return NativeResultPair::miss();
    };
    let recv = Value::from_abi_bits(recv_bits);
    let key = Value::from_abi_bits(key_bits);
    if !leaf_key_is_materialized(heap, key) {
        return NativeResultPair::miss();
    }
    let Some(map) = recv.as_map() else {
        return NativeResultPair::miss();
    };
    NativeResultPair::success(Value::boolean(collections::map_has(map, heap, &key)))
}

/// Leaf `Set.prototype.has` probe.
///
/// Returns `Miss` when the receiver is not a Set or the key would need string
/// materialisation/flattening before a no-GC lookup is safe.
#[must_use]
pub extern "C" fn collection_set_has_leaf(
    heap: *const otter_gc::GcHeap,
    recv_bits: u64,
    key_bits: u64,
) -> NativeResultPair {
    let _guard = LeafNoAllocGuard::new(heap);
    collection_set_has_leaf_inner(heap, recv_bits, key_bits)
}

fn collection_set_has_leaf_inner(
    heap: *const otter_gc::GcHeap,
    recv_bits: u64,
    key_bits: u64,
) -> NativeResultPair {
    let Some(heap) = heap_ref(heap) else {
        return NativeResultPair::miss();
    };
    let recv = Value::from_abi_bits(recv_bits);
    let key = Value::from_abi_bits(key_bits);
    if !leaf_key_is_materialized(heap, key) {
        return NativeResultPair::miss();
    }
    let Some(set) = recv.as_set() else {
        return NativeResultPair::miss();
    };
    NativeResultPair::success(Value::boolean(collections::set_has(set, heap, &key)))
}

fn collection_map_set_alloc_inner(
    ctx: *mut RuntimeStubAllocContext,
    safepoint: SafepointId,
    recv_bits: u64,
    key_bits: u64,
    value_bits: u64,
) -> NativeResultPair {
    let Some(ctx) = alloc_context_mut(ctx) else {
        return NativeResultPair::miss();
    };
    let Some(interp) = alloc_interpreter_mut(ctx) else {
        return NativeResultPair::miss();
    };
    // SAFETY: `ctx` is the current allocating-stub call packet. Its safepoint
    // table and frame-slot window must remain live for this call.
    let Ok(roots) = (unsafe {
        alloc_value_stub_call_roots(
            ctx,
            safepoint,
            [
                Value::from_abi_bits(recv_bits),
                Value::from_abi_bits(key_bits),
                Value::from_abi_bits(value_bits),
            ],
        )
    }) else {
        return NativeResultPair::miss();
    };
    let _roots_guard = interp
        .gc_heap
        .register_extra_roots(otter_gc::ExtraRoots::new(&roots));
    (|| {
        let key = roots.value(1);
        if let Some(string) = key.as_string(&interp.gc_heap) {
            let _ = string.flatten_in_place(&mut interp.gc_heap);
        }
        let recv = roots.value(0);
        let key = roots.value(1);
        let value = roots.value(2);
        let Some(map) = recv.as_map() else {
            return NativeResultPair::miss();
        };
        match collections::map_set(map, &mut interp.gc_heap, key, value) {
            Ok(()) => NativeResultPair::success(roots.value(0)),
            Err(_) => NativeResultPair::out_of_memory(),
        }
    })()
}

fn collection_set_add_alloc_inner(
    ctx: *mut RuntimeStubAllocContext,
    safepoint: SafepointId,
    recv_bits: u64,
    value_bits: u64,
    unused_bits: u64,
) -> NativeResultPair {
    let Some(ctx) = alloc_context_mut(ctx) else {
        return NativeResultPair::miss();
    };
    let Some(interp) = alloc_interpreter_mut(ctx) else {
        return NativeResultPair::miss();
    };
    // SAFETY: `ctx` is the current allocating-stub call packet. Its safepoint
    // table and frame-slot window must remain live for this call.
    let Ok(roots) = (unsafe {
        alloc_value_stub_call_roots(
            ctx,
            safepoint,
            [
                Value::from_abi_bits(recv_bits),
                Value::from_abi_bits(value_bits),
                Value::from_abi_bits(unused_bits),
            ],
        )
    }) else {
        return NativeResultPair::miss();
    };
    let _roots_guard = interp
        .gc_heap
        .register_extra_roots(otter_gc::ExtraRoots::new(&roots));
    (|| {
        let value = roots.value(1);
        if let Some(string) = value.as_string(&interp.gc_heap) {
            let _ = string.flatten_in_place(&mut interp.gc_heap);
        }
        let recv = roots.value(0);
        let value = roots.value(1);
        let Some(set) = recv.as_set() else {
            return NativeResultPair::miss();
        };
        match collections::set_add(set, &mut interp.gc_heap, value) {
            Ok(()) => NativeResultPair::success(roots.value(0)),
            Err(_) => NativeResultPair::out_of_memory(),
        }
    })()
}

fn collection_map_get_alloc_inner(
    ctx: *mut RuntimeStubAllocContext,
    safepoint: SafepointId,
    recv_bits: u64,
    key_bits: u64,
    unused_bits: u64,
) -> NativeResultPair {
    let Some(ctx) = alloc_context_mut(ctx) else {
        return NativeResultPair::miss();
    };
    let Some(interp) = alloc_interpreter_mut(ctx) else {
        return NativeResultPair::miss();
    };
    // SAFETY: `ctx` is the current allocating-stub call packet. Its safepoint
    // table and frame-slot window must remain live for this call.
    let Ok(roots) = (unsafe {
        alloc_value_stub_call_roots(
            ctx,
            safepoint,
            [
                Value::from_abi_bits(recv_bits),
                Value::from_abi_bits(key_bits),
                Value::from_abi_bits(unused_bits),
            ],
        )
    }) else {
        return NativeResultPair::miss();
    };
    let _roots_guard = interp
        .gc_heap
        .register_extra_roots(otter_gc::ExtraRoots::new(&roots));
    (|| {
        let key = roots.value(1);
        if let Some(string) = key.as_string(&interp.gc_heap) {
            let _ = string.flatten_in_place(&mut interp.gc_heap);
        }
        let recv = roots.value(0);
        let key = roots.value(1);
        let Some(map) = recv.as_map() else {
            return NativeResultPair::miss();
        };
        NativeResultPair::success(
            collections::map_get(map, &interp.gc_heap, &key).unwrap_or_else(Value::undefined),
        )
    })()
}

fn collection_map_has_alloc_inner(
    ctx: *mut RuntimeStubAllocContext,
    safepoint: SafepointId,
    recv_bits: u64,
    key_bits: u64,
    unused_bits: u64,
) -> NativeResultPair {
    let Some(ctx) = alloc_context_mut(ctx) else {
        return NativeResultPair::miss();
    };
    let Some(interp) = alloc_interpreter_mut(ctx) else {
        return NativeResultPair::miss();
    };
    // SAFETY: `ctx` is the current allocating-stub call packet. Its safepoint
    // table and frame-slot window must remain live for this call.
    let Ok(roots) = (unsafe {
        alloc_value_stub_call_roots(
            ctx,
            safepoint,
            [
                Value::from_abi_bits(recv_bits),
                Value::from_abi_bits(key_bits),
                Value::from_abi_bits(unused_bits),
            ],
        )
    }) else {
        return NativeResultPair::miss();
    };
    let _roots_guard = interp
        .gc_heap
        .register_extra_roots(otter_gc::ExtraRoots::new(&roots));
    (|| {
        let key = roots.value(1);
        if let Some(string) = key.as_string(&interp.gc_heap) {
            let _ = string.flatten_in_place(&mut interp.gc_heap);
        }
        let recv = roots.value(0);
        let key = roots.value(1);
        let Some(map) = recv.as_map() else {
            return NativeResultPair::miss();
        };
        NativeResultPair::success(Value::boolean(collections::map_has(
            map,
            &interp.gc_heap,
            &key,
        )))
    })()
}

fn collection_set_has_alloc_inner(
    ctx: *mut RuntimeStubAllocContext,
    safepoint: SafepointId,
    recv_bits: u64,
    value_bits: u64,
    unused_bits: u64,
) -> NativeResultPair {
    let Some(ctx) = alloc_context_mut(ctx) else {
        return NativeResultPair::miss();
    };
    let Some(interp) = alloc_interpreter_mut(ctx) else {
        return NativeResultPair::miss();
    };
    // SAFETY: `ctx` is the current allocating-stub call packet. Its safepoint
    // table and frame-slot window must remain live for this call.
    let Ok(roots) = (unsafe {
        alloc_value_stub_call_roots(
            ctx,
            safepoint,
            [
                Value::from_abi_bits(recv_bits),
                Value::from_abi_bits(value_bits),
                Value::from_abi_bits(unused_bits),
            ],
        )
    }) else {
        return NativeResultPair::miss();
    };
    let _roots_guard = interp
        .gc_heap
        .register_extra_roots(otter_gc::ExtraRoots::new(&roots));
    (|| {
        let value = roots.value(1);
        if let Some(string) = value.as_string(&interp.gc_heap) {
            let _ = string.flatten_in_place(&mut interp.gc_heap);
        }
        let recv = roots.value(0);
        let value = roots.value(1);
        let Some(set) = recv.as_set() else {
            return NativeResultPair::miss();
        };
        NativeResultPair::success(Value::boolean(collections::set_has(
            set,
            &interp.gc_heap,
            &value,
        )))
    })()
}

fn collection_map_delete_alloc_inner(
    ctx: *mut RuntimeStubAllocContext,
    safepoint: SafepointId,
    recv_bits: u64,
    key_bits: u64,
    unused_bits: u64,
) -> NativeResultPair {
    let Some(ctx) = alloc_context_mut(ctx) else {
        return NativeResultPair::miss();
    };
    let Some(interp) = alloc_interpreter_mut(ctx) else {
        return NativeResultPair::miss();
    };
    // SAFETY: `ctx` is the current allocating-stub call packet. Its safepoint
    // table and frame-slot window must remain live for this call.
    let Ok(roots) = (unsafe {
        alloc_value_stub_call_roots(
            ctx,
            safepoint,
            [
                Value::from_abi_bits(recv_bits),
                Value::from_abi_bits(key_bits),
                Value::from_abi_bits(unused_bits),
            ],
        )
    }) else {
        return NativeResultPair::miss();
    };
    let _roots_guard = interp
        .gc_heap
        .register_extra_roots(otter_gc::ExtraRoots::new(&roots));
    (|| {
        let key = roots.value(1);
        if let Some(string) = key.as_string(&interp.gc_heap) {
            let _ = string.flatten_in_place(&mut interp.gc_heap);
        }
        let recv = roots.value(0);
        let key = roots.value(1);
        let Some(map) = recv.as_map() else {
            return NativeResultPair::miss();
        };
        NativeResultPair::success(Value::boolean(collections::map_delete(
            map,
            &mut interp.gc_heap,
            &key,
        )))
    })()
}

fn collection_set_delete_alloc_inner(
    ctx: *mut RuntimeStubAllocContext,
    safepoint: SafepointId,
    recv_bits: u64,
    value_bits: u64,
    unused_bits: u64,
) -> NativeResultPair {
    let Some(ctx) = alloc_context_mut(ctx) else {
        return NativeResultPair::miss();
    };
    let Some(interp) = alloc_interpreter_mut(ctx) else {
        return NativeResultPair::miss();
    };
    // SAFETY: `ctx` is the current allocating-stub call packet. Its safepoint
    // table and frame-slot window must remain live for this call.
    let Ok(roots) = (unsafe {
        alloc_value_stub_call_roots(
            ctx,
            safepoint,
            [
                Value::from_abi_bits(recv_bits),
                Value::from_abi_bits(value_bits),
                Value::from_abi_bits(unused_bits),
            ],
        )
    }) else {
        return NativeResultPair::miss();
    };
    let _roots_guard = interp
        .gc_heap
        .register_extra_roots(otter_gc::ExtraRoots::new(&roots));
    (|| {
        let value = roots.value(1);
        if let Some(string) = value.as_string(&interp.gc_heap) {
            let _ = string.flatten_in_place(&mut interp.gc_heap);
        }
        let recv = roots.value(0);
        let value = roots.value(1);
        let Some(set) = recv.as_set() else {
            return NativeResultPair::miss();
        };
        NativeResultPair::success(Value::boolean(collections::set_delete(
            set,
            &mut interp.gc_heap,
            &value,
        )))
    })()
}

fn array_construct_alloc_inner(
    ctx: *mut RuntimeStubAllocContext,
    safepoint: SafepointId,
    length_bits: u64,
    padding0_bits: u64,
    padding1_bits: u64,
) -> NativeResultPair {
    let Some(length) = Value::from_abi_bits(length_bits).as_i32() else {
        return NativeResultPair::miss();
    };
    let Ok(length) = u32::try_from(length) else {
        return NativeResultPair::miss();
    };
    let Some(ctx) = alloc_context_mut(ctx) else {
        return NativeResultPair::miss();
    };
    let Some(interp) = alloc_interpreter_mut(ctx) else {
        return NativeResultPair::miss();
    };
    let frame = ctx.current_frame();
    if frame.is_null() {
        return NativeResultPair::miss();
    }
    // The Array takes the realm of the function the site is in. A body is
    // inlined only into a caller of its own realm, so the compiled frame's
    // function answers for every inlined site too.
    // SAFETY: the packet's current frame stays published for this synchronous call.
    let function_id = unsafe { (*frame).header.function_id };
    // SAFETY: `ctx` is the current allocating-stub call packet. Its safepoint
    // table and frame/spill windows stay published for this synchronous call.
    let Ok(roots) = (unsafe {
        alloc_value_stub_call_roots(
            ctx,
            safepoint,
            [
                Value::from_abi_bits(length_bits),
                Value::from_abi_bits(padding0_bits),
                Value::from_abi_bits(padding1_bits),
            ],
        )
    }) else {
        return NativeResultPair::miss();
    };
    let _call_roots_guard = interp
        .gc_heap
        .register_extra_roots(otter_gc::ExtraRoots::new(&roots));
    match interp.array_construct_length_runtime_rooted(function_id, length) {
        Ok(array) => NativeResultPair::success(array),
        Err(crate::VmError::OutOfMemory { .. }) => NativeResultPair::out_of_memory(),
        Err(_) => NativeResultPair::miss(),
    }
}

fn rest_array_alloc_inner(
    ctx: *mut RuntimeStubAllocContext,
    safepoint: SafepointId,
    formals_bits: u64,
    padding0_bits: u64,
    padding1_bits: u64,
) -> NativeResultPair {
    let Some(formals) = Value::from_abi_bits(formals_bits)
        .as_i32()
        .and_then(|formals| usize::try_from(formals).ok())
    else {
        return NativeResultPair::miss();
    };
    let Some(ctx) = alloc_context_mut(ctx) else {
        return NativeResultPair::miss();
    };
    let Some(interp) = alloc_interpreter_mut(ctx) else {
        return NativeResultPair::miss();
    };
    let frame = ctx.current_frame();
    if frame.is_null() {
        return NativeResultPair::miss();
    }
    // SAFETY: `ctx` is the current allocating-stub call packet. Its safepoint
    // table and frame/spill windows stay published for this synchronous call.
    let Ok(roots) = (unsafe {
        alloc_value_stub_call_roots(
            ctx,
            safepoint,
            [
                Value::from_abi_bits(formals_bits),
                Value::from_abi_bits(padding0_bits),
                Value::from_abi_bits(padding1_bits),
            ],
        )
    }) else {
        return NativeResultPair::miss();
    };
    let _call_roots_guard = interp
        .gc_heap
        .register_extra_roots(otter_gc::ExtraRoots::new(&roots));
    // SAFETY: the packet's current frame stays published for this synchronous call.
    let frame = crate::ActiveFrameRef::from_frame(unsafe { &*frame });
    let Ok(mut values) = (formals..frame.incoming_argument_count().max(formals))
        .map(|index| frame.incoming_argument(index))
        .collect::<Result<smallvec::SmallVec<[Value; 8]>, _>>()
    else {
        return NativeResultPair::miss();
    };
    match crate::array::from_values_with_roots(
        &mut interp.gc_heap,
        &mut values,
        otter_gc::SitePlacement::Young(0),
        &mut |_| {},
    ) {
        Ok(array) => NativeResultPair::success(Value::array(array)),
        Err(_) => NativeResultPair::out_of_memory(),
    }
}

/// `true` when a dense-array receiver still satisfies the `push` / `pop` fast
/// path over `[start, end)`.
///
/// Generated code proves the receiver is an ordinary dense array with the
/// original `%Array.prototype%` builtin in its slot. It cannot see the
/// remaining spec preconditions — a writable `length`, extensibility, an
/// accessor or attribute override in range, or the dense-size cap — so the
/// stub re-checks them and misses instead of falling back internally.
/// The callable has already been resolved: named expando storage does not
/// participate in these indexed effects.
fn dense_range_is_fast(
    arr: crate::array::JsArray,
    heap: &otter_gc::GcHeap,
    start: usize,
    end: usize,
) -> bool {
    // Shared boilerplate storage is copied out by the ordinary dispatch, so
    // compiled code never sees a leaf move the element base.
    crate::array::is_ordinary_indexed(arr, heap)
        && !crate::array::has_shared_elements(arr, heap)
        && crate::array::length_writable(arr, heap)
        && crate::array::can_fast_fill_dense_range(arr, heap, start, end)
}

/// [`crate::array::plain_dense_position`] of the argument in a receiver
/// Array; anything else misses.
fn array_search_leaf(
    heap: *const otter_gc::GcHeap,
    recv_bits: u64,
    value_bits: u64,
    matches: fn(&Value, &Value, &otter_gc::GcHeap) -> bool,
) -> Option<i32> {
    let heap = heap_ref(heap)?;
    let arr = Value::from_abi_bits(recv_bits).as_array()?;
    let target = Value::from_abi_bits(value_bits);
    crate::array::plain_dense_position(arr, heap, |element| matches(element, &target, heap))
}

/// Leaf `Array.prototype.indexOf` of one value: IsStrictlyEqual from index
/// zero over a hole-free plain dense array.
#[must_use]
pub extern "C" fn array_index_of_leaf(
    heap: *const otter_gc::GcHeap,
    recv_bits: u64,
    value_bits: u64,
) -> NativeResultPair {
    let _guard = LeafNoAllocGuard::new(heap);
    let index_of = || {
        let heap = heap_ref(heap)?;
        let arr = Value::from_abi_bits(recv_bits).as_array()?;
        let matcher =
            crate::abstract_ops::StrictMatcher::new(Value::from_abi_bits(value_bits), heap);
        let found = crate::array::plain_dense_index_of(arr, heap, &matcher, 0)?;
        found.map_or(Some(-1), |index| i32::try_from(index).ok())
    };
    index_of().map_or_else(NativeResultPair::miss, |index| {
        NativeResultPair::success(Value::number(crate::NumberValue::from_i32(index)))
    })
}

/// Leaf `Object.prototype.hasOwnProperty(key)` with an object receiver whose
/// own lookup is its named slots and a flat string key. Every own string key
/// of such an object is an interned name, so a key no name spells is absent
/// and any other reads the own slots by its atom. Any other receiver or key
/// misses, with nothing observed.
#[must_use]
pub extern "C" fn object_has_own_property_leaf(
    heap: *const otter_gc::GcHeap,
    recv_bits: u64,
    key_bits: u64,
) -> NativeResultPair {
    let _guard = LeafNoAllocGuard::new(heap);
    let has_own = || {
        let heap = heap_ref(heap)?;
        let obj = Value::from_abi_bits(recv_bits).as_object()?;
        let key = Value::from_abi_bits(key_bits).as_string(heap)?;
        if !key.is_flat_or_latin1(heap)
            || !crate::object_statics::has_ordinary_own_lookup(obj, heap)
        {
            return None;
        }
        let names = crate::isolate_names::names(heap);
        let atom = heap
            .read_payload(key.handle(), crate::string::JsStringBody::cached_atom)
            .or_else(|| crate::string::gc_body::lookup_atom_in_place(heap, key.handle(), names))
            .filter(|&atom| atom != crate::property_atom::AtomId::NONE);
        let Some(atom) = atom else {
            return Some(false);
        };
        let name = names.spelling(atom)?.clone();
        let lookup = crate::object::lookup_own_atom(
            obj,
            heap,
            crate::property_atom::AtomizedPropertyKey::new(
                crate::property_atom::PropertyAtom::new(atom),
                &name,
            ),
        )
        .lookup;
        Some(!matches!(lookup, crate::object::PropertyLookup::Absent))
    };
    has_own().map_or_else(NativeResultPair::miss, |present| {
        NativeResultPair::success(Value::boolean(present))
    })
}

/// Leaf `Array.prototype.includes` of one value: SameValueZero from index
/// zero over a hole-free plain dense array.
#[must_use]
pub extern "C" fn array_includes_leaf(
    heap: *const otter_gc::GcHeap,
    recv_bits: u64,
    value_bits: u64,
) -> NativeResultPair {
    let _guard = LeafNoAllocGuard::new(heap);
    array_search_leaf(
        heap,
        recv_bits,
        value_bits,
        crate::abstract_ops::same_value_zero,
    )
    .map_or_else(NativeResultPair::miss, |index| {
        NativeResultPair::success(Value::boolean(index >= 0))
    })
}

/// Leaf `Array.prototype.pop` over a dense array.
///
/// Truncation drops one reference and refreshes the cached element base and
/// length; it never allocates, so no safepoint or rooting packet is needed.
#[must_use]
pub extern "C" fn array_pop_leaf(
    heap: *mut otter_gc::GcHeap,
    recv_bits: u64,
    _unused_bits: u64,
) -> NativeResultPair {
    array_pop_leaf_inner(heap, recv_bits)
}

fn array_pop_leaf_inner(heap: *mut otter_gc::GcHeap, recv_bits: u64) -> NativeResultPair {
    let Some(heap) = heap_mut(heap) else {
        return NativeResultPair::miss();
    };
    let Some(arr) = Value::from_abi_bits(recv_bits).as_array() else {
        return NativeResultPair::miss();
    };
    let len = crate::array::len(arr, heap);
    // The last index must be a present own element: a hole would make the
    // spec's `Get` read an inherited value off the prototype chain.
    if len == 0
        || !crate::array::has_own_element(arr, heap, len - 1)
        || !dense_range_is_fast(arr, heap, len - 1, len)
    {
        return NativeResultPair::miss();
    }
    NativeResultPair::success(crate::array::pop(arr, heap))
}

/// Leaf `Array.prototype.push` without collection or a slab move.
///
/// The caller proved the array-index accessor protector intact, so no
/// prototype in the chain carries an indexed accessor the new index could
/// reach. The most recent private young slab may grow within its own LAB.
/// A refusal leaves the operation to ordinary dispatch.
#[must_use]
pub extern "C" fn array_push_leaf(
    heap: *mut otter_gc::GcHeap,
    recv_bits: u64,
    value_bits: u64,
) -> NativeResultPair {
    array_push_leaf_inner(heap, recv_bits, value_bits)
}

fn array_push_leaf_inner(
    heap: *mut otter_gc::GcHeap,
    recv_bits: u64,
    value_bits: u64,
) -> NativeResultPair {
    let Some(heap) = heap_mut(heap) else {
        return NativeResultPair::miss();
    };
    let Some(arr) = Value::from_abi_bits(recv_bits).as_array() else {
        return NativeResultPair::miss();
    };
    match crate::array::try_push_without_collection(arr, heap, Value::from_abi_bits(value_bits)) {
        Some(new_len) => NativeResultPair::success(Value::number_i32(new_len as i32)),
        None => NativeResultPair::miss(),
    }
}

/// Leaf `Array.prototype.shift` over a dense array.
#[must_use]
pub extern "C" fn array_shift_leaf(
    heap: *mut otter_gc::GcHeap,
    recv_bits: u64,
    _unused_bits: u64,
) -> NativeResultPair {
    array_shift_leaf_inner(heap, recv_bits)
}

/// Longest array whose holes [`array_shift_leaf`] scans before shifting.
const SHIFT_LEAF_SCAN_LIMIT: usize = 128;

fn array_shift_leaf_inner(heap: *mut otter_gc::GcHeap, recv_bits: u64) -> NativeResultPair {
    let Some(heap) = heap_mut(heap) else {
        return NativeResultPair::miss();
    };
    let Some(arr) = Value::from_abi_bits(recv_bits).as_array() else {
        return NativeResultPair::miss();
    };
    let len = crate::array::len(arr, heap);
    // Every moved index must be a present own element: a hole anywhere in the
    // range would make the spec's per-index `Get` read an inherited value.
    // This leaf cannot see the prototype-index protector that would excuse
    // the scan, so a long array goes to the method, which can.
    if len == 0
        || len > SHIFT_LEAF_SCAN_LIMIT
        || !crate::array::is_fully_dense(arr, heap)
        || !dense_range_is_fast(arr, heap, 0, len)
    {
        return NativeResultPair::miss();
    }
    NativeResultPair::success(crate::array::dense_shift(arr, heap))
}

/// Allocating `Array.prototype.unshift` over a dense array.
#[must_use]
pub extern "C" fn array_unshift_alloc(
    ctx: *mut RuntimeStubAllocContext,
    safepoint: SafepointId,
    recv_bits: u64,
    value_bits: u64,
    unused_bits: u64,
) -> NativeResultPair {
    record_alloc_value_stub_result(
        ctx,
        array_unshift_alloc_inner(ctx, safepoint, recv_bits, value_bits, unused_bits),
    )
}

fn array_unshift_alloc_inner(
    ctx: *mut RuntimeStubAllocContext,
    safepoint: SafepointId,
    recv_bits: u64,
    value_bits: u64,
    unused_bits: u64,
) -> NativeResultPair {
    let Some(ctx) = alloc_context_mut(ctx) else {
        return NativeResultPair::miss();
    };
    let Some(interp) = alloc_interpreter_mut(ctx) else {
        return NativeResultPair::miss();
    };
    // Head insertion creates a fresh trailing index, so the realm
    // indexed-accessor protector gates it exactly as it gates `push`.
    if interp.array_index_accessor_protector {
        return NativeResultPair::miss();
    }
    // SAFETY: `ctx` is the current allocating-stub call packet. Its safepoint
    // table and frame-slot window must remain live for this call.
    let Ok(roots) = (unsafe {
        alloc_value_stub_call_roots(
            ctx,
            safepoint,
            [
                Value::from_abi_bits(recv_bits),
                Value::from_abi_bits(value_bits),
                Value::from_abi_bits(unused_bits),
            ],
        )
    }) else {
        return NativeResultPair::miss();
    };
    let _roots_guard = interp
        .gc_heap
        .register_extra_roots(otter_gc::ExtraRoots::new(&roots));
    let Some(arr) = roots.value(0).as_array() else {
        return NativeResultPair::miss();
    };
    let len = crate::array::len(arr, &interp.gc_heap);
    if !crate::array::is_fully_dense(arr, &interp.gc_heap)
        || !dense_range_is_fast(arr, &interp.gc_heap, len, len + 1)
    {
        return NativeResultPair::miss();
    }
    let value = roots.value(1);
    let mut visit = |visitor: &mut dyn FnMut(*mut otter_gc::raw::RawGc)| {
        roots.value(0).trace_value_slots(visitor);
        value.trace_value_slots(visitor);
    };
    match crate::array::dense_unshift_with_roots(arr, &mut interp.gc_heap, value, &mut visit) {
        Ok(new_len) => {
            NativeResultPair::success(Value::number(crate::NumberValue::from_f64(new_len as f64)))
        }
        Err(_) => NativeResultPair::out_of_memory(),
    }
}

/// Allocating `Array.prototype.push` over a dense array: the push the leaf
/// refused because the dense storage was full, growing it. A private
/// sequential writer may pass its expected final length as a reserve hint.
#[must_use]
pub extern "C" fn array_push_alloc(
    ctx: *mut RuntimeStubAllocContext,
    safepoint: SafepointId,
    recv_bits: u64,
    value_bits: u64,
    reserve_bits: u64,
) -> NativeResultPair {
    record_alloc_value_stub_result(
        ctx,
        array_push_alloc_inner(ctx, safepoint, recv_bits, value_bits, reserve_bits),
    )
}

fn array_push_alloc_inner(
    ctx: *mut RuntimeStubAllocContext,
    safepoint: SafepointId,
    recv_bits: u64,
    value_bits: u64,
    reserve_bits: u64,
) -> NativeResultPair {
    let Some(ctx) = alloc_context_mut(ctx) else {
        return NativeResultPair::miss();
    };
    let Some(interp) = alloc_interpreter_mut(ctx) else {
        return NativeResultPair::miss();
    };
    // The new trailing index is an ordinary addition only while no indexed
    // accessor exists in the realm.
    if interp.array_index_accessor_protector {
        return NativeResultPair::miss();
    }
    // SAFETY: `ctx` is the current allocating-stub call packet. Its safepoint
    // table and frame-slot window must remain live for this call.
    let Ok(roots) = (unsafe {
        alloc_value_stub_call_roots(
            ctx,
            safepoint,
            [
                Value::from_abi_bits(recv_bits),
                Value::from_abi_bits(value_bits),
                Value::from_abi_bits(reserve_bits),
            ],
        )
    }) else {
        return NativeResultPair::miss();
    };
    let _roots_guard = interp
        .gc_heap
        .register_extra_roots(otter_gc::ExtraRoots::new(&roots));
    let Some(arr) = roots.value(0).as_array() else {
        return NativeResultPair::miss();
    };
    let len = crate::array::len(arr, &interp.gc_heap);
    if !dense_range_is_fast(arr, &interp.gc_heap, len, len + 1) {
        return NativeResultPair::miss();
    }
    let value = roots.value(1);
    let mut visit = |visitor: &mut dyn FnMut(*mut otter_gc::raw::RawGc)| {
        roots.value(0).trace_value_slots(visitor);
        value.trace_value_slots(visitor);
    };
    let reserve = if len == 0 && value.is_int32() {
        roots.value(2).as_i32().unwrap_or(0).clamp(0, 32 * 1024) as usize
    } else {
        0
    };
    match crate::array::push_with_roots(arr, &mut interp.gc_heap, value, reserve, &mut visit) {
        Ok(new_len) => {
            NativeResultPair::success(Value::number(crate::NumberValue::from_f64(new_len as f64)))
        }
        Err(_) => NativeResultPair::out_of_memory(),
    }
}

fn heap_mut(heap: *mut otter_gc::GcHeap) -> Option<&'static mut otter_gc::GcHeap> {
    if heap.is_null() {
        return None;
    }
    // SAFETY: runtime stub callers pass the current isolate heap pointer.
    // Mutating leaf stubs neither allocate nor retain it, so the exclusive
    // borrow lasts only for this call.
    Some(unsafe { &mut *heap })
}

fn heap_ref(heap: *const otter_gc::GcHeap) -> Option<&'static otter_gc::GcHeap> {
    if heap.is_null() {
        return None;
    }
    // SAFETY: runtime stub callers pass the current isolate heap pointer and
    // leaf stubs neither allocate nor retain it. The returned reference is used
    // only for this call.
    Some(unsafe { &*heap })
}

fn alloc_context_mut(
    ctx: *mut RuntimeStubAllocContext,
) -> Option<&'static mut RuntimeStubAllocContext> {
    if ctx.is_null() {
        return None;
    }
    // SAFETY: allocating-stub callers pass a live context packet for the
    // duration of the call and the stub never retains this reference.
    Some(unsafe { &mut *ctx })
}

fn interpreter_mut(vm: *mut std::ffi::c_void) -> Option<&'static mut Interpreter> {
    if vm.is_null() {
        return None;
    }
    // SAFETY: `RuntimeStubAllocContext.vm` is the current isolate
    // `Interpreter` pointer. The stub executes synchronously on the mutator
    // thread and does not retain the reference.
    Some(unsafe { &mut *(vm as *mut Interpreter) })
}

fn alloc_interpreter_mut(ctx: &RuntimeStubAllocContext) -> Option<&'static mut Interpreter> {
    if ctx.thread.is_null() {
        return None;
    }
    // SAFETY: allocating stubs execute synchronously while the JIT entry keeps
    // both the VmThread and its VM-owned reentry record live.
    let thread = unsafe { &*ctx.thread };
    if thread.runtime_context == 0 {
        return None;
    }
    // SAFETY: `runtime_context` is published from a live VmRuntimeActivation value.
    let reentry = unsafe { &*(thread.runtime_context as *const crate::jit::VmRuntimeActivation) };
    interpreter_mut(reentry.vm_ptr().cast())
}

/// The execution context of the compiled activation making this allocating
/// call. Function ids resolve through its code space, so a callee in a
/// sibling chunk still finds its scope table.
fn alloc_execution_context(
    ctx: &RuntimeStubAllocContext,
) -> Option<&'static crate::ExecutionContext> {
    if ctx.thread.is_null() {
        return None;
    }
    // SAFETY: allocating stubs execute synchronously while the JIT entry keeps
    // both the VmThread and its VM-owned reentry record live.
    let thread = unsafe { &*ctx.thread };
    if thread.runtime_context == 0 {
        return None;
    }
    // SAFETY: `runtime_context` is published from a live VmRuntimeActivation
    // whose context outlives the compiled entry.
    let reentry = unsafe { &*(thread.runtime_context as *const crate::jit::VmRuntimeActivation) };
    // SAFETY: as above; the context pointer is null or live.
    unsafe { reentry.context.as_ref() }
}

unsafe fn alloc_value_stub_call_roots<'a>(
    ctx: &'a RuntimeStubAllocContext,
    safepoint: SafepointId,
    values: [Value; 3],
) -> Result<AllocValueStubCallRoots<'a>, AllocSafepointRootError> {
    // SAFETY: forwarded from this helper's caller.
    let frame_roots = unsafe { AllocSafepointFrameRoots::new(ctx, safepoint)? };
    Ok(AllocValueStubCallRoots::new(frame_roots, values))
}

fn leaf_key_is_materialized(heap: &otter_gc::GcHeap, key: Value) -> bool {
    key.as_string(heap)
        .is_none_or(|string| string.is_flat_or_latin1(heap))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_abi::{
        Frame, NO_FRAME_STATE, NativeFrameFlags, NativeFrameKind, NativeResultStatus, SpillRoots,
        VmFrameHeader, VmThread,
    };
    use otter_gc::ExtraRootSource;

    fn n(i: i32) -> Value {
        Value::number_i32(i)
    }

    fn probe_status(result: NativeResultPair) -> NativeResultStatus {
        result
            .validate(NativeResultDomain::Probe)
            .expect("valid probe result")
    }

    fn probe_value(result: NativeResultPair) -> Option<Value> {
        (probe_status(result) == NativeResultStatus::Success).then(|| result.payload_value())
    }

    fn young_object_value(heap: &mut otter_gc::GcHeap) -> Value {
        let mut no_roots = |_visitor: &mut dyn FnMut(*mut otter_gc::raw::RawGc)| {};
        Value::object(crate::object::alloc_fixture_object_with_roots(heap, &mut no_roots).unwrap())
    }

    #[repr(C)]
    struct TestSafepoints {
        records: *const SafepointRecord,
        count: u32,
    }

    unsafe extern "C" fn resolve_test_safepoint(
        context: u64,
        code_object_id: u64,
        safepoint_id: SafepointId,
    ) -> *const SafepointRecord {
        if context == 0 || code_object_id != 1 {
            return std::ptr::null();
        }
        // SAFETY: test_alloc_context leaks this bounded fixture for the test process.
        let active = unsafe { &*(context as *const TestSafepoints) };
        let records = unsafe { std::slice::from_raw_parts(active.records, active.count as usize) };
        records
            .iter()
            .find(|record| record.id == safepoint_id)
            .map_or(std::ptr::null(), std::ptr::from_ref)
    }

    fn test_alloc_context(
        vm: *mut Interpreter,
        slots: &mut [u64],
        records: &[SafepointRecord],
        safepoint_id: SafepointId,
    ) -> RuntimeStubAllocContext {
        let records: &'static [SafepointRecord] = Box::leak(records.to_vec().into_boxed_slice());
        let active = Box::leak(Box::new(TestSafepoints {
            records: records.as_ptr(),
            count: records.len() as u32,
        }));
        let registry = Box::leak(Box::new(CodeRegistryView {
            context: std::ptr::from_ref(active) as u64,
            resolve_safepoint: resolve_test_safepoint as *const () as u64,
            function_entries: 0,
            function_entry_count: 0,
            resolve_return_pc: 0,
        }));
        let reentry = Box::leak(Box::new(crate::jit::VmRuntimeActivation::for_test(vm)));
        let native_frame = Frame::new(
            VmFrameHeader {
                function_id: 0,
                pc: 0,
                register_count: slots.len() as u16,
                kind: NativeFrameKind::Baseline,
                flags: NativeFrameFlags::from_bits(NativeFrameFlags::HAS_SAFEPOINTS),
            },
            slots.as_mut_ptr() as u64,
            Value::function(0),
            Value::undefined(),
        );
        let frame = Box::leak(Box::new(native_frame));
        frame.code_object_id = 1;
        if !vm.is_null() {
            // Production publishes the calling frame; the collector traces
            // its canonical window, which no safepoint record names.
            // SAFETY: the leaked frame and the caller's slot window outlive
            // every collection the test runs through this interpreter.
            unsafe { (*vm).jit_push_native_frame(frame) }.expect("publish fixture frame");
        }
        let cell = Box::leak(Box::new(std::ptr::from_mut(frame) as u64));
        let mut thread = VmThread::empty();
        thread.frame_cell = std::ptr::from_mut(cell) as u64;
        thread.runtime_context = std::ptr::from_ref(reentry) as u64;
        thread.code_registry = std::ptr::from_ref(registry) as u64;
        let thread = Box::leak(Box::new(thread));
        RuntimeStubAllocContext::new(thread, safepoint_id)
    }

    #[test]
    fn leaf_stub_entries_match_descriptors() {
        assert!(COLLECTION_MAP_GET_LEAF.is_valid());
        assert!(COLLECTION_MAP_HAS_LEAF.is_valid());
        assert!(COLLECTION_SET_HAS_LEAF.is_valid());
        assert!(NUMBER_REM_F64_LEAF.is_valid());
        assert!(NUMBER_POW_F64_LEAF.is_valid());
        assert!(NUMBER_TO_INT32_F64_LEAF.is_valid());
        assert!(PARSE_INT_LEAF.is_valid());
        assert_eq!(
            leaf_no_alloc_stub2_by_id(STUB_COLLECTION_MAP_GET_LEAF.id).map(|stub| stub.descriptor),
            Some(STUB_COLLECTION_MAP_GET_LEAF)
        );
        assert_eq!(
            float64_leaf_stub2_by_id(STUB_NUMBER_REM_F64_LEAF.id).map(|stub| stub.invoke(5.5, 2.0)),
            Some(1.5)
        );
        assert_eq!(NUMBER_POW_F64_LEAF.invoke(f64::NAN, 0.0), 1.0);
        assert!(NUMBER_POW_F64_LEAF.invoke(-1.0, f64::INFINITY).is_nan());
        assert!(MATH_F64_LEAF.is_valid());
        {
            use otter_bytecode::method_id::MathMethod as M;
            assert_eq!(MATH_F64_LEAF.invoke(M::Cos, 0.0, f64::NAN), 1.0);
            assert_eq!(
                MATH_F64_LEAF.invoke(M::Atan2, 0.0, -1.0),
                std::f64::consts::PI
            );
            assert_eq!(MATH_F64_LEAF.invoke(M::Pow, f64::NAN, 0.0), 1.0);
            assert_eq!(MATH_F64_LEAF.invoke(M::Round, -2.5, f64::NAN), -2.0);
            assert!(
                MATH_F64_LEAF
                    .invoke(M::Round, -0.4, f64::NAN)
                    .is_sign_negative()
            );
            assert!(MATH_F64_LEAF.invoke(M::Max, f64::NAN, 1.0).is_nan());
            assert!(MATH_F64_LEAF.invoke(M::Random, 0.0, 0.0).is_nan());
        }
        assert_eq!(NUMBER_TO_INT32_F64_LEAF.invoke(f64::NAN), 0);
        assert_eq!(NUMBER_TO_INT32_F64_LEAF.invoke(f64::INFINITY), 0);
        assert_eq!(NUMBER_TO_INT32_F64_LEAF.invoke(-1.9), u64::from(u32::MAX));
        assert_eq!(NUMBER_TO_INT32_F64_LEAF.invoke(4_294_967_297.0), 1);
        assert!(leaf_no_alloc_stub2_by_id(u32::MAX).is_none());
        assert!(float64_leaf_stub2_by_id(u32::MAX).is_none());
        assert!(float64_to_word_leaf_stub1_by_id(u32::MAX).is_none());
    }

    #[test]
    fn parse_int_leaf_is_exact_int32_identity_and_misses_other_tags() {
        for value in [i32::MIN, -1, 0, 1, i32::MAX] {
            let boxed = Value::number_i32(value).to_abi_bits();
            let pair = parse_int_leaf(std::ptr::null(), boxed, Value::undefined().to_abi_bits());
            assert_eq!(probe_status(pair), NativeResultStatus::Success);
            assert_eq!(pair.payload_bits(), boxed);
        }

        for value in [
            Value::number_f64(7.5),
            Value::undefined(),
            Value::boolean(true),
        ] {
            let pair = parse_int_leaf(
                std::ptr::null(),
                value.to_abi_bits(),
                Value::undefined().to_abi_bits(),
            );
            assert_eq!(probe_status(pair), NativeResultStatus::SideExit);
        }
    }

    #[test]
    fn alloc_stub_descriptors_require_safepoints() {
        assert!(!COLLECTION_MAP_SET_ALLOC.is_valid_for_safepoint(NO_SAFEPOINT));
        assert!(COLLECTION_MAP_SET_ALLOC.is_valid_for_safepoint(1));
        assert!(COLLECTION_MAP_SET_ALLOC.has_entry());
        assert!(COLLECTION_MAP_SET_ALLOC.entry_addr().is_some());
        assert!(!COLLECTION_SET_ADD_ALLOC.is_valid_for_safepoint(NO_SAFEPOINT));
        assert!(COLLECTION_SET_ADD_ALLOC.is_valid_for_safepoint(1));
        assert!(COLLECTION_SET_ADD_ALLOC.has_entry());
        assert!(COLLECTION_SET_ADD_ALLOC.entry_addr().is_some());
        assert!(!COLLECTION_MAP_GET_ALLOC.is_valid_for_safepoint(NO_SAFEPOINT));
        assert!(COLLECTION_MAP_GET_ALLOC.is_valid_for_safepoint(1));
        assert!(COLLECTION_MAP_GET_ALLOC.has_entry());
        assert!(COLLECTION_MAP_GET_ALLOC.entry_addr().is_some());
        assert!(!COLLECTION_MAP_HAS_ALLOC.is_valid_for_safepoint(NO_SAFEPOINT));
        assert!(COLLECTION_MAP_HAS_ALLOC.is_valid_for_safepoint(1));
        assert!(COLLECTION_MAP_HAS_ALLOC.has_entry());
        assert!(COLLECTION_MAP_HAS_ALLOC.entry_addr().is_some());
        assert!(!COLLECTION_SET_HAS_ALLOC.is_valid_for_safepoint(NO_SAFEPOINT));
        assert!(COLLECTION_SET_HAS_ALLOC.is_valid_for_safepoint(1));
        assert!(COLLECTION_SET_HAS_ALLOC.has_entry());
        assert!(COLLECTION_SET_HAS_ALLOC.entry_addr().is_some());
        assert!(!COLLECTION_MAP_DELETE_ALLOC.is_valid_for_safepoint(NO_SAFEPOINT));
        assert!(COLLECTION_MAP_DELETE_ALLOC.is_valid_for_safepoint(1));
        assert!(COLLECTION_MAP_DELETE_ALLOC.has_entry());
        assert!(COLLECTION_MAP_DELETE_ALLOC.entry_addr().is_some());
        assert!(!COLLECTION_SET_DELETE_ALLOC.is_valid_for_safepoint(NO_SAFEPOINT));
        assert!(COLLECTION_SET_DELETE_ALLOC.is_valid_for_safepoint(1));
        assert!(COLLECTION_SET_DELETE_ALLOC.has_entry());
        assert!(COLLECTION_SET_DELETE_ALLOC.entry_addr().is_some());
        assert!(!STRING_CONCAT_ALLOC.is_valid_for_safepoint(NO_SAFEPOINT));
        assert!(STRING_CONCAT_ALLOC.is_valid_for_safepoint(1));
        assert!(STRING_CONCAT_ALLOC.has_entry());
        assert!(STRING_CONCAT_ALLOC.entry_addr().is_some());
        assert!(!ARRAY_CONSTRUCT_ALLOC.is_valid_for_safepoint(NO_SAFEPOINT));
        assert!(ARRAY_CONSTRUCT_ALLOC.is_valid_for_safepoint(1));
        assert!(ARRAY_CONSTRUCT_ALLOC.has_entry());
        assert!(ARRAY_CONSTRUCT_ALLOC.entry_addr().is_some());
        assert_eq!(
            alloc_value_stub_by_id(STUB_COLLECTION_MAP_SET_ALLOC.id).map(|stub| stub.descriptor),
            Some(STUB_COLLECTION_MAP_SET_ALLOC)
        );
        assert_eq!(
            alloc_value_stub_by_id(STUB_COLLECTION_SET_ADD_ALLOC.id).map(|stub| stub.descriptor),
            Some(STUB_COLLECTION_SET_ADD_ALLOC)
        );
        assert_eq!(
            alloc_value_stub_by_id(STUB_COLLECTION_MAP_GET_ALLOC.id).map(|stub| stub.descriptor),
            Some(STUB_COLLECTION_MAP_GET_ALLOC)
        );
        assert_eq!(
            alloc_value_stub_by_id(STUB_COLLECTION_MAP_HAS_ALLOC.id).map(|stub| stub.descriptor),
            Some(STUB_COLLECTION_MAP_HAS_ALLOC)
        );
        assert_eq!(
            alloc_value_stub_by_id(STUB_COLLECTION_SET_HAS_ALLOC.id).map(|stub| stub.descriptor),
            Some(STUB_COLLECTION_SET_HAS_ALLOC)
        );
        assert_eq!(
            alloc_value_stub_by_id(STUB_COLLECTION_MAP_DELETE_ALLOC.id).map(|stub| stub.descriptor),
            Some(STUB_COLLECTION_MAP_DELETE_ALLOC)
        );
        assert_eq!(
            alloc_value_stub_by_id(STUB_COLLECTION_SET_DELETE_ALLOC.id).map(|stub| stub.descriptor),
            Some(STUB_COLLECTION_SET_DELETE_ALLOC)
        );
        assert_eq!(
            alloc_value_stub_by_id(STUB_STRING_CONCAT_ALLOC.id).map(|stub| stub.descriptor),
            Some(STUB_STRING_CONCAT_ALLOC)
        );
        assert_eq!(
            alloc_value_stub_by_id(STUB_ARRAY_CONSTRUCT_ALLOC.id).map(|stub| stub.descriptor),
            Some(STUB_ARRAY_CONSTRUCT_ALLOC)
        );
        assert!(alloc_value_stub_by_id(u32::MAX).is_none());
    }

    #[test]
    fn alloc_value_stub_fn_uses_alloc_context_and_pair_result() {
        extern "C" fn probe(
            ctx: *mut RuntimeStubAllocContext,
            safepoint: SafepointId,
            recv_bits: u64,
            arg0_bits: u64,
            arg1_bits: u64,
        ) -> NativeResultPair {
            if ctx.is_null() || safepoint != 9 || recv_bits != 1 || arg0_bits != 2 || arg1_bits != 3
            {
                return NativeResultPair::miss();
            }
            NativeResultPair::success_bits(recv_bits)
        }

        let entry: AllocValueStubFn = probe;
        let stub = AllocValueStub {
            descriptor: STUB_COLLECTION_MAP_SET_ALLOC,
            entry: Some(entry),
        };
        let mut slots = [Value::undefined().to_abi_bits()];
        let mut ctx = test_alloc_context(std::ptr::null_mut(), &mut slots, &[], 9);
        assert!(stub.has_entry());
        assert!(stub.entry_addr().is_some());
        let result = stub
            .invoke_raw(&mut ctx, 9, 1, 2, 3)
            .expect("executable alloc stub");
        assert_eq!(probe_status(result), NativeResultStatus::Success);
        assert_eq!(result.payload_bits(), 1);
    }

    #[test]
    fn alloc_value_stub_roots_survive_minor_relocation() {
        let mut heap = otter_gc::GcHeap::new().expect("gc heap");
        let frame_value = young_object_value(&mut heap);
        let arg_value = young_object_value(&mut heap);
        let frame_before = frame_value.as_raw_gc().expect("frame raw");
        let arg_before = arg_value.as_raw_gc().expect("arg raw");

        let safepoint = SafepointRecord {
            spill_roots: SpillRoots::from_slots([0]),
            ..SafepointRecord::window(31, NO_FRAME_STATE)
        };
        let safepoints = [safepoint.clone()];
        let mut frame = [];
        let mut slots = [frame_value.to_abi_bits()];
        let ctx = test_alloc_context(std::ptr::null_mut(), &mut frame, &safepoints, 31)
            .with_spill_area(slots.as_mut_ptr(), slots.len() as u16);
        // SAFETY: `slots` and `safepoints` remain alive while roots are used.
        let frame_roots = unsafe { AllocSafepointFrameRoots::new(&ctx, safepoint.id) }.unwrap();
        let roots = AllocValueStubCallRoots::new(
            frame_roots,
            [arg_value, Value::undefined(), Value::undefined()],
        );
        heap.collect_minor_with_roots(&mut |visitor| {
            roots.visit_extra_roots(otter_gc::RootSet::All, visitor)
        })
        .expect("minor GC");

        let frame_after = Value::from_abi_bits(slots[0])
            .as_raw_gc()
            .expect("moved frame raw");
        let arg_after = roots.value(0).as_raw_gc().expect("moved arg raw");
        assert_ne!(frame_after, frame_before);
        assert_ne!(arg_after, arg_before);
    }

    #[test]
    fn alloc_safepoint_frame_roots_reject_invalid_maps() {
        let mut slots = [Value::undefined().to_abi_bits()];
        let ctx = test_alloc_context(std::ptr::null_mut(), &mut slots, &[], 1);
        let no_safepoint = SafepointRecord {
            inline_frames: Box::default(),
            call_pc: crate::native_abi::NO_CALL_PC,
            id: NO_SAFEPOINT,
            frame_state: NO_FRAME_STATE,
            spill_roots: SpillRoots::from_slots([0]),
        };
        assert_eq!(
            validate_alloc_safepoint_frame_roots(&ctx, &no_safepoint),
            Err(AllocSafepointRootError::NoSafepoint)
        );
        // SAFETY: the context intentionally names no table, so no pointer is
        // dereferenced.
        assert_eq!(
            unsafe { alloc_safepoint_record(&ctx, 1) },
            Err(AllocSafepointRootError::UnknownSafepoint { id: 1 })
        );

        let safepoints = [SafepointRecord::window(7, NO_FRAME_STATE)];
        let table_ctx = test_alloc_context(std::ptr::null_mut(), &mut slots, &safepoints, 9);
        // SAFETY: `safepoints` is alive for the lookup.
        assert_eq!(
            unsafe { alloc_safepoint_record(&table_ctx, NO_SAFEPOINT) },
            Err(AllocSafepointRootError::NoSafepoint)
        );
        // SAFETY: `safepoints` is alive for the lookup.
        assert_eq!(
            unsafe { alloc_safepoint_record(&table_ctx, 9) },
            Err(AllocSafepointRootError::UnknownSafepoint { id: 9 })
        );

        let missing_slots_ctx = RuntimeStubAllocContext::new(std::ptr::null_mut(), 1);
        let valid_safepoint = SafepointRecord::window(1, NO_FRAME_STATE);
        assert_eq!(
            validate_alloc_safepoint_frame_roots(&missing_slots_ctx, &valid_safepoint),
            Err(AllocSafepointRootError::MissingFrame)
        );
    }

    #[test]
    fn map_set_alloc_entry_mutates_and_returns_receiver() {
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        let map = collections::alloc_map(interp.gc_heap_mut()).expect("map");
        let key = crate::string::JsString::from_str("k", interp.gc_heap_mut()).expect("key");
        let safepoints = [SafepointRecord::window(21, NO_FRAME_STATE)];
        let mut slots = [
            Value::map(map).to_abi_bits(),
            Value::string(key).to_abi_bits(),
            n(99).to_abi_bits(),
        ];
        let mut ctx = test_alloc_context(&mut interp, &mut slots, &safepoints, 21);

        let pair = COLLECTION_MAP_SET_ALLOC
            .invoke_raw(&mut ctx, 21, slots[0], slots[1], slots[2])
            .expect("entry");
        assert_eq!(probe_status(pair), NativeResultStatus::Success);
        let result = probe_value(pair).expect("receiver");
        let map = result.as_map().expect("map receiver");
        assert_eq!(
            collections::map_get(map, interp.gc_heap_mut(), &Value::string(key)),
            Some(n(99))
        );
    }

    #[test]
    fn set_add_alloc_entry_mutates_and_returns_receiver() {
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        let set = collections::alloc_set(interp.gc_heap_mut()).expect("set");
        let value = crate::string::JsString::from_str("v", interp.gc_heap_mut()).expect("value");
        let safepoints = [SafepointRecord::window(22, NO_FRAME_STATE)];
        let mut slots = [
            Value::set(set).to_abi_bits(),
            Value::string(value).to_abi_bits(),
            Value::undefined().to_abi_bits(),
        ];
        let mut ctx = test_alloc_context(&mut interp, &mut slots, &safepoints, 22);

        let pair = COLLECTION_SET_ADD_ALLOC
            .invoke_raw(&mut ctx, 22, slots[0], slots[1], slots[2])
            .expect("entry");
        assert_eq!(probe_status(pair), NativeResultStatus::Success);
        let result = probe_value(pair).expect("receiver");
        let set = result.as_set().expect("set receiver");
        assert!(collections::set_has(
            set,
            interp.gc_heap_mut(),
            &Value::string(value)
        ));
    }

    #[test]
    fn string_concat_alloc_entry_concats_primitive_string_operands() {
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        let lhs = crate::string::JsString::from_str("k", interp.gc_heap_mut()).expect("lhs");
        let safepoints = [SafepointRecord::window(24, NO_FRAME_STATE)];
        let mut slots = [
            Value::string(lhs).to_abi_bits(),
            n(7).to_abi_bits(),
            Value::undefined().to_abi_bits(),
        ];
        let mut ctx = test_alloc_context(&mut interp, &mut slots, &safepoints, 24);

        let pair = STRING_CONCAT_ALLOC
            .invoke_raw(&mut ctx, 24, slots[0], slots[1], slots[2])
            .expect("entry");
        assert_eq!(probe_status(pair), NativeResultStatus::Success);
        let value = probe_value(pair).expect("string");
        let string = value.as_string(interp.gc_heap()).expect("string value");
        assert_eq!(string.to_lossy_string(interp.gc_heap()), "k7");

        // The typed native Probe admits only Number/String. Canonical Add
        // remains the owner of Boolean/object coercion after a pre-effect miss.
        slots[1] = Value::number_f64(0.25).to_abi_bits();
        let pair = STRING_CONCAT_ALLOC
            .invoke_raw(&mut ctx, 24, slots[0], slots[1], slots[2])
            .expect("entry");
        assert_eq!(probe_status(pair), NativeResultStatus::Success);
        let string = probe_value(pair)
            .and_then(|value| value.as_string(interp.gc_heap()))
            .expect("string value");
        assert_eq!(string.to_lossy_string(interp.gc_heap()), "k0.25");

        // The left conversion allocates before the generated-stub boundary
        // reads the right string. The right operand must be reloaded from the
        // safepoint slot after that scavenge.
        let lhs_bits = slots[0];
        slots[0] = Value::number_f64(-0.25).to_abi_bits();
        slots[1] = lhs_bits;
        let pair = STRING_CONCAT_ALLOC
            .invoke_raw(&mut ctx, 24, slots[0], slots[1], slots[2])
            .expect("entry");
        assert_eq!(probe_status(pair), NativeResultStatus::Success);
        let string = probe_value(pair)
            .and_then(|value| value.as_string(interp.gc_heap()))
            .expect("string value");
        assert_eq!(string.to_lossy_string(interp.gc_heap()), "-0.25k");

        // Both unsupported Boolean orderings leave the heap and safepoint
        // operands unchanged before canonical source coercion can execute.
        let before = interp.gc_heap_mut().gc_stats().clone();
        let before_slots = slots;
        for [lhs, rhs] in [
            [slots[1], Value::boolean(true).to_abi_bits()],
            [Value::boolean(false).to_abi_bits(), slots[1]],
        ] {
            let pair = STRING_CONCAT_ALLOC
                .invoke_raw(&mut ctx, 24, lhs, rhs, slots[2])
                .expect("entry");
            assert_eq!(probe_status(pair), NativeResultStatus::SideExit);
        }
        let after = interp.gc_heap_mut().gc_stats().clone();
        assert_eq!(after.alloc_bytes_total, before.alloc_bytes_total);
        assert_eq!(after.minor_gc_cycles, before.minor_gc_cycles);
        assert_eq!(after.gc_cycles, before.gc_cycles);
        assert_eq!(slots, before_slots);

        let pair = STRING_CONCAT_ALLOC
            .invoke_raw(
                &mut ctx,
                24,
                n(1).to_abi_bits(),
                n(2).to_abi_bits(),
                slots[2],
            )
            .expect("entry");
        assert_eq!(probe_status(pair), NativeResultStatus::SideExit);
    }

    #[test]
    fn array_construct_alloc_entry_builds_shells_with_implicit_holes() {
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        let safepoints = [SafepointRecord::window(25, NO_FRAME_STATE)];
        let mut slots = [
            n(0).to_abi_bits(),
            Value::undefined().to_abi_bits(),
            Value::undefined().to_abi_bits(),
        ];
        let source = crate::ExecutionContext::from_module(
            crate::test_support::minimal_bytecode_module("array-length-probe.js"),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("source context");
        let mut ctx = test_alloc_context(&mut interp, &mut slots, &safepoints, 25);
        // SAFETY: the packet's leaked activation is private to this fixture;
        // its source context stays live throughout both synchronous probes.
        unsafe {
            let activation = (*ctx.thread).runtime_context as *mut crate::jit::VmRuntimeActivation;
            (*activation).context = &source;
        }

        let pair = ARRAY_CONSTRUCT_ALLOC
            .invoke_raw(&mut ctx, 25, slots[0], slots[1], slots[2])
            .expect("entry");
        assert_eq!(probe_status(pair), NativeResultStatus::Success);
        let empty = probe_value(pair)
            .and_then(Value::as_array)
            .expect("empty array");
        assert_eq!(crate::array::len(empty, interp.gc_heap()), 0);

        let pair = ARRAY_CONSTRUCT_ALLOC
            .invoke_raw(&mut ctx, 25, n(8).to_abi_bits(), slots[1], slots[2])
            .expect("entry");
        assert_eq!(probe_status(pair), NativeResultStatus::Success);
        let array = probe_value(pair)
            .and_then(Value::as_array)
            .expect("length array");
        assert_eq!(crate::array::len(array, interp.gc_heap()), 8);
        assert!(
            interp
                .gc_heap()
                .read_payload(array, |body| body.slab.is_null())
        );
        assert!(!crate::array::has_own_element(array, interp.gc_heap(), 0));
        assert!(!crate::array::has_own_element(array, interp.gc_heap(), 7));
    }

    #[test]
    fn array_length_probe_uses_source_realm_and_restores_caller_at_all_stress_strides() {
        for stride in 1..=16 {
            let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
            let realm = interp.create_host_realm().expect("source realm");
            interp.function_realm_ids_mut().insert(0, realm.index);
            let source = crate::ExecutionContext::from_module(
                crate::test_support::minimal_bytecode_module("source-array-length-probe.js"),
                crate::source_registry::SourceRegistry::default(),
            )
            .expect("source context");
            let records = [SafepointRecord::window(25, NO_FRAME_STATE)];
            let mut slots = [
                n(8).to_abi_bits(),
                Value::undefined().to_abi_bits(),
                Value::undefined().to_abi_bits(),
            ];
            let mut packet = test_alloc_context(&mut interp, &mut slots, &records, 25);
            // SAFETY: the fixture activation is private; source outlives the probe.
            unsafe {
                let activation =
                    (*packet.thread).runtime_context as *mut crate::jit::VmRuntimeActivation;
                (*activation).context = &source;
            }
            interp.gc_heap.set_gc_stress(stride, false);
            let result = ARRAY_CONSTRUCT_ALLOC
                .invoke_raw(&mut packet, 25, slots[0], slots[1], slots[2])
                .expect("typed probe");
            assert_eq!(
                probe_status(result),
                NativeResultStatus::Success,
                "stride {stride}"
            );
            assert_eq!(interp.active_realm_id, 0, "restore the actual caller realm");
            interp
                .with_handle_scope(|vm, scope| {
                    let result = vm.scoped_value(scope, probe_value(result).unwrap());
                    vm.gc_heap.set_gc_stress(0, false);
                    vm.with_host_realm(realm, |vm| {
                        let array = vm.handle_arena.get(result.index()).as_array().unwrap();
                        assert_eq!(crate::array::len(array, &vm.gc_heap), 8);
                        assert_eq!(
                            crate::array::prototype_override(array, &vm.gc_heap),
                            vm.realm_intrinsics.array_prototype().map(Value::object),
                            "length result belongs to the published source realm at stride {stride}"
                        );
                        Ok(())
                    })
                })
                .expect("source array observation");
            interp.jit_pop_native_frame();
        }
    }

    #[test]
    fn array_construct_alloc_entry_misses_invalid_length_before_allocation() {
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        let safepoints = [SafepointRecord::window(26, NO_FRAME_STATE)];
        let mut slots = [
            n(0).to_abi_bits(),
            Value::undefined().to_abi_bits(),
            Value::undefined().to_abi_bits(),
        ];
        let mut ctx = test_alloc_context(&mut interp, &mut slots, &safepoints, 26);
        let before = interp.gc_heap().stats();

        for invalid in [n(-1), Value::number_f64(1.5), Value::undefined()] {
            let pair = ARRAY_CONSTRUCT_ALLOC
                .invoke_raw(&mut ctx, 26, invalid.to_abi_bits(), slots[1], slots[2])
                .expect("entry");
            assert_eq!(probe_status(pair), NativeResultStatus::SideExit);
        }

        let after = interp.gc_heap().stats();
        assert_eq!(after.allocated_bytes, before.allocated_bytes);
        assert_eq!(after.new_allocated_bytes, before.new_allocated_bytes);
        assert_eq!(after.old_allocated_bytes, before.old_allocated_bytes);
    }

    #[test]
    fn array_construct_alloc_entry_keeps_long_holes_under_heap_cap() {
        let mut interp = Interpreter::with_string_heap_cap(2 * 1024 * 1024)
            .expect("fixture interpreter bootstrap");
        let safepoints = [SafepointRecord::window(27, NO_FRAME_STATE)];
        let mut slots = [
            n(1_048_576).to_abi_bits(),
            Value::undefined().to_abi_bits(),
            Value::undefined().to_abi_bits(),
        ];
        let source = crate::ExecutionContext::from_module(
            crate::test_support::minimal_bytecode_module("array-length-probe.js"),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("source context");
        let mut ctx = test_alloc_context(&mut interp, &mut slots, &safepoints, 27);
        // SAFETY: the packet's leaked activation is private to this fixture;
        // its source context stays live throughout both synchronous probes.
        unsafe {
            let activation = (*ctx.thread).runtime_context as *mut crate::jit::VmRuntimeActivation;
            (*activation).context = &source;
        }

        let pair = ARRAY_CONSTRUCT_ALLOC
            .invoke_raw(&mut ctx, 27, slots[0], slots[1], slots[2])
            .expect("entry");
        assert_eq!(probe_status(pair), NativeResultStatus::Success);
        let array = probe_value(pair)
            .and_then(Value::as_array)
            .expect("length array");
        assert_eq!(crate::array::len(array, interp.gc_heap()), 1_048_576);
        assert!(
            interp
                .gc_heap()
                .read_payload(array, |body| body.slab.is_null())
        );
    }

    #[test]
    fn spill_slot_safepoint_root_is_traced_and_validated() {
        let mut heap = otter_gc::GcHeap::new().expect("gc heap");
        let obj = young_object_value(&mut heap);
        let before = obj.as_raw_gc().expect("young spill root");
        // The actual Graph lazy-frame geometry has no interpreter register
        // window. This young pointer lives only in its canonical spill home.
        let mut frame = [];
        let mut spill = [obj.to_abi_bits()];
        let record = SafepointRecord {
            inline_frames: Box::default(),
            call_pc: crate::native_abi::NO_CALL_PC,
            id: 1,
            frame_state: NO_FRAME_STATE,
            spill_roots: SpillRoots::from_slots([0]),
        };
        let ctx = test_alloc_context(
            std::ptr::null_mut(),
            &mut frame,
            std::slice::from_ref(&record),
            1,
        )
        .with_spill_area(spill.as_mut_ptr(), spill.len() as u16);
        // SAFETY: the test context owns this live fixture frame for the test.
        let published = unsafe { &mut *ctx.current_frame() };
        published.header.kind = NativeFrameKind::Optimizing;
        published.registers = crate::RegisterWindow::attached(std::ptr::null_mut(), 0);
        published.machine_roots = spill.as_mut_ptr() as u64;
        published.call_site = record.id;
        assert_eq!(published.header.register_count, 0);
        assert_eq!(published.register_base(), 0);
        assert!(!ctx.has_frame_slots());
        assert!(ctx.has_spill_slots());

        validate_alloc_safepoint_frame_roots(&ctx, &record).expect("spill root validates");
        let roots = unsafe { AllocSafepointFrameRoots::new(&ctx, record.id) }.expect("publisher");
        let mut visited = 0usize;
        roots.visit_extra_roots(otter_gc::RootSet::All, &mut |_p| visited += 1);
        assert_eq!(visited, 1, "the spill-slot pointer is traced exactly once");
        heap.collect_minor_with_roots(&mut |visitor| {
            roots.visit_extra_roots(otter_gc::RootSet::All, visitor)
        })
        .expect("real moving collection through the lazy frame's spill map");
        let moved = Value::from_abi_bits(spill[0]);
        assert_ne!(
            moved.as_raw_gc().expect("collector-rewritten spill root"),
            before,
            "the only retained young pointer relocates in the canonical spill home"
        );
        let object = moved.as_object().expect("same object value after movement");
        assert_eq!(
            heap.read_payload(object, crate::object::ObjectBody::slot_count),
            0,
            "the rewritten root names its live object payload"
        );

        // A spill window never substitutes for publication of the current frame.
        let missing_frame = RuntimeStubAllocContext::new(std::ptr::null_mut(), 1)
            .with_spill_area(spill.as_mut_ptr(), spill.len() as u16);
        assert_eq!(
            validate_alloc_safepoint_frame_roots(&missing_frame, &record),
            Err(AllocSafepointRootError::MissingFrame)
        );

        // A spill-slot location without a published spill window is rejected, and
        // a machine-register location remains unsupported (spilled first).
        let no_spill = test_alloc_context(
            std::ptr::null_mut(),
            &mut frame,
            std::slice::from_ref(&record),
            1,
        );
        assert_eq!(
            validate_alloc_safepoint_frame_roots(&no_spill, &record),
            Err(AllocSafepointRootError::MissingSpillSlots)
        );
        let out_of_bounds = SafepointRecord {
            spill_roots: SpillRoots::from_slots([1]),
            ..record.clone()
        };
        assert_eq!(
            validate_alloc_safepoint_frame_roots(&ctx, &out_of_bounds),
            Err(AllocSafepointRootError::SpillSlotOutOfBounds {
                index: 1,
                spill_slot_count: 1,
            })
        );
    }

    #[test]
    fn collection_alloc_entries_miss_invalid_context() {
        let pair = collection_map_set_alloc(
            std::ptr::null_mut(),
            1,
            Value::undefined().to_abi_bits(),
            Value::undefined().to_abi_bits(),
            Value::undefined().to_abi_bits(),
        );
        assert_eq!(probe_status(pair), NativeResultStatus::SideExit);

        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        let safepoints = [SafepointRecord::window(1, NO_FRAME_STATE)];
        let mut slots = [Value::undefined().to_abi_bits()];
        let mut ctx = test_alloc_context(&mut interp, &mut slots, &safepoints, 1);
        let pair = collection_set_add_alloc(
            &mut ctx,
            99,
            Value::undefined().to_abi_bits(),
            Value::undefined().to_abi_bits(),
            Value::undefined().to_abi_bits(),
        );
        assert_eq!(probe_status(pair), NativeResultStatus::SideExit);
    }

    #[test]
    fn map_get_leaf_hits_flat_key() {
        let mut heap = otter_gc::GcHeap::new().expect("gc heap");
        let map = collections::alloc_map(&mut heap).expect("map");
        let key = crate::string::JsString::from_str("k", &mut heap).expect("key");
        collections::map_set(map, &mut heap, Value::string(key), n(42)).expect("set");

        let pair = collection_map_get_leaf(
            &heap as *const otter_gc::GcHeap,
            Value::map(map).to_abi_bits(),
            Value::string(key).to_abi_bits(),
        );
        assert_eq!(probe_status(pair), NativeResultStatus::Success);
        assert_eq!(probe_value(pair), Some(n(42)));

        let result = invoke_leaf_no_alloc_stub2(
            &heap,
            STUB_COLLECTION_MAP_GET_LEAF.id,
            Value::map(map),
            Value::string(key),
        );
        assert_eq!(probe_status(result), NativeResultStatus::Success);
        assert_eq!(probe_value(result), Some(n(42)));
    }

    #[test]
    fn map_has_leaf_misses_rope_key() {
        let mut heap = otter_gc::GcHeap::new().expect("gc heap");
        let map = collections::alloc_map(&mut heap).expect("map");
        // Short concatenations flatten in place; long operands keep the key an
        // unflattened rope so the leaf path exercises its rope miss.
        let left = crate::string::JsString::from_str("kkkkkkkkkkkkkkkk", &mut heap).expect("left");
        let right =
            crate::string::JsString::from_str("1111111111111111", &mut heap).expect("right");
        let rope = crate::string::JsString::concat(left, right, &mut heap).expect("rope");

        let pair = collection_map_has_leaf(
            &heap as *const otter_gc::GcHeap,
            Value::map(map).to_abi_bits(),
            Value::string(rope).to_abi_bits(),
        );
        assert_eq!(probe_status(pair), NativeResultStatus::SideExit);
        assert_eq!(probe_value(pair), None);
    }

    #[test]
    fn collection_lookup_alloc_entries_materialize_rope_keys() {
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        let map = collections::alloc_map(interp.gc_heap_mut()).expect("map");
        let set = collections::alloc_set(interp.gc_heap_mut()).expect("set");
        // Short concatenations flatten in place; long operands keep the keys
        // unflattened ropes so the leaf path misses and the alloc path has to
        // materialize them.
        let insert_left =
            crate::string::JsString::from_str("kkkkkkkkkkkkkkkk", interp.gc_heap_mut())
                .expect("insert left");
        let insert_right =
            crate::string::JsString::from_str("1111111111111111", interp.gc_heap_mut())
                .expect("insert right");
        let insert_rope =
            crate::string::JsString::concat(insert_left, insert_right, interp.gc_heap_mut())
                .expect("insert rope");
        let lookup_left =
            crate::string::JsString::from_str("kkkkkkkkkkkkkkkk", interp.gc_heap_mut())
                .expect("lookup left");
        let lookup_right =
            crate::string::JsString::from_str("1111111111111111", interp.gc_heap_mut())
                .expect("lookup right");
        let lookup_rope =
            crate::string::JsString::concat(lookup_left, lookup_right, interp.gc_heap_mut())
                .expect("lookup rope");
        let safepoints = [SafepointRecord::window(23, NO_FRAME_STATE)];

        let mut insert_map_slots = [
            Value::map(map).to_abi_bits(),
            Value::string(insert_rope).to_abi_bits(),
            n(77).to_abi_bits(),
        ];
        let mut insert_map_ctx =
            test_alloc_context(&mut interp, &mut insert_map_slots, &safepoints, 23);
        let inserted = COLLECTION_MAP_SET_ALLOC
            .invoke_raw(
                &mut insert_map_ctx,
                23,
                insert_map_slots[0],
                insert_map_slots[1],
                insert_map_slots[2],
            )
            .expect("map set entry");
        assert_eq!(probe_status(inserted), NativeResultStatus::Success);

        let mut insert_set_slots = [
            Value::set(set).to_abi_bits(),
            Value::string(insert_rope).to_abi_bits(),
            Value::undefined().to_abi_bits(),
        ];
        let mut insert_set_ctx =
            test_alloc_context(&mut interp, &mut insert_set_slots, &safepoints, 23);
        let inserted = COLLECTION_SET_ADD_ALLOC
            .invoke_raw(
                &mut insert_set_ctx,
                23,
                insert_set_slots[0],
                insert_set_slots[1],
                insert_set_slots[2],
            )
            .expect("set add entry");
        assert_eq!(probe_status(inserted), NativeResultStatus::Success);

        let leaf = collection_map_has_leaf(
            &interp.gc_heap as *const otter_gc::GcHeap,
            Value::map(map).to_abi_bits(),
            Value::string(lookup_rope).to_abi_bits(),
        );
        assert_eq!(probe_status(leaf), NativeResultStatus::SideExit);

        let mut map_slots = [
            Value::map(map).to_abi_bits(),
            Value::string(lookup_rope).to_abi_bits(),
            Value::undefined().to_abi_bits(),
        ];
        let mut map_ctx = test_alloc_context(&mut interp, &mut map_slots, &safepoints, 23);
        let get = COLLECTION_MAP_GET_ALLOC
            .invoke_raw(&mut map_ctx, 23, map_slots[0], map_slots[1], map_slots[2])
            .expect("map get entry");
        assert_eq!(probe_status(get), NativeResultStatus::Success);
        assert_eq!(probe_value(get), Some(n(77)));

        let has = COLLECTION_MAP_HAS_ALLOC
            .invoke_raw(&mut map_ctx, 23, map_slots[0], map_slots[1], map_slots[2])
            .expect("map has entry");
        assert_eq!(probe_status(has), NativeResultStatus::Success);
        assert_eq!(probe_value(has), Some(Value::boolean(true)));

        let deleted = COLLECTION_MAP_DELETE_ALLOC
            .invoke_raw(&mut map_ctx, 23, map_slots[0], map_slots[1], map_slots[2])
            .expect("map delete entry");
        assert_eq!(probe_status(deleted), NativeResultStatus::Success);
        assert_eq!(probe_value(deleted), Some(Value::boolean(true)));

        let mut set_slots = [
            Value::set(set).to_abi_bits(),
            Value::string(lookup_rope).to_abi_bits(),
            Value::undefined().to_abi_bits(),
        ];
        let mut set_ctx = test_alloc_context(&mut interp, &mut set_slots, &safepoints, 23);
        let has = COLLECTION_SET_HAS_ALLOC
            .invoke_raw(&mut set_ctx, 23, set_slots[0], set_slots[1], set_slots[2])
            .expect("set has entry");
        assert_eq!(probe_status(has), NativeResultStatus::Success);
        assert_eq!(probe_value(has), Some(Value::boolean(true)));

        let deleted = COLLECTION_SET_DELETE_ALLOC
            .invoke_raw(&mut set_ctx, 23, set_slots[0], set_slots[1], set_slots[2])
            .expect("set delete entry");
        assert_eq!(probe_status(deleted), NativeResultStatus::Success);
        assert_eq!(probe_value(deleted), Some(Value::boolean(true)));
    }

    #[test]
    fn set_has_leaf_hits_flat_key() {
        let mut heap = otter_gc::GcHeap::new().expect("gc heap");
        let set = collections::alloc_set(&mut heap).expect("set");
        collections::set_add(set, &mut heap, n(7)).expect("add");

        let pair = collection_set_has_leaf(
            &heap as *const otter_gc::GcHeap,
            Value::set(set).to_abi_bits(),
            n(7).to_abi_bits(),
        );
        assert_eq!(probe_status(pair), NativeResultStatus::Success);
        assert_eq!(probe_value(pair), Some(Value::boolean(true)));
    }

    #[test]
    fn string_key_atom_leaf_reads_the_names_the_heap_owns() {
        let mut heap = otter_gc::GcHeap::new().expect("gc heap");
        let key = crate::string::JsString::from_str("x", &mut heap).expect("key");
        let atom_of = |heap: &otter_gc::GcHeap, key: crate::string::JsString| {
            invoke_leaf_no_alloc_stub2(
                heap,
                STUB_STRING_KEY_ATOM_LEAF.id,
                Value::string(key),
                Value::undefined(),
            )
        };
        // A heap no isolate owns has no interner to ask.
        assert_eq!(
            probe_status(atom_of(&heap, key)),
            NativeResultStatus::SideExit
        );

        let _shapes = crate::object::ShapeRuntime::new(&mut heap).expect("shape runtime");
        let unseen = atom_of(&heap, key);
        assert_eq!(probe_status(unseen), NativeResultStatus::Success);
        assert_eq!(unseen.payload_bits(), UNINTERNED_KEY);

        let atom = crate::isolate_names::names_mut(&mut heap).intern("x");
        let interned = atom_of(&heap, key);
        assert_eq!(probe_status(interned), NativeResultStatus::Success);
        assert_eq!(interned.payload_bits(), u64::from(atom.raw()));
    }

    #[test]
    fn leaf_stub_entries_miss_null_heap() {
        let pair = collection_map_get_leaf(
            std::ptr::null(),
            Value::undefined().to_abi_bits(),
            Value::undefined().to_abi_bits(),
        );
        assert_eq!(probe_status(pair), NativeResultStatus::SideExit);
        assert_eq!(probe_value(pair), None);
    }

    #[test]
    fn static_entries_type_every_vm_owned_descriptor() {
        for descriptor in crate::native_abi::RUNTIME_STUB_DESCRIPTORS {
            if is_vm_owned_runtime_stub(descriptor.id) {
                match descriptor.signature {
                    crate::native_abi::RuntimeStubSignature::LeafValue2 => {
                        assert!(leaf_no_alloc_stub2_by_id(descriptor.id).is_some());
                    }
                    crate::native_abi::RuntimeStubSignature::Float64Leaf2 => {
                        assert!(
                            float64_leaf_stub2_by_id(descriptor.id)
                                .is_some_and(Float64LeafStub2::is_valid)
                        );
                    }
                    crate::native_abi::RuntimeStubSignature::Float64ToWordLeaf1 => {
                        assert!(
                            float64_to_word_leaf_stub1_by_id(descriptor.id)
                                .is_some_and(Float64ToWordLeafStub1::is_valid)
                        );
                    }
                    crate::native_abi::RuntimeStubSignature::Float64MathLeaf3 => {
                        assert!(
                            float64_math_leaf_stub_by_id(descriptor.id)
                                .is_some_and(Float64MathLeafStub::is_valid)
                        );
                    }
                    crate::native_abi::RuntimeStubSignature::IsolateLeafValue2 => {
                        assert!(
                            isolate_leaf_stub2_by_id(descriptor.id)
                                .is_some_and(IsolateLeafStub2::is_valid)
                        );
                    }
                    crate::native_abi::RuntimeStubSignature::MutatingLeafValue2 => {
                        assert!(
                            mutating_leaf_stub2_by_id(descriptor.id)
                                .is_some_and(MutatingLeafStub2::is_valid)
                        );
                    }
                    crate::native_abi::RuntimeStubSignature::MutatingLeafValue3 => {
                        assert!(
                            mutating_leaf_stub3_by_id(descriptor.id)
                                .is_some_and(MutatingLeafStub3::is_valid)
                        );
                    }
                    crate::native_abi::RuntimeStubSignature::AllocValue3 => {
                        assert!(
                            alloc_value_stub_by_id(descriptor.id)
                                .and_then(|stub| stub.entry)
                                .is_some()
                        );
                    }
                    signature => panic!("VM-owned descriptor has unexpected {signature:?}"),
                }
            } else {
                assert!(matches!(
                    descriptor.signature,
                    crate::native_abi::RuntimeStubSignature::Poll1
                        | crate::native_abi::RuntimeStubSignature::Variadic
                        | crate::native_abi::RuntimeStubSignature::ContextWords
                        | crate::native_abi::RuntimeStubSignature::ReentrantValue2
                        | crate::native_abi::RuntimeStubSignature::ReentrantValue3
                        | crate::native_abi::RuntimeStubSignature::ReentrantNamedLoad
                        | crate::native_abi::RuntimeStubSignature::ReentrantNamedStore
                        | crate::native_abi::RuntimeStubSignature::ReentrantValueSpan
                        | crate::native_abi::RuntimeStubSignature::CommittedValue2
                        | crate::native_abi::RuntimeStubSignature::RouteThrow1
                        | crate::native_abi::RuntimeStubSignature::ExecutionEntry0
                        | crate::native_abi::RuntimeStubSignature::JsCall
                ));
            }
        }
    }

    struct BindingHook(Vec<crate::jit::JitRuntimeStubBinding>);

    impl crate::jit::JitCompilerHook for BindingHook {
        fn runtime_stub_bindings(&self) -> Vec<crate::jit::JitRuntimeStubBinding> {
            self.0.clone()
        }

        fn compile_function(
            &self,
            _request: crate::jit::JitCompileRequest,
        ) -> Result<crate::jit::JitCompileStatus, crate::jit::JitCompileError> {
            Ok(crate::jit::JitCompileStatus::Unavailable)
        }
    }

    fn poll_binding() -> crate::jit::JitRuntimeStubBinding {
        let descriptor = crate::native_abi::STUB_JIT_BACKEDGE_POLL;
        crate::jit::JitRuntimeStubBinding {
            id: descriptor.id,
            signature: descriptor.signature,
            entry_addr: 0x1000,
        }
    }

    /// One fake binding per compiler-owned inventory slot.
    fn all_jit_bindings() -> Vec<crate::jit::JitRuntimeStubBinding> {
        crate::native_abi::RUNTIME_STUB_DESCRIPTORS
            .iter()
            .filter(|descriptor| !is_vm_owned_runtime_stub(descriptor.id))
            .map(|descriptor| crate::jit::JitRuntimeStubBinding {
                id: descriptor.id,
                signature: descriptor.signature,
                entry_addr: 0x1000 + descriptor.id as usize,
            })
            .collect()
    }

    #[test]
    fn jit_binding_installation_validates_inventory_without_persistent_table() {
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        assert!(!interp.jit_compiler_installed());
        interp.set_jit_compiler(Some(std::sync::Arc::new(BindingHook(all_jit_bindings()))));
        assert!(interp.jit_compiler_installed());
        interp.set_jit_compiler(None);
        assert!(!interp.jit_compiler_installed());
    }

    #[test]
    #[should_panic(expected = "signature family")]
    fn jit_binding_with_wrong_signature_family_panics() {
        let mut binding = poll_binding();
        binding.signature = crate::native_abi::RuntimeStubSignature::LeafValue2;
        Interpreter::new()
            .expect("fixture interpreter bootstrap")
            .set_jit_compiler(Some(std::sync::Arc::new(BindingHook(vec![binding]))));
    }

    #[test]
    #[should_panic(expected = "JIT-owned slot")]
    fn jit_binding_cannot_overwrite_vm_owned_slot() {
        let descriptor = crate::native_abi::STUB_COLLECTION_MAP_GET_LEAF;
        let binding = crate::jit::JitRuntimeStubBinding {
            id: descriptor.id,
            signature: descriptor.signature,
            entry_addr: 0x1000,
        };
        Interpreter::new()
            .expect("fixture interpreter bootstrap")
            .set_jit_compiler(Some(std::sync::Arc::new(BindingHook(vec![binding]))));
    }

    #[test]
    #[should_panic(expected = "left vacant")]
    fn jit_installation_requires_complete_inventory() {
        Interpreter::new()
            .expect("fixture interpreter bootstrap")
            .set_jit_compiler(Some(std::sync::Arc::new(BindingHook(Vec::new()))));
    }

    #[test]
    #[should_panic(expected = "duplicated")]
    fn jit_installation_rejects_duplicate_bindings() {
        let mut bindings = all_jit_bindings();
        bindings.push(bindings[0]);
        Interpreter::new()
            .expect("fixture interpreter bootstrap")
            .set_jit_compiler(Some(std::sync::Arc::new(BindingHook(bindings))));
    }
}
