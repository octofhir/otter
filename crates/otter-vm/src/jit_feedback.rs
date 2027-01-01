//! Dense tier-neutral instruction feedback owned by executable code.
//!
//! The interpreter records observed operand/value classes at numeric
//! bytecode sites while a hot function is still warming up. Cells live in the
//! owning [`crate::CodeBlock`] at the canonical instruction index, so recording
//! and compilation never hash `(function_id, pc)` pairs or copy feedback into a
//! parallel interpreter-owned map.
//!
//! # Contents
//! - [`ArithFeedback`] — decoded arithmetic representation bits.
//! - [`ExecutableCode`] binds the canonical body, live banks and one transition epoch.
//! - [`InstructionFeedback`] — one two-byte cell per CodeBlock instruction.
//! - [`InstructionFeedbackRecorder`] — a vector-bound recording view that
//!   advances the owning vector epoch on material transitions.
//! - Frozen property sites select slots in the contiguous banks. A method
//!   slot holds its load IC and call feedback together. The property
//!   slot also carries its immutable linked site id. Larger property
//!   caches are admitted lazily on the owning source account.
//!
//! # Invariants
//! - **Monotonic.** Bits are only ever set, never cleared. A site that has ever
//!   observed a non-numeric operand can therefore never be mis-speculated as
//!   numeric: the optimizing tier's "numeric only" test fails permanently once
//!   a string / bigint / object operand is seen.
//! - **Advisory.** A site that was never recorded reads as empty
//!   ([`ArithFeedback::is_empty`]); the optimizing tier treats that as unknown
//!   and lowers it generically. Dropping or losing feedback is always sound —
//!   only less fast.
//! - Instruction training requires a JIT hook. Property caches retain
//!   key and receiver proofs in interpreter-only execution as well.
//!   The interpreter can commit own array and string lengths without
//!   observing a miss, calling a getter or recording tier evidence.
//! - Integer arithmetic feedback describes exact numeric values, excluding
//!   negative zero, independently of Int32/Double encoding. It never proves a
//!   physical field word; field summaries retain their own raw tag checks.
//! - A numeric fold cannot reenter the VM. It observes decoded inputs and optional result
//!   from one cell load and preserves both potential epoch transitions.
//! - Call target identity classes occupy four bits each. The state byte
//!   counts the published prefix until the site becomes megamorphic.
//!   Readers validate the sequence before decoding any target identity.
//! - A call site's executions and its function's entries are counted by the
//!   interpreter and by baseline code alike, so their ratio is the site's
//!   calls per entry before the function was optimized.
//! - The vector's feedback epoch advances once per material state transition,
//!   never for an already-recorded observation. Ordinary-call target population
//!   changes advance that epoch; installed code retains its live identity guards
//!   until the tier owner retires its generation. Constructor
//!   families generalize once from unseen to monomorphic to terminal unprepared;
//!   alternating actual constructors cannot keep advancing that epoch.
//! - The isolate's VM thread is the sole property-IC writer and hot-path
//!   reader; generated code reads the same native slots on that thread.
//! - That thread is also the sole writer of every instruction cell, which
//!   background compilation only reads: recording is a relaxed load and, on a
//!   change, a relaxed store, never an atomic read-modify-write.
//! - Published handlers already prove their site was reached. Misses mark
//!   property attempts before any observable effect.
//!   A hot accessor, proxy or throwing site without an IC handler is never
//!   mistaken for an unexecuted branch.
//! - Property slots name shapes weakly (pruned by the full collector). No
//!   `Value`, context, closure, or `this` crosses the CodeBlock boundary. Method distributions remain isolate-owned behind
//!   [`crate::interp::MethodFeedbackDirectory`].
//!
//! # See also
//! - [`crate::CodeBlock`] — owner of the live [`ExecutableCode`].

#![forbid(unsafe_code)]

use std::hint::spin_loop;
use std::sync::atomic::{AtomicU8, AtomicU16, AtomicU32, AtomicU64, Ordering, fence};

#[cfg(test)]
use otter_bytecode::Op;
use otter_resource::ResourceAccount;
use smallvec::SmallVec;

use crate::property_ic::{IcHandler, InstallOutcome, LoadHit, PropertyIcKind, PropertyIcSlot};
use crate::tier_policy::PROFILED_CALL_TARGET_CAPACITY;
use crate::{NumberValue, Value};

#[path = "feedback_storage.rs"]
mod storage;

/// At least one operand was an exact Int32 numeric value, excluding `-0`.
pub const ARITH_INT32: u8 = 1 << 0;
/// At least one operand was a non-int32 (double) number, including
/// NaN / ±Infinity.
pub const ARITH_FLOAT64: u8 = 1 << 1;
const NUMERIC_BITS: u8 = ARITH_INT32 | ARITH_FLOAT64;
/// At least one operand was a string (the `+` concat path, or a relational
/// string comparison).
pub const ARITH_STRING: u8 = 1 << 2;
/// At least one operand was a BigInt.
pub const ARITH_BIGINT: u8 = 1 << 3;
/// At least one operand was none of the above: boolean, null, undefined,
/// symbol, or object (requiring a full `ToPrimitive` / `ToNumeric`).
pub const ARITH_OTHER: u8 = 1 << 4;

/// Non-numeric observation bits. A site with any of these set can never be
/// speculated as a pure numeric operation.
const NON_NUMERIC: u8 = ARITH_STRING | ARITH_BIGINT | ARITH_OTHER;
// Indexed out-of-bounds uses a spare bit in the arithmetic word so the
// dense feedback record stays two bytes while the family domain grows.
const ELEMENT_OUT_OF_BOUNDS_SEEN: u8 = 1 << 5;
const WIDE_KEYED_RECEIVER_SEEN: u8 = 1 << 6;
const ARITH_WIDEN_FLOAT: u8 = 1 << 7;

const ELEMENT_UNSEEN: u8 = 0;
const ELEMENT_DENSE_TAGGED: u8 = 1;
const ELEMENT_DENSE_FLOAT64: u8 = 2;
const ELEMENT_GENERIC: u8 = 3;
/// `ELEMENT_TYPED_BASE + kind` for the nine converted typed-array kinds
/// (`Int8` = 0 … `Float64` = 8).
const ELEMENT_TYPED_BASE: u8 = 4;
const ELEMENT_DENSE_HOLEY_FLOAT64: u8 = 13;
const ELEMENT_STRING: u8 = 14;
const ELEMENT_DENSE_INT32: u8 = 15;
const ELEMENT_DENSE_HOLEY_INT32: u8 = 16;
const ELEMENT_MASK: u8 = 0b0001_1111;

// ConstructorLayoutBody's checked identity allocator never issues u64::MAX.
// Keep the single feedback word monotonic: zero is unseen/provisional, a real
// identity is monomorphic, and this sentinel permanently declines a fit plan.
const CONSTRUCT_FAMILY_UNPREPARED: u64 = u64::MAX;

const CALL_ATTEMPTED_SEEN: u8 = 1 << 5;
const BRANCH_TAKEN_SEEN: u8 = 1 << 6;
const BRANCH_NOT_TAKEN_SEEN: u8 = 1 << 7;

/// Material transition made while recording an ordinary call target.
///
/// A transition never discards installed code; the next compilation reads the
/// changed state, and installed bodies keep their own target guards.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CallTargetTransition {
    /// The observation was already represented by the typed call slot.
    Unchanged,
    /// The previously unseen site recorded its first target.
    BecameMonomorphic,
    /// A populated site gained a target or saturated its bounded population.
    BecamePolymorphic,
}

impl CallTargetTransition {
    /// Whether the dense call-target state changed.
    #[must_use]
    pub(crate) const fn state_changed(self) -> bool {
        !matches!(self, Self::Unchanged)
    }
}

/// Stable non-GC identity observed at an ordinary `Op::Call`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OrdinaryCallTarget {
    /// Plain bytecode function body.
    Bytecode(u32),
    /// Original bootstrap native reached through a declared leaf entry,
    /// identified by that entry's id.
    StaticNative(crate::native_abi::RuntimeStubId),
    /// `%Function.prototype.call%` invoked with this bytecode function as
    /// its receiver: the function the call actually ran.
    FunctionPrototypeCall(u32),
    /// `%Function.prototype.call%` invoked with a native function as its
    /// receiver: that native's declared leaf entry id, or `0` for a native
    /// without one, which the site calls as whichever native it is applied to.
    FunctionPrototypeCallNative(crate::native_abi::RuntimeStubId),
    /// Any NativeFunction reached through its live Host native kernel.
    /// Kind-only feedback carries no callback identity or moving handle.
    Native,
    /// One canonical callable in the current source realm, without a GC handle.
    Intrinsic(crate::IntrinsicCallKind),
}

/// One observed call target and its saturating execution count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CallTargetCount {
    pub(crate) target: OrdinaryCallTarget,
    pub(crate) hits: u32,
}

/// Immutable snapshot of the bounded target population for one `Op::Call`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CallSiteDistribution {
    Mono(CallTargetCount),
    Poly(Box<SmallVec<[CallTargetCount; PROFILED_CALL_TARGET_CAPACITY]>>),
    Megamorphic,
}

/// Stable tier-facing summary of an isolate-owned property IC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum PropertyFeedbackState {
    #[default]
    Empty,
    Uncacheable,
    MonomorphicOwnData {
        shape: crate::object::ShapeHandle,
        slot: u16,
    },
    Polymorphic,
    Megamorphic,
}

const CALL_DISTRIBUTION_EMPTY: u8 = 0;
const CALL_DISTRIBUTION_MONO: u8 = 1;
const CALL_DISTRIBUTION_MEGAMORPHIC: u8 = u8::MAX;
const TARGET_KIND_BITS: usize = 4;
const _: () = assert!(PROFILED_CALL_TARGET_CAPACITY * TARGET_KIND_BITS <= u32::BITS as usize);

#[inline]
fn target_kind_at(kinds: u32, index: usize) -> u8 {
    ((kinds >> (index * TARGET_KIND_BITS)) & 0xf) as u8
}

const CALL_TARGET_BYTECODE: u8 = 0;
const CALL_TARGET_STATIC_NATIVE: u8 = 1;
const CALL_TARGET_FUNCTION_PROTOTYPE_CALL: u8 = 2;
const CALL_TARGET_NATIVE: u8 = 3;
const CALL_TARGET_INTRINSIC: u8 = 4;
const CALL_TARGET_FUNCTION_PROTOTYPE_CALL_NATIVE: u8 = 5;

const fn call_target_kind(target: OrdinaryCallTarget) -> u8 {
    match target {
        OrdinaryCallTarget::Bytecode(_) => CALL_TARGET_BYTECODE,
        OrdinaryCallTarget::StaticNative(_) => CALL_TARGET_STATIC_NATIVE,
        OrdinaryCallTarget::FunctionPrototypeCall(_) => CALL_TARGET_FUNCTION_PROTOTYPE_CALL,
        OrdinaryCallTarget::Native => CALL_TARGET_NATIVE,
        OrdinaryCallTarget::Intrinsic(_) => CALL_TARGET_INTRINSIC,
        OrdinaryCallTarget::FunctionPrototypeCallNative(_) => {
            CALL_TARGET_FUNCTION_PROTOTYPE_CALL_NATIVE
        }
    }
}

const fn call_target_payload(target: OrdinaryCallTarget) -> u32 {
    match target {
        OrdinaryCallTarget::Bytecode(fid) => fid,
        OrdinaryCallTarget::StaticNative(stub_id) => stub_id,
        OrdinaryCallTarget::FunctionPrototypeCall(fid) => fid,
        OrdinaryCallTarget::Native => 0,
        OrdinaryCallTarget::Intrinsic(kind) => kind.feedback_payload(),
        OrdinaryCallTarget::FunctionPrototypeCallNative(stub_id) => stub_id,
    }
}

const fn pack_call_target(target: CallTargetCount) -> u64 {
    (call_target_payload(target.target) as u64) << 32 | target.hits as u64
}

fn unpack_call_target(packed: u64, kind: u8) -> CallTargetCount {
    let payload = (packed >> 32) as u32;
    let target = match kind {
        CALL_TARGET_BYTECODE => OrdinaryCallTarget::Bytecode(payload),
        CALL_TARGET_STATIC_NATIVE => {
            debug_assert!(
                crate::jit_static_native::jit_leaf_builtin(payload).is_some(),
                "native leaf call feedback names a declared entry"
            );
            OrdinaryCallTarget::StaticNative(payload)
        }
        CALL_TARGET_FUNCTION_PROTOTYPE_CALL => OrdinaryCallTarget::FunctionPrototypeCall(payload),
        CALL_TARGET_NATIVE => {
            debug_assert_eq!(
                payload, 0,
                "kind-only native feedback has no identity payload"
            );
            OrdinaryCallTarget::Native
        }
        CALL_TARGET_FUNCTION_PROTOTYPE_CALL_NATIVE => {
            OrdinaryCallTarget::FunctionPrototypeCallNative(payload)
        }
        CALL_TARGET_INTRINSIC => OrdinaryCallTarget::Intrinsic(
            crate::IntrinsicCallKind::from_feedback_payload(payload)
                .expect("atomic call feedback has a valid intrinsic kind"),
        ),
        _ => unreachable!("invalid atomic call target kind"),
    };
    CallTargetCount {
        target,
        hits: packed as u32,
    }
}

/// Fixed-capacity ordinary-call distribution. Target records are packed as
/// `(identity payload, hits)` with one shared word of identity classes.
/// Slots append in order. A published index never changes identity.
#[derive(Debug)]
struct AtomicCallFeedback {
    sequence: AtomicU32,
    state: AtomicU8,
    kinds: AtomicU32,
    targets: [AtomicU64; PROFILED_CALL_TARGET_CAPACITY],
    /// Unseen/provisional zero, one finalized family, or terminal unprepared.
    /// Distinct closure families sharing a body never replace each other.
    construct_family: AtomicU64,
    /// Executions of the site by the interpreter and by baseline code, which
    /// counts through this word's address. Saturates.
    executions: AtomicU32,
}

/// Byte offset of a call site's distribution state from its execution
/// count word: baseline code that counts the site reads the state there to
/// find a site no call has recorded yet (state zero).
pub const CALL_FEEDBACK_STATE_FROM_EXECUTIONS: i32 = std::mem::offset_of!(AtomicCallFeedback, state)
    as i32
    - std::mem::offset_of!(AtomicCallFeedback, executions) as i32;

impl Default for AtomicCallFeedback {
    fn default() -> Self {
        Self {
            sequence: AtomicU32::new(0),
            state: AtomicU8::new(CALL_DISTRIBUTION_EMPTY),
            kinds: AtomicU32::new(0),
            targets: std::array::from_fn(|_| AtomicU64::new(0)),
            construct_family: AtomicU64::new(0),
            executions: AtomicU32::new(0),
        }
    }
}

impl AtomicCallFeedback {
    fn record(&self, observed: OrdinaryCallTarget) -> CallTargetTransition {
        let state = self.state.load(Ordering::Relaxed);
        if state == CALL_DISTRIBUTION_MEGAMORPHIC {
            return CallTargetTransition::Unchanged;
        }
        let count = usize::from(state);
        let kinds = self.kinds.load(Ordering::Relaxed);
        let kind = call_target_kind(observed);
        let payload = call_target_payload(observed);

        // Only the mutator writes this slot. Compare the encoded identities
        // before opening the sequence, so compiler readers can still progress.
        let hit = self.targets[..count]
            .iter()
            .enumerate()
            .find_map(|(index, word)| {
                if target_kind_at(kinds, index) != kind {
                    return None;
                }
                let packed = word.load(Ordering::Relaxed);
                ((packed >> 32) as u32 == payload).then_some((word, packed))
            });
        let sequence = self.sequence.fetch_add(1, Ordering::AcqRel);
        debug_assert_eq!(sequence & 1, 0, "call feedback has one writer");
        let transition = if let Some((word, packed)) = hit {
            // Never carry out of the low hit count into the identity.
            if packed as u32 != u32::MAX {
                word.store(packed + 1, Ordering::Relaxed);
            }
            CallTargetTransition::Unchanged
        } else if count == PROFILED_CALL_TARGET_CAPACITY {
            self.state
                .store(CALL_DISTRIBUTION_MEGAMORPHIC, Ordering::Relaxed);
            CallTargetTransition::BecamePolymorphic
        } else {
            let tags = kinds | (u32::from(kind) << (count * TARGET_KIND_BITS));
            self.kinds.store(tags, Ordering::Relaxed);
            self.targets[count].store(
                pack_call_target(CallTargetCount {
                    target: observed,
                    hits: 1,
                }),
                Ordering::Relaxed,
            );
            self.state.store(state + 1, Ordering::Relaxed);
            if state == CALL_DISTRIBUTION_EMPTY {
                CallTargetTransition::BecameMonomorphic
            } else {
                CallTargetTransition::BecamePolymorphic
            }
        };
        let sequence = self.sequence.fetch_add(1, Ordering::Release);
        debug_assert_eq!(sequence & 1, 1, "call feedback publication must close");
        transition
    }

    fn snapshot(&self) -> Option<CallSiteDistribution> {
        loop {
            let start = self.sequence.load(Ordering::Acquire);
            if start & 1 != 0 {
                spin_loop();
                continue;
            }
            let state = self.state.load(Ordering::Relaxed);
            let kinds = self.kinds.load(Ordering::Relaxed);
            let mut words = [0; PROFILED_CALL_TARGET_CAPACITY];
            if state != CALL_DISTRIBUTION_MEGAMORPHIC {
                for (word, target) in words[..usize::from(state)].iter_mut().zip(&self.targets) {
                    *word = target.load(Ordering::Relaxed);
                }
            }
            fence(Ordering::Acquire);
            if start != self.sequence.load(Ordering::Relaxed) {
                spin_loop();
                continue;
            }
            let decode = |index| unpack_call_target(words[index], target_kind_at(kinds, index));
            return match state {
                CALL_DISTRIBUTION_EMPTY => None,
                CALL_DISTRIBUTION_MONO => Some(CallSiteDistribution::Mono(decode(0))),
                CALL_DISTRIBUTION_MEGAMORPHIC => Some(CallSiteDistribution::Megamorphic),
                count => Some(CallSiteDistribution::Poly(Box::new(
                    (0..usize::from(count)).map(decode).collect(),
                ))),
            };
        }
    }
}

/// Typed view over one `LoadProperty` or `StoreProperty` cache.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PropertyFeedbackSlot<'a> {
    vector: &'a ExecutableCode,
    slot: &'a PropertyIcSlot,
    _vm_thread_only: std::marker::PhantomData<std::rc::Rc<()>>,
}

impl<'a> PropertyFeedbackSlot<'a> {
    /// The native slot generated code reads.
    #[must_use]
    pub(crate) fn native(self) -> &'a PropertyIcSlot {
        self.slot
    }

    /// Record the first property dispatch, including unsupported and throwing
    /// receivers. Repeated attempts leave the epoch unchanged.
    pub(crate) fn record_attempt(self) -> bool {
        let changed = self.slot.record_attempt();
        if changed {
            self.vector.bump_epoch();
        }
        changed
    }

    #[must_use]
    pub(crate) fn attempted(self) -> bool {
        self.slot.attempted()
    }

    /// Record the receiver even on a throwing read. Array and primitive string
    /// lengths are own, non-configurable data properties. Read them directly
    /// before any prototype projection or handle-scope setup. A typed array
    /// instead inherits a getter and can shadow it with an own property.
    #[inline]
    pub(crate) fn probe_named_load(
        self,
        key: &str,
        receiver: Value,
        heap: &otter_gc::GcHeap,
    ) -> Option<LoadHit> {
        let (changed, length) = self
            .slot
            .named_load::<true>(receiver, key == "length", heap);
        if changed {
            self.vector.bump_epoch();
        }
        if let Some(value) = length {
            return Some(LoadHit::Value(value));
        }
        self.cached_named_load(receiver.as_object()?, heap)
    }

    /// Only primitive strings and arrays can supply an unshadowable length.
    #[inline]
    pub(crate) fn interpreter_length(
        self,
        receiver: Value,
        heap: &otter_gc::GcHeap,
        is_length: bool,
    ) -> Option<Value> {
        let (_, value) = self.slot.named_load::<false>(receiver, is_length, heap);
        self.record_attempt();
        value
    }

    /// A getter hit retains its callable until dispatch invokes it.
    #[inline]
    pub(crate) fn cached_named_load(
        self,
        object: crate::object::JsObject,
        heap: &otter_gc::GcHeap,
    ) -> Option<LoadHit> {
        match self.slot.probe_load_hit(object, heap) {
            Some(hit) => {
                debug_assert!(self.attempted());
                self.record_hit();
                Some(hit)
            }
            None => {
                if !self.attempted() {
                    self.record_attempt();
                }
                None
            }
        }
    }

    /// Whether a `length` site has read only Arrays since it first ran.
    #[must_use]
    pub(crate) fn length_reads_arrays_only(self) -> bool {
        self.slot.length_observed() && !self.slot.length_read_non_array()
    }

    /// Whether a `length` site has read only typed arrays since it first ran.
    #[must_use]
    pub(crate) fn length_reads_typed_arrays_only(self) -> bool {
        self.slot.length_observed() && !self.slot.length_read_non_typed_array()
    }

    /// Whether a `length` site has read only primitive strings since it
    /// first ran.
    #[must_use]
    pub(crate) fn length_reads_strings_only(self) -> bool {
        self.slot.length_observed() && !self.slot.length_read_non_string()
    }

    #[must_use]
    pub(crate) fn snapshot_state(self) -> crate::inspect::IcSiteState {
        self.slot.snapshot_state()
    }

    /// The site's feedback, read from a consistent copy of its entries, as a
    /// compilation on any thread reads it.
    #[must_use]
    pub(crate) fn state(self) -> PropertyFeedbackState {
        if self.slot.is_megamorphic() {
            return PropertyFeedbackState::Megamorphic;
        }
        match self.slot.entry_count() {
            0 if self.slot.attempted() => PropertyFeedbackState::Uncacheable,
            0 => PropertyFeedbackState::Empty,
            _ => self
                .slot
                .consistent_mono_own_field()
                .map_or(PropertyFeedbackState::Polymorphic, |(shape, slot)| {
                    PropertyFeedbackState::MonomorphicOwnData { shape, slot }
                }),
        }
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn entry_count(self) -> usize {
        self.slot.entry_count()
    }

    #[must_use]
    pub(crate) fn is_megamorphic(self) -> bool {
        self.slot.is_megamorphic()
    }

    /// Receiver handlers installed so far, or one past the cache's capacity
    /// once the site is megamorphic.
    #[must_use]
    pub(crate) fn population(self) -> u32 {
        if self.slot.is_megamorphic() {
            crate::tier_policy::PROFILED_PROPERTY_PIC_CAPACITY as u32 + 1
        } else {
            self.slot.entry_count() as u32
        }
    }

    pub(crate) fn probe_load(
        self,
        obj: crate::object::JsObject,
        heap: &otter_gc::GcHeap,
    ) -> Option<Value> {
        self.slot.probe_load(obj, heap)
    }

    /// A presence hit checks the guard but never invokes an accessor.
    #[inline]
    pub(crate) fn probe_named_presence(
        self,
        receiver: Value,
        heap: &otter_gc::GcHeap,
    ) -> Option<bool> {
        let found = self.slot.probe_has(receiver.as_object()?, heap)?;
        self.record_hit();
        Some(found)
    }

    #[inline]
    pub(crate) fn record_hit(self) {
        self.slot.record_hit();
    }

    /// Count a miss of an object receiver; whether the site is megamorphic.
    pub(crate) fn record_miss(self) -> bool {
        self.slot.record_miss()
    }

    /// Install a handler; material transitions advance the epoch.
    pub(crate) fn install(self, handler: IcHandler) {
        match self
            .slot
            .install(handler, Some(self.vector.property_account()))
        {
            InstallOutcome::Installed | InstallOutcome::BecameMegamorphic => {
                self.vector.bump_epoch();
            }
            InstallOutcome::Unchanged => {}
        }
    }

    /// The first key, a change in its representation, and the first
    /// conflicting atom each change the evidence available to compilation.
    pub(crate) fn bind_keyed_atom(
        self,
        atom: crate::property_atom::AtomId,
        index: Option<u32>,
    ) -> bool {
        let observation =
            self.slot
                .bind_keyed_atom(atom, index, Some(self.vector.property_account()));
        if observation.changed {
            self.vector.bump_epoch();
        }
        observation.local
    }

    /// Copy every lowerable handler into compile metadata; see
    /// [`PropertyIcSlot::jit_programs`].
    pub(crate) fn jit_programs(
        self,
        atom: u32,
        proofs: &mut impl crate::jit_roots::CompileProofs,
    ) -> Option<Vec<crate::jit::JitCacheIrProgram>> {
        self.slot.jit_programs(atom, proofs)
    }
}

/// Typed view over the bounded target distribution for one ordinary call.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CallFeedbackSlot<'a> {
    vector: &'a ExecutableCode,
    feedback: &'a AtomicCallFeedback,
}

impl CallFeedbackSlot<'_> {
    pub(crate) fn record(self, target: OrdinaryCallTarget) -> CallTargetTransition {
        let transition = self.feedback.record(target);
        if transition.state_changed() {
            self.vector.bump_epoch();
        }
        transition
    }

    /// Count one execution of the site on the isolate mutator.
    #[inline]
    pub(crate) fn note_execution(self) {
        let executions = self.feedback.executions.load(Ordering::Relaxed);
        self.feedback
            .executions
            .store(executions.saturating_add(1), Ordering::Relaxed);
    }

    /// Executions of the site so far.
    #[must_use]
    pub(crate) fn executions(self) -> u32 {
        self.feedback.executions.load(Ordering::Relaxed)
    }

    /// Address of the execution count baseline code increments.
    #[must_use]
    pub(crate) fn executions_address(self) -> u64 {
        self.feedback.executions.as_ptr() as u64
    }

    #[must_use]
    pub(crate) fn distribution(self) -> Option<CallSiteDistribution> {
        self.feedback.snapshot()
    }

    /// Observe one finalized actual family without cycling between closures.
    ///
    /// Initial provisional observations retain the unseen state. A first
    /// finalized identity enables a guarded receiver plan; a different family
    /// or a later provisional family permanently declines that specialization.
    /// Already baked plans remain safe through their exact live family/root and
    /// prototype guards. Only these two material transitions advance the epoch.
    /// The scalar never keeps the family or its base code live. The noalloc
    /// observation is not invoked for an absent or terminal exact source cell.
    pub(crate) fn record_construct_family(self, observe: impl FnOnce() -> u64) {
        let current = self.feedback.construct_family.load(Ordering::Acquire);
        if current == CONSTRUCT_FAMILY_UNPREPARED {
            return;
        }
        // The observation is borrowed for this synchronous noalloc operation;
        // terminal feedback never needs to reread a live family payload.
        let family = observe();
        debug_assert_ne!(family, CONSTRUCT_FAMILY_UNPREPARED);
        let next = match current {
            0 if family == 0 => return,
            0 => family,
            identity if identity == family => return,
            _ => CONSTRUCT_FAMILY_UNPREPARED,
        };
        // Executable feedback has one VM-thread writer. Publish the complete
        // scalar state before advancing its owning vector's transition epoch.
        self.feedback
            .construct_family
            .store(next, Ordering::Release);
        self.vector.bump_epoch();
    }

    pub(crate) fn construct_family(self) -> Option<u64> {
        let identity = self.feedback.construct_family.load(Ordering::Acquire);
        (identity != 0 && identity != CONSTRUCT_FAMILY_UNPREPARED).then_some(identity)
    }
}

/// OR-accumulated representation feedback for one numeric-specialized bytecode
/// site.
///
/// The interpreter folds both operands of every observed execution into the
/// same cell, so the bitset summarises *every representation ever seen at the
/// site*, across executions and across the two operand positions. The
/// optimizing tier reads it to decide whether the site is safe to lower as a
/// speculative `Int32` or `Float64` operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ArithFeedback(u8);

impl ArithFeedback {
    /// Construct a feedback cell directly from raw observation bits. Used when
    /// baking the interpreter cell into the borrow-free compile snapshot.
    #[must_use]
    pub const fn from_bits(bits: u8) -> Self {
        Self(bits)
    }

    /// Raw observation bits, for the baked compile snapshot.
    #[must_use]
    pub const fn bits(self) -> u8 {
        self.0
    }

    /// Cell a never-executed site inherits from a TypeScript `number`
    /// annotation on both its operands.
    ///
    /// Both numeric bits are set, so the site reads as numeric but not as
    /// `int32`-only: an annotation cannot distinguish the two, and the wider
    /// `Float64` lowering covers every Number. The seed is used only where a
    /// real observation is absent, so a warmed-up site can still narrow to
    /// `int32`.
    #[must_use]
    pub const fn number_annotation_seed() -> Self {
        Self(ARITH_INT32 | ARITH_FLOAT64)
    }

    /// `true` when no operand representation has ever been recorded.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Fold both operands of one observed execution into the cell.
    pub fn record(&mut self, lhs: Value, rhs: Value) {
        self.0 |= Self::classify(lhs) | Self::classify(rhs);
    }

    #[inline(always)]
    fn classify_number(number: NumberValue) -> u8 {
        if number.as_exact_i32().is_some() {
            ARITH_INT32
        } else {
            ARITH_FLOAT64
        }
    }

    /// Numeric class for one operand, independently of its Value encoding.
    #[inline(always)]
    fn classify(value: Value) -> u8 {
        if let Some(number) = value.as_number() {
            Self::classify_number(number)
        } else if value.is_string() {
            ARITH_STRING
        } else if value.is_big_int() {
            ARITH_BIGINT
        } else {
            ARITH_OTHER
        }
    }

    /// `true` when every operand ever seen was a number (int32 or double) and
    /// the site was observed at least once — the precondition for speculating a
    /// `Float64` lowering with an "is number" guard.
    #[must_use]
    pub const fn is_numeric_only(self) -> bool {
        self.0 != 0 && (self.0 & NON_NUMERIC) == 0
    }

    /// `true` when every operand ever seen was an exact Int32 numeric value —
    /// the precondition for an unboxed `Int32` lowering with an exact numeric
    /// projection guard, which also accepts integral Double words.
    #[must_use]
    pub const fn is_int32_only(self) -> bool {
        self.0 == ARITH_INT32
    }

    /// `true` when an optimizing lowering may speculate `int32` operands: no
    /// tier has observed a value outside that numeric class. The interpreter
    /// records every operand; baseline code records every class its fast
    /// paths and runtime completions handle except `int32`, so a site no tier
    /// has recorded ran on `int32` operands only, or never ran. A wrong
    /// speculation exits and widens the site.
    #[must_use]
    pub const fn speculates_int32(self) -> bool {
        self.0 & !ARITH_INT32 == 0
    }

    /// The cell after an optimized generation exited at this site.
    ///
    /// Operand observation cannot see an `int32` result that overflowed or a
    /// value the exit refused; the exit itself is the evidence. The site keeps
    /// its numeric observations but is no longer `int32`-only, so a rebuilt
    /// generation speculates no narrower than `Float64` here instead of
    /// re-emitting the speculation that exited.
    #[must_use]
    pub const fn after_optimized_exit(self) -> Self {
        Self(self.0 | ARITH_WIDEN_FLOAT)
    }

    /// `true` when `+` has observed at least one primitive String operand and
    /// no BigInt, object, Symbol, nullish, or Boolean operand. Number bits may
    /// coexist because primitive string concatenation accepts Number on the
    /// other side without observable coercion.
    #[must_use]
    pub const fn is_primitive_string_concat_only(self) -> bool {
        self.0 & ARITH_STRING != 0 && self.0 & (ARITH_BIGINT | ARITH_OTHER) == 0
    }

    /// Every recorded operand was a primitive String.
    #[must_use]
    pub const fn is_string_only(self) -> bool {
        self.0 == ARITH_STRING
    }

    /// `true` when every operand this site saw was a BigInt.
    #[must_use]
    pub const fn is_bigint_only(self) -> bool {
        self.0 == ARITH_BIGINT
    }

    /// `true` when this site has no interpreter observation. This does not
    /// prove that the operation is cold: a compiled lower tier may already
    /// execute it without updating this cell. Consumers must either keep the
    /// generic operation or emit guarded speculation with an exact pre-effect
    /// exit.
    #[must_use]
    pub const fn is_unseen(self) -> bool {
        self.0 == 0
    }
}

/// Dense feedback owned by one canonical CodeBlock instruction.
#[derive(Debug, Default)]
pub struct InstructionFeedback {
    arith: AtomicU8,
    states: AtomicU8,
}

impl Clone for InstructionFeedback {
    fn clone(&self) -> Self {
        Self {
            arith: AtomicU8::new(self.arith.load(Ordering::Relaxed)),
            states: AtomicU8::new(self.states.load(Ordering::Acquire)),
        }
    }
}

impl InstructionFeedback {
    /// Record that one call-family instruction reached semantic dispatch.
    ///
    /// This precedes callable/property resolution, so even a throwing or
    /// otherwise unclassifiable call is no longer mistaken for an unexecuted
    /// cold branch. Returns `true` only on the first attempt.
    pub fn record_call_attempted(&self) -> bool {
        self.set_states(CALL_ATTEMPTED_SEEN)
    }

    /// Set `bits` in the state byte; `true` when any was clear. The VM thread
    /// is the sole writer.
    #[inline(always)]
    fn set_states(&self, bits: u8) -> bool {
        let states = self.states.load(Ordering::Relaxed);
        if states & bits == bits {
            return false;
        }
        self.states.store(states | bits, Ordering::Release);
        true
    }

    /// Whether semantic dispatch has been attempted at this call site.
    #[must_use]
    pub fn call_attempted(&self) -> bool {
        self.states.load(Ordering::Relaxed) & CALL_ATTEMPTED_SEEN != 0
    }

    /// Each newly observed direction advances feedback once. Subsequent
    /// executions of that path need only read the state byte.
    #[inline(always)]
    pub fn record_branch(&self, taken: bool) -> bool {
        self.set_states(if taken {
            BRANCH_TAKEN_SEEN
        } else {
            BRANCH_NOT_TAKEN_SEEN
        })
    }

    /// Observed conditional-branch directions as (taken, fallthrough).
    #[must_use]
    pub fn branch_directions(&self) -> (bool, bool) {
        let states = self.states.load(Ordering::Relaxed);
        (
            states & BRANCH_TAKEN_SEEN != 0,
            states & BRANCH_NOT_TAKEN_SEEN != 0,
        )
    }

    /// Fold one observed arithmetic operand pair into this instruction cell.
    /// Returns `true` when the representation bitset gained at least one bit.
    #[inline(always)]
    pub fn record_arith(&self, lhs: Value, rhs: Value) -> bool {
        let bits = ArithFeedback::classify(lhs) | ArithFeedback::classify(rhs);
        let arith = self.arith.load(Ordering::Relaxed);
        if arith & bits == bits {
            return false;
        }
        self.arith.store(arith | bits, Ordering::Relaxed);
        true
    }

    /// Mark an arithmetic site for float widening after its first overflow bail.
    /// Returns `true` exactly once for the cell.
    pub fn widen_arith_to_float(&self) -> bool {
        let arith = self.arith.load(Ordering::Relaxed);
        if arith & ARITH_WIDEN_FLOAT != 0 {
            return false;
        }
        self.arith
            .store(arith | ARITH_WIDEN_FLOAT, Ordering::Relaxed);
        true
    }

    /// Record the receiver family observed at one `LoadElement` instruction.
    /// Packed and holey numeric arrays merge into the holey family; a site
    /// that sees any other two families becomes permanently generic. Returns
    /// `true` when the bounded family changes.
    pub fn record_element_family(&self, observed: crate::jit::JitElementFamily) -> bool {
        use crate::jit::JitElementFamily as Family;
        let observed = match observed {
            // An empty Array is a transient construction layout. Ignore it
            // only while the site is genuinely unseen; otherwise its exact
            // kind guard would deopt repeatedly without a feedback change.
            Family::Unseen => None,
            Family::DenseTagged => Some(ELEMENT_DENSE_TAGGED),
            Family::DenseInt32 => Some(ELEMENT_DENSE_INT32),
            Family::DenseHoleyInt32 => Some(ELEMENT_DENSE_HOLEY_INT32),
            Family::DenseFloat64 => Some(ELEMENT_DENSE_FLOAT64),
            Family::DenseHoleyFloat64 => Some(ELEMENT_DENSE_HOLEY_FLOAT64),
            Family::Typed(kind) => Some(match crate::jit::JitElementRepr::for_typed_kind(kind) {
                Some(_) => ELEMENT_TYPED_BASE + kind as u8,
                None => ELEMENT_GENERIC,
            }),
            Family::String => Some(ELEMENT_STRING),
            Family::Generic => Some(ELEMENT_GENERIC),
        };
        let mut states = self.states.load(Ordering::Relaxed);
        loop {
            let current = states & ELEMENT_MASK;
            let next_family = match (current, observed) {
                (ELEMENT_UNSEEN, None) => ELEMENT_UNSEEN,
                (ELEMENT_UNSEEN, Some(observed)) => observed,
                (_, None) => ELEMENT_GENERIC,
                (value, Some(observed)) if value == observed => value,
                // Numeric storage with holes generalizes the packed kind.
                (ELEMENT_DENSE_FLOAT64, Some(ELEMENT_DENSE_HOLEY_FLOAT64))
                | (ELEMENT_DENSE_HOLEY_FLOAT64, Some(ELEMENT_DENSE_FLOAT64)) => {
                    ELEMENT_DENSE_HOLEY_FLOAT64
                }
                (ELEMENT_DENSE_INT32, Some(ELEMENT_DENSE_HOLEY_INT32))
                | (ELEMENT_DENSE_HOLEY_INT32, Some(ELEMENT_DENSE_INT32)) => {
                    ELEMENT_DENSE_HOLEY_INT32
                }
                _ => ELEMENT_GENERIC,
            };
            if next_family == current {
                return false;
            }
            let next = (states & !ELEMENT_MASK) | next_family;
            match self.states.compare_exchange_weak(
                states,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return true,
                Err(actual) => states = actual,
            }
        }
    }

    /// Record that an indexed access here named an index its receiver's dense
    /// elements do not hold. Returns `true` exactly once for the cell.
    pub fn record_element_out_of_bounds(&self) -> bool {
        let bits = self.arith.load(Ordering::Relaxed);
        if bits & ELEMENT_OUT_OF_BOUNDS_SEEN != 0 {
            return false;
        }
        self.arith
            .store(bits | ELEMENT_OUT_OF_BOUNDS_SEEN, Ordering::Relaxed);
        true
    }

    /// Whether an indexed access here ever named an index its receiver's
    /// dense elements do not hold, so an in-bounds speculation would leave
    /// generated code.
    #[must_use]
    pub fn element_out_of_bounds(&self) -> bool {
        self.arith.load(Ordering::Relaxed) & ELEMENT_OUT_OF_BOUNDS_SEEN != 0
    }

    /// A computed store saw an ordinary object with more than the default
    /// number of inline fields. This is a sizing hint, never a shape proof.
    pub(crate) fn wide_keyed_receiver(&self) -> bool {
        self.arith.load(Ordering::Relaxed) & WIDE_KEYED_RECEIVER_SEEN != 0
    }

    /// Element receiver family consumed by a compile snapshot.
    #[must_use]
    pub fn element_family(&self) -> crate::jit::JitElementFamily {
        use crate::jit::JitElementFamily as Family;
        match self.states.load(Ordering::Relaxed) & ELEMENT_MASK {
            ELEMENT_DENSE_TAGGED => Family::DenseTagged,
            ELEMENT_DENSE_INT32 => Family::DenseInt32,
            ELEMENT_DENSE_HOLEY_INT32 => Family::DenseHoleyInt32,
            ELEMENT_DENSE_FLOAT64 => Family::DenseFloat64,
            ELEMENT_DENSE_HOLEY_FLOAT64 => Family::DenseHoleyFloat64,
            ELEMENT_STRING => Family::String,
            ELEMENT_GENERIC => Family::Generic,
            code if (ELEMENT_TYPED_BASE..=ELEMENT_TYPED_BASE + 8).contains(&code) => {
                crate::binary::TypedArrayKind::from_u32(u32::from(code - ELEMENT_TYPED_BASE))
                    .map_or(Family::Generic, Family::Typed)
            }
            _ => Family::Unseen,
        }
    }

    /// Address of the arithmetic observation byte. Template code ORs the
    /// representations its own fast paths handle into it; the byte lives as
    /// long as the owning CodeBlock.
    #[must_use]
    pub(crate) fn arith_cell_address(&self) -> u64 {
        self.arith.as_ptr() as u64
    }

    /// Arithmetic bits consumed by a compile snapshot.
    #[must_use]
    pub fn arith_bits(&self) -> u8 {
        let bits = self.arith.load(Ordering::Relaxed);
        if bits & ARITH_WIDEN_FLOAT != 0 {
            ARITH_INT32 | ARITH_FLOAT64
        } else {
            bits & !(ARITH_WIDEN_FLOAT | ELEMENT_OUT_OF_BOUNDS_SEEN | WIDE_KEYED_RECEIVER_SEEN)
        }
    }
}

/// The interpreter owns property caches and literal placement. Tier observations
/// are attached on demand and cannot move after publishing native addresses.
#[derive(Debug)]
pub struct ExecutableCode {
    body: otter_bytecode::FunctionCode,
    properties: Box<[PropertyIcSlot]>,
    methods: Box<[PropertyIcSlot]>,
    allocations: Box<[AtomicU16]>,
    tier: std::sync::OnceLock<storage::TierFeedback>,
    epoch: AtomicU32,
    source_account: ResourceAccount,
}

impl ExecutableCode {
    /// Only a synthetic fixture can replace its body. Preserve every instruction
    /// and site index so its observations remain attached to the same operations.
    pub(crate) fn seed_argument_bindings_for_test(
        &mut self,
        bindings: &[(u16, otter_bytecode::ArgumentBindingStorage)],
        account: &otter_resource::ResourceAccount,
    ) {
        let mut builder = self.body.to_builder();
        builder.mapped_argument_bindings = bindings
            .iter()
            .map(
                |&(argument_index, storage)| otter_bytecode::MappedArgumentBinding {
                    argument_index,
                    storage,
                },
            )
            .collect();
        let mut body = builder.finish();
        body.admit_storage(account).expect("admit fixture aliases");
        self.body = body;
    }

    /// The same frozen records index the live banks and execute the body.
    #[inline]
    pub fn wordcode(&self) -> &otter_bytecode::FunctionCode {
        &self.body
    }

    fn property_account(&self) -> &ResourceAccount {
        &self.source_account
    }

    /// Read one canonical instruction cell.
    #[must_use]
    pub(crate) fn cell(&self, index: usize) -> Option<&InstructionFeedback> {
        self.tier.get()?.cells.get(index)
    }

    /// Pair one canonical cell with this vector's transition epoch.
    #[must_use]
    pub(crate) fn recorder(&self, index: usize) -> Option<InstructionFeedbackRecorder<'_>> {
        self.cell(index)
            .map(|cell| InstructionFeedbackRecorder::new(self, cell))
    }

    /// Property/cache payload for one schema-compatible instruction.
    #[inline]
    #[must_use]
    pub(crate) fn property_slot(
        &self,
        index: usize,
        kind: PropertyIcKind,
    ) -> Option<PropertyFeedbackSlot<'_>> {
        self.property_word(index, self.body.get(index)?)
            .filter(|site| site.slot.kind() == kind)
    }

    /// The PC and ordinal come from one fetch of this vector's frozen word.
    #[inline]
    pub(crate) fn property_word(
        &self,
        index: usize,
        word: &otter_bytecode::wordcode::Instruction,
    ) -> Option<PropertyFeedbackSlot<'_>> {
        Some(self.property_view(self.property(index, word)?))
    }

    fn property_view<'a>(&'a self, slot: &'a PropertyIcSlot) -> PropertyFeedbackSlot<'a> {
        PropertyFeedbackSlot {
            vector: self,
            slot,
            _vm_thread_only: std::marker::PhantomData,
        }
    }

    /// Whether this instruction owns isolate-local method feedback in the
    /// [`crate::interp::MethodFeedbackDirectory`].
    #[cfg(test)]
    #[must_use]
    pub(crate) fn is_method_slot(&self, index: usize) -> bool {
        self.body
            .get(index)
            .is_some_and(|i| i.op == Op::CallMethodValue)
    }

    /// Ordinary-call payload for one call instruction.
    #[must_use]
    pub(crate) fn call_slot(&self, index: usize) -> Option<CallFeedbackSlot<'_>> {
        self.call_at_word(index, self.body.get(index)?)
    }

    pub(crate) fn call_at_word(
        &self,
        index: usize,
        word: &otter_bytecode::wordcode::Instruction,
    ) -> Option<CallFeedbackSlot<'_>> {
        self.call_word(index, word)
            .map(|feedback| CallFeedbackSlot {
                vector: self,
                feedback,
            })
    }

    /// Both halves of a method use one frozen ordinal. The property cache
    /// is always available, the call bank exists only for tiered execution.
    pub(crate) fn method_at_word(
        &self,
        pc: usize,
        word: &otter_bytecode::wordcode::Instruction,
    ) -> Option<(PropertyFeedbackSlot<'_>, Option<CallFeedbackSlot<'_>>)> {
        let site = self.body.site(pc, word)?;
        let (otter_bytecode::wordcode::SiteKind::Method, index) = site else {
            return None;
        };
        let slot = self.property_view(self.methods.get(index)?);
        let call = self.call_by_site(site).map(|feedback| CallFeedbackSlot {
            vector: self,
            feedback,
        });
        Some((slot, call))
    }

    /// Record bounded ordinary-call state through one intent-level operation.
    /// Call sites never coordinate the payload and epoch independently.
    pub(crate) fn record_call(
        &self,
        index: usize,
        target: OrdinaryCallTarget,
    ) -> CallTargetTransition {
        let Some(slot) = self.call_slot(index) else {
            return CallTargetTransition::Unchanged;
        };
        slot.record(target)
    }

    /// Initialize an empty Template call site once. Only the VM thread writes
    /// feedback, and resolution cannot collect, reenter or change the site.
    /// An unrecordable callable closes the site so it stops entering the stub.
    pub(crate) fn observe_baseline_call(
        &self,
        index: usize,
        resolve: impl FnOnce() -> Option<OrdinaryCallTarget>,
    ) {
        let Some(slot) = self.call_slot(index) else {
            return;
        };
        if slot.feedback.state.load(Ordering::Relaxed) != CALL_DISTRIBUTION_EMPTY {
            return;
        }
        match resolve() {
            Some(target) => {
                let _ = slot.feedback.record(target);
            }
            None => slot
                .feedback
                .state
                .store(CALL_DISTRIBUTION_MEGAMORPHIC, Ordering::Release),
        }
        self.bump_epoch();
    }

    /// How many times per entry of the function the call at `index` ran,
    /// given the function's `entries`. A site without call feedback, or a
    /// function never entered, has none.
    #[must_use]
    pub(crate) fn call_frequency(&self, index: usize, entries: u64) -> Option<f32> {
        let executions = self.call_slot(index)?.executions();
        (entries != 0).then(|| (f64::from(executions) / entries as f64) as f32)
    }

    /// Current monotonic epoch of material feedback transitions.
    #[must_use]
    pub fn epoch(&self) -> u32 {
        self.epoch.load(Ordering::Acquire)
    }

    /// Advance the feedback epoch without permitting wraparound.
    #[cold]
    pub(crate) fn bump_epoch(&self) {
        let _ = self
            .epoch
            .try_update(Ordering::Release, Ordering::Relaxed, |epoch| {
                epoch.checked_add(1)
            });
    }

    pub(crate) fn property_stats(&self) -> crate::property_ic::PropertyIcStats {
        let mut stats = crate::property_ic::PropertyIcStats::default();
        for slot in self.property_ic_slots() {
            stats.add(slot.stats());
        }
        stats
    }

    #[cfg(test)]
    pub(crate) fn polymorphic_property_count(&self, kind: PropertyIcKind) -> usize {
        self.property_ic_slots()
            .filter(|slot| slot.kind() == kind && slot.entry_count() > 0)
            .count()
    }

    /// Full-collector weak pass over every property IC of this vector.
    pub(crate) fn sweep_property_ics(&self, heap: &otter_gc::GcHeap) {
        for slot in self.property_ic_slots() {
            slot.sweep_dead(heap);
        }
    }
}

/// One instruction cell paired with its owning feedback-vector epoch.
///
/// Recording through this view preserves the compact two-byte cell while
/// making the rare transition path advance the single function-wide epoch.
#[derive(Debug, Clone, Copy)]
pub(crate) struct InstructionFeedbackRecorder<'a> {
    vector: &'a ExecutableCode,
    cell: &'a InstructionFeedback,
}

impl<'a> InstructionFeedbackRecorder<'a> {
    const fn new(vector: &'a ExecutableCode, cell: &'a InstructionFeedback) -> Self {
        Self { vector, cell }
    }

    #[inline(always)]
    fn note_transition(self, changed: bool) -> bool {
        if changed {
            self.vector.bump_epoch();
        }
        changed
    }

    /// Record arithmetic representations and advance the epoch on new bits.
    #[inline(always)]
    pub(crate) fn record_arith(self, lhs: Value, rhs: Value) -> bool {
        self.note_transition(self.cell.record_arith(lhs, rhs))
    }

    /// Comparisons and immediate forms only observe inputs. A completed
    /// register fold also reports its result. Reuse the arithmetic kernel's
    /// decoded numbers to avoid inspecting boxed tags again.
    #[inline(always)]
    pub(crate) fn record_numeric(
        self,
        lhs: NumberValue,
        rhs: NumberValue,
        result: Option<NumberValue>,
    ) {
        let old = self.cell.arith.load(Ordering::Relaxed);
        if old & NUMERIC_BITS == NUMERIC_BITS {
            return;
        }
        let inputs =
            old | ArithFeedback::classify_number(lhs) | ArithFeedback::classify_number(rhs);
        let completed = inputs | result.map_or(0, ArithFeedback::classify_number);
        if completed != old {
            self.publish_numeric_fold(old, inputs, completed);
        }
    }

    /// Keep both possible transitions out of each arithmetic dispatch arm.
    /// The compiler may sample between publications on a first overflow.
    #[cold]
    #[inline(never)]
    fn publish_numeric_fold(self, old: u8, inputs: u8, completed: u8) {
        if inputs != old {
            self.cell.arith.store(inputs, Ordering::Relaxed);
            self.vector.bump_epoch();
        }
        if completed != inputs {
            self.cell.arith.store(completed, Ordering::Relaxed);
            self.vector.bump_epoch();
        }
    }

    /// Record an element receiver family and advance the epoch on a change.
    pub(crate) fn record_element_family(self, observed: crate::jit::JitElementFamily) -> bool {
        self.note_transition(self.cell.record_element_family(observed))
    }

    #[inline]
    pub(crate) fn element_out_of_bounds(self) -> bool {
        self.cell.element_out_of_bounds()
    }

    /// Remember one overflowing record builder without growing the feedback cell.
    pub(crate) fn observe_keyed_receiver_width(self, wide: impl FnOnce() -> bool) {
        let bits = self.cell.arith.load(Ordering::Relaxed);
        if bits & WIDE_KEYED_RECEIVER_SEEN == 0 && wide() {
            self.cell
                .arith
                .store(bits | WIDE_KEYED_RECEIVER_SEEN, Ordering::Relaxed);
            self.note_transition(true);
        }
    }

    /// Record an indexed access past its receiver's dense elements and
    /// advance the epoch the first time.
    pub(crate) fn record_element_out_of_bounds(self) -> bool {
        self.note_transition(self.cell.record_element_out_of_bounds())
    }

    /// Record the first call attempt and advance the owning feedback epoch.
    pub(crate) fn record_call_attempted(self) -> bool {
        self.note_transition(self.cell.record_call_attempted())
    }

    /// Record a branch sample and advance the epoch on a newly seen direction.
    #[inline(always)]
    pub(crate) fn record_branch(self, taken: bool) -> bool {
        self.note_transition(self.cell.record_branch(taken))
    }

    /// Mark arithmetic widening and advance the epoch only on its first bail.
    pub(crate) fn widen_arith_to_float(self) -> bool {
        self.note_transition(self.cell.widen_arith_to_float())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::heap_read::RootCurrent as _;

    fn feedback_for(ops: impl IntoIterator<Item = Op>) -> ExecutableCode {
        let code = ExecutableCode::for_fixture(&storage::fixture_body(ops), 0);
        code.prepare_tier_feedback().unwrap();
        code
    }

    #[test]
    fn an_optimized_exit_widens_an_int32_site_but_keeps_it_numeric() {
        let site = ArithFeedback::from_bits(ARITH_INT32);
        assert!(site.is_int32_only());
        let exited = site.after_optimized_exit();
        assert!(!exited.is_int32_only());
        assert!(exited.is_numeric_only());
        assert_eq!(exited.after_optimized_exit(), exited);
    }

    #[test]
    fn empty_is_neither_numeric_nor_int32() {
        let fb = ArithFeedback::default();
        assert!(fb.is_empty());
        assert!(!fb.is_numeric_only());
        assert!(!fb.is_int32_only());
    }

    #[test]
    fn pure_int32_site_is_int32_and_numeric() {
        let mut fb = ArithFeedback::default();
        fb.record(Value::number_i32(3), Value::number_i32(4));
        fb.record(Value::number_i32(-1), Value::number_i32(0));
        assert!(fb.is_int32_only());
        assert!(fb.is_numeric_only());
    }

    #[test]
    fn semantic_integer_feedback_accepts_double_words_without_losing_widening() {
        let cell = InstructionFeedback::default();
        for integer in [i32::MIN, -731, 0, 719, i32::MAX] {
            let value = Value::double(f64::from(integer));
            assert_eq!(value.as_i32(), None, "encoding stays Double");
            assert_eq!(
                crate::jit::JitParameterWidening::of(value),
                crate::jit::JitParameterWidening::Int32
            );
            cell.record_arith(value, Value::number_i32(1));
            assert_eq!(cell.arith_bits(), ARITH_INT32);
        }
        assert!(cell.widen_arith_to_float());
        cell.record_arith(Value::double(0.0), Value::double(1.0));
        assert_eq!(cell.arith_bits(), ARITH_INT32 | ARITH_FLOAT64);

        for number in [
            -0.0,
            -0.5,
            0.5,
            f64::from(i32::MIN) - 1.0,
            f64::from(i32::MAX) + 1.0,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
        ] {
            let cell = InstructionFeedback::default();
            assert_eq!(
                crate::jit::JitParameterWidening::of(Value::double(number)),
                crate::jit::JitParameterWidening::Number
            );
            cell.record_arith(Value::double(number), Value::number_i32(1));
            assert_eq!(cell.arith_bits(), ARITH_INT32 | ARITH_FLOAT64);
        }
    }

    #[test]
    fn mixed_int_and_double_is_numeric_not_int32() {
        let mut fb = ArithFeedback::default();
        fb.record(Value::number_i32(3), Value::number_f64(2.5));
        assert!(!fb.is_int32_only());
        assert!(fb.is_numeric_only());
    }

    #[test]
    fn any_string_operand_poisons_numeric() {
        let mut fb = ArithFeedback::default();
        fb.record(Value::number_i32(3), Value::number_i32(4));
        fb.record(Value::number_f64(1.0), Value::undefined());
        assert!(!fb.is_numeric_only());
        assert!(!fb.is_int32_only());
        assert_eq!(fb.bits() & ARITH_OTHER, ARITH_OTHER);
    }

    #[test]
    fn primitive_string_concat_feedback_excludes_observable_coercion() {
        for bits in [
            ARITH_STRING,
            ARITH_STRING | ARITH_INT32,
            ARITH_STRING | ARITH_FLOAT64,
        ] {
            assert!(ArithFeedback::from_bits(bits).is_primitive_string_concat_only());
        }
        for bits in [
            0,
            ARITH_INT32,
            ARITH_STRING | ARITH_BIGINT,
            ARITH_STRING | ARITH_OTHER,
        ] {
            assert!(!ArithFeedback::from_bits(bits).is_primitive_string_concat_only());
        }
    }

    #[test]
    fn dense_cell_widens_arith_to_float_once() {
        let cell = InstructionFeedback::default();
        cell.record_arith(Value::number_i32(1), Value::number_i32(2));
        assert_eq!(cell.arith_bits(), ARITH_INT32);
        assert!(cell.widen_arith_to_float());
        assert!(!cell.widen_arith_to_float());
        assert_eq!(cell.arith_bits(), ARITH_INT32 | ARITH_FLOAT64);
    }

    #[test]
    fn out_of_bounds_store_bit_is_sticky_and_independent_of_the_family() {
        use crate::jit::JitElementFamily as Family;
        let cell = InstructionFeedback::default();
        assert!(!cell.element_out_of_bounds());
        assert!(cell.record_element_family(Family::DenseTagged));
        assert!(cell.record_element_out_of_bounds());
        assert_eq!(cell.arith_bits(), 0);
        assert!(cell.record_arith(Value::number_i32(1), Value::number_i32(2)));
        assert_eq!(cell.arith_bits(), ARITH_INT32);
        assert!(!cell.record_element_out_of_bounds());
        assert!(cell.element_out_of_bounds());
        assert_eq!(cell.element_family(), Family::DenseTagged);
        // A later family transition keeps the bit.
        assert!(cell.record_element_family(Family::Generic));
        assert!(cell.element_out_of_bounds());
    }

    #[test]
    fn integer_holes_generalize_packed_integer_feedback() {
        use crate::jit::JitElementFamily as Family;
        let cell = InstructionFeedback::default();
        assert!(cell.record_element_family(Family::DenseInt32));
        assert!(cell.record_element_family(Family::DenseHoleyInt32));
        assert!(!cell.record_element_family(Family::DenseInt32));
        assert_eq!(cell.element_family(), Family::DenseHoleyInt32);
        assert!(!cell.call_attempted());
    }

    #[test]
    fn dense_cell_layout_stays_compact() {
        assert_eq!(std::mem::size_of::<InstructionFeedback>(), 2);
    }

    #[test]
    fn transient_holey_arrays_do_not_poison_packed_numeric_feedback() {
        use crate::jit::JitElementFamily as Family;

        let cell = InstructionFeedback::default();
        assert!(!cell.record_element_family(Family::Unseen));
        assert_eq!(cell.element_family(), Family::Unseen);
        assert!(cell.record_element_family(Family::DenseFloat64));
        assert_eq!(cell.element_family(), Family::DenseFloat64);
        assert!(!cell.record_element_family(Family::DenseFloat64));
        assert!(cell.record_element_family(Family::Unseen));
        assert_eq!(cell.element_family(), Family::Generic);
        assert!(!cell.record_element_family(Family::DenseTagged));
    }

    #[test]
    fn branch_feedback_publishes_each_direction_once() {
        let cell = InstructionFeedback::default();
        assert_eq!(cell.branch_directions(), (false, false));
        assert!(cell.record_branch(true));
        assert_eq!(cell.branch_directions(), (true, false));
        assert!(cell.record_branch(false));
        assert!(!cell.record_branch(false));
        assert!(!cell.record_branch(true));
        assert_eq!(cell.branch_directions(), (true, true));
        assert_eq!(cell.clone().branch_directions(), (true, true));
    }

    #[test]
    fn call_attempt_feedback_is_monotonic_and_survives_clone() {
        let cell = InstructionFeedback::default();
        assert!(!cell.call_attempted());
        assert!(cell.record_call_attempted());
        assert!(cell.call_attempted());
        assert!(!cell.record_call_attempted());
        assert!(cell.clone().call_attempted());
    }

    #[test]
    fn call_attempt_advances_vector_epoch_once() {
        let vector = feedback_for([Op::Call]);
        let feedback = vector.recorder(0).expect("call feedback cell");
        assert!(feedback.record_call_attempted());
        assert_eq!(vector.epoch(), 1);
        assert!(!feedback.record_call_attempted());
        assert_eq!(vector.epoch(), 1);
    }

    #[test]
    fn numeric_comparison_preserves_feedback_across_encodings() {
        let vector = feedback_for([Op::LessThan, Op::LessThan]);
        let decoded = vector.recorder(0).unwrap();
        let generic = vector.recorder(1).unwrap();
        let int = Value::number_i32;
        let double = Value::double;
        for (lhs, rhs) in [
            (int(0), double(2.0)),
            (double(2.0), int(-1)),
            (double(-0.0), int(0)),
            (double(f64::NAN), double(0.5)),
        ] {
            let before = vector.epoch();
            decoded.record_numeric(lhs.as_number().unwrap(), rhs.as_number().unwrap(), None);
            let middle = vector.epoch();
            generic.record_arith(lhs, rhs);
            assert_eq!(middle - before, vector.epoch() - middle);
            assert_eq!(decoded.cell.arith_bits(), generic.cell.arith_bits());
        }
    }

    #[test]
    fn numeric_fold_preserves_pair_and_result_transitions() {
        let int = Value::number_i32;
        let double = Value::double;
        let cases = [
            (int(i32::MAX), int(1), double(2_147_483_648.0)),
            (double(1.5), double(0.5), int(2)),
            (double(3.0), int(1), double(4.0)),
            (int(0), int(-1), double(-0.0)),
            (double(f64::NAN), double(0.5), double(f64::NAN)),
        ];
        for first in cases {
            let vector = feedback_for([Op::Add, Op::Add]);
            let folded = vector.recorder(0).unwrap();
            let separate = vector.recorder(1).unwrap();
            for (lhs, rhs, result) in [first, first].into_iter().chain(cases) {
                let before = vector.epoch();
                folded.record_numeric(
                    lhs.as_number().unwrap(),
                    rhs.as_number().unwrap(),
                    Some(result.as_number().unwrap()),
                );
                let middle = vector.epoch();
                separate.record_arith(lhs, rhs);
                separate.record_arith(result, result);
                assert_eq!(middle - before, vector.epoch() - middle);
                assert_eq!(folded.cell.arith_bits(), separate.cell.arith_bits());
            }
        }
    }

    #[test]
    fn vector_epoch_advances_once_per_material_transition() {
        let vector = feedback_for([Op::Call]);
        let feedback = vector.recorder(0).unwrap();
        assert_eq!(vector.epoch(), 0);

        assert!(feedback.record_arith(Value::number_i32(1), Value::number_i32(2)));
        assert_eq!(vector.epoch(), 1);
        assert!(!feedback.record_arith(Value::number_i32(3), Value::number_i32(4)));
        assert_eq!(vector.epoch(), 1);
        assert!(feedback.record_arith(Value::number_f64(1.5), Value::number_i32(4)));
        assert_eq!(vector.epoch(), 2);

        assert!(feedback.record_branch(true));
        assert_eq!(vector.epoch(), 3);
        assert!(!feedback.record_branch(true));
        assert_eq!(vector.epoch(), 3);
        assert!(feedback.record_branch(false));
        assert_eq!(vector.epoch(), 4);

        assert_eq!(
            vector.record_call(0, OrdinaryCallTarget::Bytecode(7)),
            CallTargetTransition::BecameMonomorphic
        );
        assert_eq!(vector.epoch(), 5);
        assert_eq!(
            vector.record_call(0, OrdinaryCallTarget::Bytecode(7)),
            CallTargetTransition::Unchanged
        );
        assert_eq!(vector.epoch(), 5);
        assert_eq!(
            vector.record_call(0, OrdinaryCallTarget::Bytecode(8)),
            CallTargetTransition::BecamePolymorphic
        );
        assert_eq!(vector.epoch(), 6);

        assert!(feedback.widen_arith_to_float());
        assert_eq!(vector.epoch(), 7);
        assert!(!feedback.widen_arith_to_float());
        assert_eq!(vector.epoch(), 7);
        assert_eq!(std::mem::size_of::<InstructionFeedback>(), 2);
    }

    #[test]
    fn baseline_call_observes_only_empty_call_slots_and_publishes_once() {
        let vector = feedback_for([Op::Add, Op::Call, Op::CallMethodValue]);
        for index in [0, usize::MAX] {
            vector.observe_baseline_call(index, || panic!("no call slot"));
        }
        assert_eq!(vector.epoch(), 0);
        let target = OrdinaryCallTarget::Bytecode(9);
        vector.observe_baseline_call(1, || Some(target));
        vector.observe_baseline_call(2, || None);
        for index in [1, 2] {
            vector.observe_baseline_call(index, || panic!("already trained"));
        }
        assert_eq!(vector.epoch(), 2);
        assert_eq!(
            vector.call_slot(1).unwrap().distribution(),
            Some(CallSiteDistribution::Mono(CallTargetCount {
                target,
                hits: 1
            }))
        );
        assert_eq!(
            vector.call_slot(2).unwrap().distribution(),
            Some(CallSiteDistribution::Megamorphic)
        );
    }

    #[test]
    fn fixed_super_construct_owns_call_feedback() {
        let vector = feedback_for([Op::SuperConstruct]);

        assert_eq!(
            vector.record_call(0, OrdinaryCallTarget::Bytecode(17)),
            CallTargetTransition::BecameMonomorphic
        );
        assert_eq!(
            vector.call_slot(0).unwrap().distribution(),
            Some(CallSiteDistribution::Mono(CallTargetCount {
                target: OrdinaryCallTarget::Bytecode(17),
                hits: 1,
            }))
        );
    }

    #[test]
    fn constructor_family_feedback_saturates_without_losing_initial_finalization() {
        for op in [
            Op::New,
            Op::NewSpread,
            Op::SuperConstruct,
            Op::SuperConstructSpread,
        ] {
            let vector = feedback_for([op]);
            for _ in 0..7 {
                vector.call_slot(0).unwrap().record_construct_family(|| 0);
                assert_eq!(vector.epoch(), 0, "{op:?}: provisional sampling");
                assert_eq!(vector.call_slot(0).unwrap().construct_family(), None);
            }
            vector
                .call_slot(0)
                .unwrap()
                .record_construct_family(|| u64::MAX - 1);
            assert_eq!(vector.epoch(), 1);
            assert_eq!(
                vector.call_slot(0).unwrap().construct_family(),
                Some(u64::MAX - 1)
            );
            vector
                .call_slot(0)
                .unwrap()
                .record_construct_family(|| u64::MAX - 1);
            assert_eq!(vector.epoch(), 1);
            vector.call_slot(0).unwrap().record_construct_family(|| 17);
            assert_eq!(vector.epoch(), 2);
            assert_eq!(vector.call_slot(0).unwrap().construct_family(), None);
            for family in [0, 17, 19, u64::MAX - 1, 0, 17] {
                vector.call_slot(0).unwrap().record_construct_family(|| {
                    panic!("{op:?}: terminal cell must not observe family {family}")
                });
                assert_eq!(vector.epoch(), 2, "{op:?}: terminal fallback");
                assert_eq!(vector.call_slot(0).unwrap().construct_family(), None);
            }
        }
    }

    #[test]
    fn a_provisional_family_after_a_prepared_family_declines_once() {
        let vector = feedback_for([Op::New]);
        vector.call_slot(0).unwrap().record_construct_family(|| 41);
        assert_eq!(vector.epoch(), 1);
        vector.call_slot(0).unwrap().record_construct_family(|| 0);
        assert_eq!(vector.epoch(), 2);
        assert_eq!(vector.call_slot(0).unwrap().construct_family(), None);
        for family in [41, 0, 43, 41] {
            vector.call_slot(0).unwrap().record_construct_family(|| {
                panic!("terminal provisional cell must not observe family {family}")
            });
            assert_eq!(vector.epoch(), 2);
            assert_eq!(vector.call_slot(0).unwrap().construct_family(), None);
        }
    }

    #[test]
    fn method_call_owns_function_call_target_feedback() {
        let vector = feedback_for([Op::CallMethodValue]);
        assert!(vector.is_method_slot(0));
        assert!(vector.property_slot(0, PropertyIcKind::Load).is_some());
        assert_eq!(
            vector.record_call(0, OrdinaryCallTarget::FunctionPrototypeCall(41)),
            CallTargetTransition::BecameMonomorphic
        );
        assert!(matches!(
            vector.call_slot(0).and_then(|slot| slot.distribution()),
            Some(CallSiteDistribution::Mono(CallTargetCount {
                target: OrdinaryCallTarget::FunctionPrototypeCall(41),
                hits: 1,
            }))
        ));
        // The same function called directly is a different target.
        assert_eq!(
            vector.record_call(0, OrdinaryCallTarget::Bytecode(41)),
            CallTargetTransition::BecamePolymorphic
        );
    }

    #[test]
    fn spread_call_family_owns_typed_call_feedback() {
        for op in [Op::CallSpread, Op::NewSpread, Op::SuperConstructSpread] {
            let vector = feedback_for([op]);
            assert_eq!(
                vector.record_call(0, OrdinaryCallTarget::Bytecode(23)),
                CallTargetTransition::BecameMonomorphic,
                "{op:?}"
            );
            assert!(matches!(
                vector.call_slot(0).and_then(|slot| slot.distribution()),
                Some(CallSiteDistribution::Mono(CallTargetCount {
                    target: OrdinaryCallTarget::Bytecode(23),
                    hits: 1,
                }))
            ));
        }
    }

    #[test]
    fn intrinsic_targets_keep_distinct_kinds_counts_and_epoch_without_handles() {
        let vector = feedback_for([Op::Call, Op::New]);
        // As many distinct kinds as a polymorphic site profiles.
        let profiled = &crate::IntrinsicCallKind::ALL[..PROFILED_CALL_TARGET_CAPACITY];
        for index in 0..2 {
            for (ordinal, &kind) in profiled.iter().enumerate() {
                let target = OrdinaryCallTarget::Intrinsic(kind);
                assert_eq!(
                    vector.record_call(index, target),
                    if ordinal == 0 {
                        CallTargetTransition::BecameMonomorphic
                    } else {
                        CallTargetTransition::BecamePolymorphic
                    }
                );
                assert_eq!(
                    vector.record_call(index, target),
                    CallTargetTransition::Unchanged
                );
            }
            let Some(CallSiteDistribution::Poly(targets)) =
                vector.call_slot(index).and_then(|slot| slot.distribution())
            else {
                panic!("every canonical kind remains a typed target population");
            };
            assert_eq!(targets.len(), profiled.len());
            for &kind in profiled {
                assert!(targets.contains(&CallTargetCount {
                    target: OrdinaryCallTarget::Intrinsic(kind),
                    hits: 2,
                }));
            }
        }
        assert_eq!(vector.epoch(), 2 * profiled.len() as u32);
    }

    #[test]
    fn typed_atomic_slots_keep_code_blocks_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<ExecutableCode>();
    }

    #[test]
    fn named_length_reads_live_arrays_and_utf16_without_installing_handlers() {
        let mut heap = otter_gc::GcHeap::new().unwrap();
        let vector = feedback_for([Op::LoadProperty]);
        let slot = vector.property_slot(0, PropertyIcKind::Load).unwrap();
        let array = crate::array::alloc_array_old_for_fixture(&mut heap).unwrap();
        assert_eq!(
            slot.interpreter_length(Value::array(array), &heap, false),
            None
        );
        assert_eq!(slot.interpreter_length(Value::NULL, &heap, true), None);
        assert!(slot.attempted());
        assert_eq!(
            slot.interpreter_length(Value::array(array), &heap, true),
            Some(Value::number_i32(0))
        );
        assert_eq!(
            slot.interpreter_length(Value::number_i32(1), &heap, false),
            None
        );
        assert!(slot.attempted());
        assert!(!slot.length_reads_arrays_only());
        assert!(!slot.length_reads_strings_only());
        assert!(!slot.length_reads_typed_arrays_only());
        assert!(!slot.native().read_number_receiver());
        assert_eq!(vector.epoch(), 1);
        for size in [0, u32::MAX] {
            crate::array::set_length(array, &mut heap, size as usize).unwrap();
            assert_eq!(
                slot.interpreter_length(Value::array(array), &heap, true),
                Some(Value::number_u32(size))
            );
            assert_eq!(
                slot.probe_named_load("length", Value::array(array), &heap),
                Some(LoadHit::Value(Value::number_u32(size)))
            );
            assert!(slot.length_reads_arrays_only());
            assert!(!slot.length_reads_strings_only());
            assert!(!slot.length_reads_typed_arrays_only());
            assert_eq!(vector.epoch(), 2);
        }
        let string = crate::JsString::from_str("a😀", &mut heap).unwrap();
        assert_eq!(
            slot.interpreter_length(Value::string(string), &heap, true),
            Some(Value::number_i32(3))
        );
        assert_eq!(vector.epoch(), 2);
        assert_eq!(
            slot.probe_named_load("length", Value::string(string), &heap),
            Some(LoadHit::Value(Value::number_i32(3)))
        );
        assert!(!slot.length_reads_arrays_only());
        assert!(!slot.length_reads_strings_only());
        assert_eq!(vector.epoch(), 3);
        assert_eq!(
            slot.probe_named_load("length", Value::number_i32(9), &heap),
            None
        );
        assert!(slot.native().read_number_receiver());
        assert_eq!(vector.epoch(), 4);
        assert_eq!(slot.population(), 0);
    }

    #[test]
    fn property_slot_publishes_stable_own_data_summary() {
        use crate::object;

        let mut heap = otter_gc::GcHeap::new().expect("heap");
        let obj = object::alloc_object_old_for_fixture(&mut heap).expect("object");
        let key = object::intern_fixture_key(&mut heap, "x");
        object::append_shaped_data_for_fixture(obj, &mut heap, key, Value::number_i32(1));
        assert!(!object::is_dictionary(obj, &heap));
        let resolved = crate::cache_ir::resolve_atom_data_slot(obj, &heap, key).expect("load stub");
        let handler = IcHandler::load_resolved(object::keyed_shape(obj, &heap), &resolved)
            .expect("own-field handler");
        let vector = feedback_for([Op::LoadProperty]);
        let slot = vector
            .property_slot(0, PropertyIcKind::Load)
            .expect("typed property slot");
        let receiver = Value::object(obj);
        slot.install(handler);
        assert!(slot.attempted());
        assert_eq!(vector.epoch(), 1);
        for _ in 0..4 {
            assert_eq!(
                slot.cached_named_load(obj, &heap),
                Some(LoadHit::Value(Value::number_i32(1)))
            );
        }
        assert_eq!(slot.probe_named_presence(receiver, &heap), Some(true));
        assert_eq!(slot.native().stats().load_hits, 5);
        assert_eq!(vector.epoch(), 1);
        assert!(matches!(
            slot.state(),
            PropertyFeedbackState::MonomorphicOwnData { slot: 0, .. }
        ));
    }

    #[test]
    fn has_property_owns_no_typed_property_feedback_slot() {
        let vector = feedback_for([Op::HasProperty]);

        assert!(vector.property_slot(0, PropertyIcKind::Load).is_none());
        assert!(vector.property_slot(0, PropertyIcKind::Store).is_none());
    }

    #[test]
    fn method_slot_owns_its_property_program() {
        let vector = feedback_for([Op::CallMethodValue]);
        let slot = vector
            .property_slot(0, PropertyIcKind::Load)
            .expect("method load IC");
        assert_eq!(slot.state(), PropertyFeedbackState::Empty);
        assert!(vector.is_method_slot(0));
    }

    #[test]
    fn uncacheable_property_attempt_advances_epoch_once_and_inspects_as_executed() {
        let vector = feedback_for([Op::LoadProperty, Op::StorePropertyStrict]);
        for (index, kind) in [(0, PropertyIcKind::Load), (1, PropertyIcKind::Store)] {
            let slot = vector.property_slot(index, kind).expect("property slot");
            assert!(!slot.attempted());
            assert!(slot.record_attempt());
            assert_eq!(vector.epoch(), index as u32 + 1);
            assert_eq!(slot.state(), PropertyFeedbackState::Uncacheable);
            assert_eq!(
                slot.snapshot_state(),
                crate::inspect::IcSiteState::Uncacheable
            );
            assert_eq!(slot.population(), 0);
            assert!(!slot.record_attempt());
            assert_eq!(vector.epoch(), index as u32 + 1);
        }
    }

    #[test]
    fn property_slot_owns_state_counters_and_epoch_until_codeblock_drop() {
        use crate::object;

        const NAMES: [&str; 5] = ["p0", "p1", "p2", "p3", "p4"];
        let mut heap = object::fixture_heap();
        let roots = otter_gc::HandleScope::new(heap.handle_stack());
        let x = object::intern_fixture_key(&mut heap, "x");
        let mut handlers = Vec::new();
        for name in NAMES {
            let obj = object::alloc_object_old_for_fixture(&mut heap).expect("object");
            let _root = roots.local(obj, &heap);
            let distinct = object::intern_fixture_key(&mut heap, name);
            object::append_shaped_data_for_fixture(obj, &mut heap, distinct, Value::null());
            object::append_shaped_data_for_fixture(obj, &mut heap, x, Value::number_i32(1));
            let resolved = crate::cache_ir::resolve_atom_data_slot(obj, &heap, x).unwrap();
            handlers.push(
                IcHandler::load_resolved(object::keyed_shape(obj, &heap), &resolved).unwrap(),
            );
        }
        let vector = feedback_for([Op::LoadProperty]);
        let slot = vector
            .property_slot(0, PropertyIcKind::Load)
            .expect("load property IC");
        let mut handlers = handlers.into_iter();
        for expected_epoch in 1..=4 {
            slot.install(handlers.next().unwrap());
            assert_eq!(vector.epoch(), expected_epoch);
        }
        for _ in 0..4 {
            assert!(!slot.record_miss());
            assert_eq!(vector.epoch(), 4);
        }
        slot.install(handlers.next().unwrap());
        assert!(slot.is_megamorphic(), "megamorphic is CodeBlock-terminal");
        assert_eq!(vector.epoch(), 5);
        for _ in 0..2048 {
            slot.record_miss();
        }
        assert_eq!(vector.epoch(), 5);

        let stats = vector.property_stats();
        assert_eq!(stats.load_installs, 4);
        assert_eq!(stats.load_misses, 4);
        assert_eq!(stats.load_disables, 1);
    }

    #[test]
    fn strict_store_and_method_ops_receive_schema_typed_property_slots() {
        let vector = feedback_for([Op::StorePropertyStrict, Op::CallMethodValue]);
        assert!(vector.property_slot(0, PropertyIcKind::Store).is_some());
        assert!(vector.property_slot(0, PropertyIcKind::Load).is_none());
        assert!(vector.property_slot(1, PropertyIcKind::Load).is_some());
        assert!(vector.is_method_slot(1));
    }

    #[test]
    fn packed_call_kinds_preserve_overlapping_payloads_and_the_last_slot() {
        use OrdinaryCallTarget::*;
        assert_eq!(size_of::<AtomicCallFeedback>(), 88);
        let feedback = AtomicCallFeedback::default();
        let targets = [
            Bytecode(0),
            Native,
            FunctionPrototypeCall(0),
            FunctionPrototypeCallNative(0),
            Bytecode(u32::MAX),
            FunctionPrototypeCall(u32::MAX),
            Bytecode(1),
            FunctionPrototypeCallNative(1),
        ];
        for (index, &target) in targets.iter().enumerate() {
            for _ in 0..=index {
                feedback.record(target);
            }
        }
        let Some(CallSiteDistribution::Poly(snapshot)) = feedback.snapshot() else {
            panic!("all eight targets should fit");
        };
        assert_eq!(snapshot.len(), targets.len());
        for (index, &target) in targets.iter().enumerate() {
            assert_eq!(
                snapshot[index],
                CallTargetCount {
                    target,
                    hits: index as u32 + 1
                }
            );
        }
        feedback.record(Bytecode(2));
        assert_eq!(feedback.snapshot(), Some(CallSiteDistribution::Megamorphic));
        assert_eq!(feedback.record(Native), CallTargetTransition::Unchanged);
    }

    #[test]
    fn atomic_call_hits_saturate_and_snapshot_without_heap_mutation() {
        let feedback = AtomicCallFeedback::default();
        feedback.targets[0].store(
            pack_call_target(CallTargetCount {
                target: OrdinaryCallTarget::Bytecode(u32::MAX),
                hits: u32::MAX,
            }),
            Ordering::Relaxed,
        );
        feedback
            .state
            .store(CALL_DISTRIBUTION_MONO, Ordering::Relaxed);

        assert_eq!(
            feedback.record(OrdinaryCallTarget::Bytecode(u32::MAX)),
            CallTargetTransition::Unchanged
        );
        assert_eq!(
            feedback.snapshot(),
            Some(CallSiteDistribution::Mono(CallTargetCount {
                target: OrdinaryCallTarget::Bytecode(u32::MAX),
                hits: u32::MAX,
            }))
        );
    }
}
