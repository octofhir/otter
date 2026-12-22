//! ECMA-262 promise state for the new-engine VM.
//!
//! Promises are heap-shared JavaScript objects with a small state
//! machine and reaction queues. Active VM/runtime paths can allocate pure
//! promise state through root-aware young-generation helpers; legacy external
//! helpers still take an explicit [`otter_gc::GcHeap`] so there is no hidden
//! thread-local heap lookup.
//!
//! # Contents
//!
//! - [`JsPromise`] — promise operation contract.
//! - [`JsPromiseHandle`] / [`PurePromise`] — value-level handle and
//!   GC-managed pure promise body.
//! - [`PromiseState`] — pending / fulfilled / rejected.
//! - [`PromiseReaction`] — queued reaction payloads, including
//!   explicit parked-frame resume payloads for async functions.
//! - [`PromiseCapability`] — `{ promise, resolve, reject }`
//!   plus the VM context that owns later settlement work.
//!
//! # Invariants
//!
//! - Settlement is one-shot: fulfilling or rejecting an already
//!   settled promise is a no-op.
//! - Reactions are FIFO within the selected fulfill/reject bucket.
//! - Promise bodies trace their settled value, queued reactions,
//!   reaction capabilities, and parked-frame payloads.
//! - Storing a GC-bearing value into a promise body fires a write
//!   barrier against the owning body.
//!
//! # See also
//!
//! - <https://tc39.es/ecma262/#sec-promise-objects>
//! - [GC API](../../../docs/book/src/engine/gc-api.md)

use crate::Value;
use crate::execution_context::ExecutionContext;
use crate::microtask::{Microtask, MicrotaskKind};
use otter_gc::heap::RootSlotVisitor;
use otter_gc::raw::{RawGc, SlotVisitor};

/// Reserved [`otter_gc::Traceable::TYPE_TAG`] for [`PurePromiseBody`].
pub const PURE_PROMISE_BODY_TYPE_TAG: u8 = 0x19;

/// One of three terminal states. Once `Fulfilled` or `Rejected`,
/// the promise never transitions again.
#[derive(Debug, Clone, PartialEq)]
pub enum PromiseState {
    /// No settlement decided yet.
    Pending,
    /// Settled with a fulfillment value.
    Fulfilled(Value),
    /// Settled with a rejection reason.
    Rejected(Value),
}

impl PromiseState {
    /// `true` when this state is not [`Self::Pending`].
    #[must_use]
    pub fn is_settled(&self) -> bool {
        !matches!(self, Self::Pending)
    }
}

impl crate::pelt::PeltField for PromiseState {
    fn pelt_trace(&mut self, visitor: &mut SlotVisitor<'_>) {
        match self {
            Self::Fulfilled(value) | Self::Rejected(value) => value.trace_value_slot_mut(visitor),
            Self::Pending => {}
        }
    }
}

/// ECMA-262 §27.2.1.6 `PromiseReaction` record.
///
/// Field layout follows the spec record one-for-one:
///
/// | Spec field | Rust field | Notes |
/// | --- | --- | --- |
/// | `[[Capability]]` | [`Self::capability`] | Downstream capability the reaction settles. `undefined` in the spec maps to a [`PromiseCapability`] whose `promise` slot is [`Value::undefined`] — Otter never installs an actual record with no capability today. |
/// | `[[Type]]` | [`Self::kind`] | `Fulfill` / `Reject` per [`ReactionKind`]. |
/// | `[[Handler]]` | [`Self::handler`] | JS callable (`Call(Some)`), spec identity / re-throw (`Call(None)`), or async-resume payload. |
///
/// Otter adds [`Self::context`] so an execution context can travel with the
/// reaction into the microtask queue; the spec leaves that implicit in
/// the surrounding agent. The async-resume handler variant carries
/// additional state that the spec models through `AsyncFunctionStart` /
/// `AsyncGeneratorStart` internals.
#[derive(Debug, Clone)]
pub struct PromiseReaction {
    /// `[[Capability]]` — downstream capability this reaction settles into.
    pub capability: PromiseCapability,
    /// `[[Handler]]` — work to perform when this reaction runs.
    pub handler: PromiseReactionHandler,
    /// `[[Type]]` — which side of `then` this reaction handles.
    pub kind: ReactionKind,
    /// Otter-specific: execution context that registered this reaction.
    /// Mirrors the agent's running execution context at registration
    /// time so host-driven settlement (e.g. cross-thread promise
    /// resolution) can resume on the right module.
    pub context: Option<ExecutionContext>,
    /// Realm selected from this handler by GetFunctionRealm at admission.
    pub realm_id: u32,
    /// Otter-specific: async context current when this reaction was
    /// registered. The job restores it, so a store entered before `then` is
    /// still current inside the handler.
    pub async_context: Value,
}

impl crate::pelt::PeltField for PromiseReaction {
    fn pelt_trace(&mut self, visitor: &mut SlotVisitor<'_>) {
        self.capability.promise.trace_value_slot_mut(visitor);
        self.capability.resolve.trace_value_slot_mut(visitor);
        self.capability.reject.trace_value_slot_mut(visitor);
        self.handler.trace_value_slots_mut(visitor);
        self.async_context.trace_value_slot_mut(visitor);
    }
}

impl otter_gc::GcStore for PromiseReaction {
    fn visit_gc_edges(&self, visitor: &mut dyn FnMut(otter_gc::GcEdge)) {
        self.capability.visit_gc_edges(visitor);
        self.handler.visit_gc_edges(visitor);
        self.async_context.visit_gc_edges(visitor);
    }
}

/// Payload stored in a promise reaction.
#[derive(Debug, Clone)]
pub enum PromiseReactionHandler {
    /// JS callback for this kind. `None` means identity (fulfill)
    /// or rethrow (reject), per spec.
    Call(Option<Value>),
    /// Resume a parked async function frame when the awaited promise
    /// settles.
    AsyncResume {
        /// GC-managed parked frame shared by the fulfill/reject
        /// reaction pair.
        parked: crate::generator::ParkedFrame,
        /// Register inside the parked frame that receives the
        /// settlement value.
        await_dst: u16,
        /// `true` for the fulfilment reaction.
        fulfilled: bool,
    },
    /// Resume a parked async-generator frame.
    AsyncGenResume {
        /// GC-managed parked frame shared by the fulfill/reject pair.
        parked: crate::generator::ParkedFrame,
        /// Register inside the parked frame that receives the
        /// settlement value.
        await_dst: u16,
        /// Owning generator.
        owner: crate::generator::JsGenerator,
        /// `true` for the fulfilment reaction.
        fulfilled: bool,
    },
}

impl PromiseReactionHandler {
    fn trace_value_slots_mut(&mut self, visitor: &mut SlotVisitor<'_>) {
        match self {
            Self::Call(Some(handler)) => handler.trace_value_slot_mut(visitor),
            Self::Call(None) => {}
            Self::AsyncResume { parked, .. } => {
                let p = parked as *mut crate::generator::ParkedFrame as *mut RawGc;
                visitor(p);
            }
            Self::AsyncGenResume { parked, owner, .. } => {
                let p = parked as *mut crate::generator::ParkedFrame as *mut RawGc;
                visitor(p);
                owner.trace_value_slots_mut(visitor);
            }
        }
    }
}

impl otter_gc::GcStore for PromiseReactionHandler {
    fn visit_gc_edges(&self, visitor: &mut dyn FnMut(otter_gc::GcEdge)) {
        match self {
            Self::Call(Some(handler)) => {
                handler.visit_gc_edges(visitor);
            }
            Self::Call(None) => {}
            Self::AsyncResume { parked, .. } => {
                if let Some(edge) = otter_gc::GcEdge::from_gc(*parked) {
                    visitor(edge);
                }
            }
            Self::AsyncGenResume { parked, owner, .. } => {
                if let Some(edge) = otter_gc::GcEdge::from_gc(*parked) {
                    visitor(edge);
                }
                if let Some(edge) = otter_gc::GcEdge::from_raw(owner.raw()) {
                    visitor(edge);
                }
            }
        }
    }
}

/// Whether a reaction handles fulfillment or rejection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReactionKind {
    /// Wired through `on_fulfilled` of a `then`.
    Fulfill,
    /// Wired through `on_rejected` of a `then` / `catch`.
    Reject,
}

/// ECMA-262 §27.2.1.1 `PromiseCapability` record.
///
/// Field layout follows the spec record one-for-one:
///
/// | Spec field | Rust field |
/// | --- | --- |
/// | `[[Promise]]` | [`Self::promise`] |
/// | `[[Resolve]]` | [`Self::resolve`] |
/// | `[[Reject]]` | [`Self::reject`] |
///
/// Built by `NewPromiseCapability(C)` (§27.2.1.5); see
/// [`crate::promise_dispatch::PromiseBuilder`] for the root-aware
/// constructors that pair the promise with its `{resolve, reject}`
/// closures.
///
/// Otter adds [`Self::context`] so the capability remembers which
/// execution context owned it at creation time — needed when
/// settlement work runs in a later mutator turn (e.g. host-driven
/// cross-thread resolution).
///
/// `NewPromiseCapability(%Promise%)` never exposes its resolving functions,
/// so the engine's own capabilities over a native promise are *bare*
/// ([`Self::bare`]): `resolve` and `reject` stay `undefined` and settlement
/// runs the promise resolve/reject operations directly. An `await` reaction
/// settles no capability at all ([`Self::none`]). A capability built by
/// NewPromiseCapability always holds callables, so neither form is
/// ambiguous.
#[derive(Debug, Clone)]
pub struct PromiseCapability {
    /// `[[Promise]]` — the promise this capability settles.
    pub promise: Value,
    /// `[[Resolve]]` — native function: `resolve(v)` settles `promise` as fulfilled.
    pub resolve: Value,
    /// `[[Reject]]` — native function: `reject(reason)` settles `promise` as rejected.
    pub reject: Value,
    /// Otter-specific: VM context captured when the capability was created.
    pub context: Option<ExecutionContext>,
}

impl PromiseCapability {
    /// A capability over the native `promise` with no resolving functions.
    #[must_use]
    pub fn bare(promise: JsPromiseHandle, context: Option<ExecutionContext>) -> Self {
        Self {
            promise: Value::promise(promise),
            resolve: Value::undefined(),
            reject: Value::undefined(),
            context,
        }
    }

    /// The `undefined` capability of an `await` reaction.
    #[must_use]
    pub fn none() -> Self {
        Self {
            promise: Value::undefined(),
            resolve: Value::undefined(),
            reject: Value::undefined(),
            context: None,
        }
    }
}

impl otter_gc::GcStore for PromiseCapability {
    fn visit_gc_edges(&self, visitor: &mut dyn FnMut(otter_gc::GcEdge)) {
        self.promise.visit_gc_edges(visitor);
        self.resolve.visit_gc_edges(visitor);
        self.reject.visit_gc_edges(visitor);
    }
}

/// Output of [`JsPromise::fulfill`] / [`JsPromise::reject`].
#[derive(Debug, Default)]
pub struct PromiseSettleJobs {
    /// Microtasks to enqueue, in FIFO order.
    pub jobs: Vec<Microtask>,
    /// Set by [`JsPromise::reject`] when this call transitioned a still-pending
    /// promise to rejected while no reaction had yet been attached
    /// (`[[PromiseIsHandled]]` was `false`). The HTML
    /// HostPromiseRejectionTracker "reject" operation: the interpreter records
    /// the handle so the post-drain checkpoint can fire `unhandledrejection` if
    /// it is still unhandled. `None` for fulfillments and already-settled or
    /// already-handled rejections.
    pub unhandled_rejection: Option<JsPromiseHandle>,
}

/// Output of [`JsPromise::perform_then`].
#[derive(Debug, Default)]
pub struct PromiseThenOutcome {
    /// Set when the promise was already settled and the reaction runs
    /// in the next microtask cycle.
    pub immediate_job: Option<Microtask>,
}

#[derive(Debug, Default)]
struct ThenOutcomeInternal {
    immediate_reaction: Option<(PromiseReaction, Value)>,
    stored: smallvec::SmallVec<[PromiseReaction; 2]>,
}

/// Spec-faithful contract every promise impl must satisfy.
pub trait JsPromise: std::fmt::Debug {
    /// Snapshot the current state.
    fn state(&self, heap: &otter_gc::GcHeap) -> PromiseState;

    /// Mark fulfilled. No-op if already settled.
    fn fulfill(&self, heap: &mut otter_gc::GcHeap, value: Value) -> PromiseSettleJobs;

    /// Mark rejected. No-op if already settled.
    fn reject(&self, heap: &mut otter_gc::GcHeap, reason: Value) -> PromiseSettleJobs;

    /// `PerformPromiseThen` with explicit context ownership for the
    /// queued reaction job.
    fn perform_then_with_context(
        &self,
        heap: &mut otter_gc::GcHeap,
        on_fulfilled: Option<Value>,
        on_rejected: Option<Value>,
        capability: PromiseCapability,
        context: Option<ExecutionContext>,
        async_context: Value,
        fulfill_realm_id: u32,
        reject_realm_id: u32,
    ) -> PromiseThenOutcome;

    /// `true` once any reaction has been attached.
    fn is_handled(&self, heap: &otter_gc::GcHeap) -> bool;

    /// Identity comparison for `===`.
    fn ptr_eq(&self, other: &dyn JsPromise) -> bool;

    /// Downcast helper.
    fn as_any(&self) -> &dyn std::any::Any;
}

/// Concrete spec-faithful promise handle.
#[derive(Debug, Clone, Copy)]
pub struct PurePromise {
    inner: otter_gc::Gc<PurePromiseBody>,
}

impl PurePromise {
    /// Borrow paired subscriptions on a pending native result. The reader
    /// must check the capability and handler of each pair before export.
    pub(crate) fn with_checkpoint_reactions<R>(
        self,
        heap: &otter_gc::GcHeap,
        read: impl FnOnce(&[PromiseReaction], &[PromiseReaction]) -> R,
    ) -> Option<R> {
        heap.read_payload(self.inner, |body| {
            if !matches!(body.state, PromiseState::Pending)
                || body.is_handled == body.fulfill_reactions.is_empty()
                || body.fulfill_reactions.len() != body.reject_reactions.len()
                || body.expando.is_some()
                || body.prototype_override.is_some()
            {
                return None;
            }
            Some(read(&body.fulfill_reactions, &body.reject_reactions))
        })
    }

    /// Debug: raw handle bits for identity tracing.
    #[doc(hidden)]
    #[must_use]
    pub fn raw_handle_debug(&self) -> String {
        format!("{:?}", self.inner)
    }
}

/// GC-allocated pure promise body.
#[derive(Debug, otter_macros::Pelt)]
#[pelt(tag = PURE_PROMISE_BODY_TYPE_TAG, value_cell)]
#[repr(C)]
pub struct PurePromiseBody {
    /// Map word: this value cell's type, at body offset 0.
    pub(crate) map: otter_gc::cell_map::TypeMap<PURE_PROMISE_BODY_TYPE_TAG>,
    state: PromiseState,
    fulfill_reactions: Vec<PromiseReaction>,
    reject_reactions: Vec<PromiseReaction>,
    #[pelt(skip)]
    is_handled: bool,
    /// Lazy expando bag for non-spec own properties such as
    /// user-installed `then` / `constructor` overrides per the
    /// Promise resolution-callback observation tests.
    expando: Option<crate::object::JsObject>,
    /// Per-instance `[[Prototype]]` override for Promise subclass
    /// construction.
    prototype_override: Option<Value>,
}

impl PurePromiseBody {
    pub(crate) fn visit_function_ids(&self, visitor: &mut dyn FnMut(u32)) {
        match &self.state {
            PromiseState::Fulfilled(value) | PromiseState::Rejected(value) => {
                crate::code_liveness::visit_value(value, visitor);
            }
            PromiseState::Pending => {}
        }
        for reaction in self.fulfill_reactions.iter().chain(&self.reject_reactions) {
            for value in [
                &reaction.capability.promise,
                &reaction.capability.resolve,
                &reaction.capability.reject,
                &reaction.async_context,
            ] {
                crate::code_liveness::visit_value(value, visitor);
            }
            if let PromiseReactionHandler::Call(Some(value)) = &reaction.handler {
                crate::code_liveness::visit_value(value, visitor);
            }
        }
        if let Some(value) = &self.prototype_override {
            crate::code_liveness::visit_value(value, visitor);
        }
    }
}

impl PurePromise {
    /// Construct a fresh pending promise.
    pub fn pending(heap: &mut otter_gc::GcHeap) -> Result<Self, otter_gc::OutOfMemory> {
        Ok(Self {
            inner: heap.alloc_old(PurePromiseBody {
                map: otter_gc::cell_map::TypeMap::NEW,
                state: PromiseState::Pending,
                fulfill_reactions: Vec::new(),
                reject_reactions: Vec::new(),
                is_handled: false,
                expando: None,
                prototype_override: None,
            })?,
        })
    }

    /// Construct a fresh pending promise while exposing caller-owned roots.
    pub(crate) fn pending_with_roots(
        heap: &mut otter_gc::GcHeap,
        external_visit: &mut RootSlotVisitor<'_>,
    ) -> Result<Self, otter_gc::OutOfMemory> {
        Ok(Self {
            inner: heap.alloc_old_with_roots(
                PurePromiseBody {
                    map: otter_gc::cell_map::TypeMap::NEW,
                    state: PromiseState::Pending,
                    fulfill_reactions: Vec::new(),
                    reject_reactions: Vec::new(),
                    is_handled: false,
                    expando: None,
                    prototype_override: None,
                },
                external_visit,
            )?,
        })
    }

    /// Construct a pre-fulfilled promise.
    pub fn fulfilled(
        heap: &mut otter_gc::GcHeap,
        value: Value,
    ) -> Result<Self, otter_gc::OutOfMemory> {
        Ok(Self {
            inner: heap.alloc_old(PurePromiseBody {
                map: otter_gc::cell_map::TypeMap::NEW,
                state: PromiseState::Fulfilled(value),
                fulfill_reactions: Vec::new(),
                reject_reactions: Vec::new(),
                is_handled: false,
                expando: None,
                prototype_override: None,
            })?,
        })
    }

    /// Construct a pre-fulfilled promise while exposing caller-owned roots.
    pub(crate) fn fulfilled_with_roots(
        heap: &mut otter_gc::GcHeap,
        value: Value,
        external_visit: &mut RootSlotVisitor<'_>,
    ) -> Result<Self, otter_gc::OutOfMemory> {
        Ok(Self {
            inner: heap.alloc_old_with_roots(
                PurePromiseBody {
                    map: otter_gc::cell_map::TypeMap::NEW,
                    state: PromiseState::Fulfilled(value),
                    fulfill_reactions: Vec::new(),
                    reject_reactions: Vec::new(),
                    is_handled: false,
                    expando: None,
                    prototype_override: None,
                },
                external_visit,
            )?,
        })
    }

    /// Construct a pre-rejected promise.
    pub fn rejected(
        heap: &mut otter_gc::GcHeap,
        reason: Value,
    ) -> Result<Self, otter_gc::OutOfMemory> {
        Ok(Self {
            inner: heap.alloc_old(PurePromiseBody {
                map: otter_gc::cell_map::TypeMap::NEW,
                state: PromiseState::Rejected(reason),
                fulfill_reactions: Vec::new(),
                reject_reactions: Vec::new(),
                is_handled: false,
                expando: None,
                prototype_override: None,
            })?,
        })
    }

    /// Construct a pre-rejected promise while exposing caller-owned roots.
    pub(crate) fn rejected_with_roots(
        heap: &mut otter_gc::GcHeap,
        reason: Value,
        external_visit: &mut RootSlotVisitor<'_>,
    ) -> Result<Self, otter_gc::OutOfMemory> {
        Ok(Self {
            inner: heap.alloc_old_with_roots(
                PurePromiseBody {
                    map: otter_gc::cell_map::TypeMap::NEW,
                    state: PromiseState::Rejected(reason),
                    fulfill_reactions: Vec::new(),
                    reject_reactions: Vec::new(),
                    is_handled: false,
                    expando: None,
                    prototype_override: None,
                },
                external_visit,
            )?,
        })
    }

    /// Raw handle used by root tracing.
    #[must_use]
    pub(crate) fn raw(&self) -> RawGc {
        self.inner.raw()
    }

    /// Reinterpret a body handle as the public [`PurePromise`]
    /// wrapper. Used by [`crate::value::Value::as_promise`] after a
    /// `GcHeader::type_tag` check has confirmed the body is a
    /// [`PurePromiseBody`].
    #[inline]
    #[must_use]
    pub fn from_gc(inner: otter_gc::Gc<PurePromiseBody>) -> Self {
        Self { inner }
    }

    /// Stable identity token.
    #[must_use]
    pub fn identity_addr(&self) -> *const () {
        self.inner.as_header_ptr() as *const ()
    }

    /// Read the lazy expando bag, if one was created.
    #[must_use]
    pub fn expando(&self, heap: &otter_gc::GcHeap) -> Option<crate::object::JsObject> {
        heap.read_payload(self.inner, |body| body.expando)
    }

    /// Install (or replace) the lazy expando bag.
    pub fn set_expando(&self, heap: &mut otter_gc::GcHeap, expando: crate::object::JsObject) {
        let barrier = Value::object(expando);
        heap.with_payload(self.inner, |body| {
            body.expando = Some(expando);
        });
        heap.record_write(self.inner, &barrier);
    }

    #[must_use]
    pub(crate) fn prototype_override(&self, heap: &otter_gc::GcHeap) -> Option<Value> {
        heap.read_payload(self.inner, |body| body.prototype_override)
    }

    pub(crate) fn set_prototype_override(&self, heap: &mut otter_gc::GcHeap, proto: Option<Value>) {
        let barrier_value = proto;
        heap.with_payload(self.inner, |body| {
            body.prototype_override = proto;
        });
        if let Some(value) = &barrier_value {
            heap.record_write(self.inner, value);
        }
    }

    #[cfg(test)]
    pub(crate) fn debug_fulfill_reactions(&self, heap: &otter_gc::GcHeap) -> Vec<PromiseReaction> {
        heap.read_payload(self.inner, |body| body.fulfill_reactions.clone())
    }

    /// Attach explicit parked-frame reactions for `await`.
    pub fn perform_async_resume_then(
        &self,
        heap: &mut otter_gc::GcHeap,
        parked: crate::generator::ParkedFrame,
        await_dst: u16,
        capability: PromiseCapability,
        owner: Option<crate::generator::JsGenerator>,
        context: Option<ExecutionContext>,
        async_context: Value,
        realm_id: u32,
    ) -> PromiseThenOutcome {
        let outcome = self.perform_then_internal(
            heap,
            capability,
            context,
            async_context,
            realm_id,
            realm_id,
            |kind| {
                let fulfilled = kind == ReactionKind::Fulfill;
                match owner {
                    Some(owner) => PromiseReactionHandler::AsyncGenResume {
                        parked,
                        await_dst,
                        owner,
                        fulfilled,
                    },
                    None => PromiseReactionHandler::AsyncResume {
                        parked,
                        await_dst,
                        fulfilled,
                    },
                }
            },
        );
        self.finish_then_outcome(heap, outcome)
    }

    fn perform_then_internal(
        &self,
        heap: &mut otter_gc::GcHeap,
        capability: PromiseCapability,
        context: Option<ExecutionContext>,
        async_context: Value,
        fulfill_realm_id: u32,
        reject_realm_id: u32,
        mut handler_for: impl FnMut(ReactionKind) -> PromiseReactionHandler,
    ) -> ThenOutcomeInternal {
        let reaction_context = context;
        heap.with_payload(self.inner, |body| {
            body.is_handled = true;
            match body.state.clone() {
                PromiseState::Pending => {
                    let fulfill = PromiseReaction {
                        capability: capability.clone(),
                        handler: handler_for(ReactionKind::Fulfill),
                        kind: ReactionKind::Fulfill,
                        realm_id: fulfill_realm_id,
                        context: reaction_context.clone(),
                        async_context,
                    };
                    let reject = PromiseReaction {
                        capability,
                        handler: handler_for(ReactionKind::Reject),
                        kind: ReactionKind::Reject,
                        realm_id: reject_realm_id,
                        context: reaction_context,
                        async_context,
                    };
                    body.fulfill_reactions.push(fulfill.clone());
                    body.reject_reactions.push(reject.clone());
                    ThenOutcomeInternal {
                        immediate_reaction: None,
                        stored: smallvec::smallvec![fulfill, reject],
                    }
                }
                PromiseState::Fulfilled(value) => {
                    let reaction = PromiseReaction {
                        capability,
                        handler: handler_for(ReactionKind::Fulfill),
                        kind: ReactionKind::Fulfill,
                        realm_id: fulfill_realm_id,
                        context: reaction_context,
                        async_context,
                    };
                    ThenOutcomeInternal {
                        immediate_reaction: Some((reaction, value)),
                        stored: smallvec::SmallVec::new(),
                    }
                }
                PromiseState::Rejected(reason) => {
                    let reaction = PromiseReaction {
                        capability,
                        handler: handler_for(ReactionKind::Reject),
                        kind: ReactionKind::Reject,
                        realm_id: reject_realm_id,
                        context: reaction_context,
                        async_context,
                    };
                    ThenOutcomeInternal {
                        immediate_reaction: Some((reaction, reason)),
                        stored: smallvec::SmallVec::new(),
                    }
                }
            }
        })
    }

    fn finish_then_outcome(
        &self,
        heap: &mut otter_gc::GcHeap,
        outcome: ThenOutcomeInternal,
    ) -> PromiseThenOutcome {
        for reaction in &outcome.stored {
            record_reaction_barriers(self.inner, heap, reaction);
        }
        PromiseThenOutcome {
            immediate_job: outcome
                .immediate_reaction
                .and_then(|(reaction, value)| new_promise_reaction_job(heap, reaction, value)),
        }
    }
}

impl JsPromise for PurePromise {
    fn state(&self, heap: &otter_gc::GcHeap) -> PromiseState {
        heap.read_payload(self.inner, |body| body.state.clone())
    }

    fn fulfill(&self, heap: &mut otter_gc::GcHeap, value: Value) -> PromiseSettleJobs {
        let barrier_value = value;
        let reactions: Vec<PromiseReaction> = heap.with_payload(self.inner, |body| {
            if body.state.is_settled() {
                return Vec::new();
            }
            body.state = PromiseState::Fulfilled(value);
            let taken = std::mem::take(&mut body.fulfill_reactions);
            body.reject_reactions.clear();
            taken
        });
        heap.record_write(self.inner, &barrier_value);
        PromiseSettleJobs {
            jobs: reactions
                .into_iter()
                .filter_map(|r| new_promise_reaction_job(heap, r, value))
                .collect(),
            unhandled_rejection: None,
        }
    }

    fn reject(&self, heap: &mut otter_gc::GcHeap, reason: Value) -> PromiseSettleJobs {
        let barrier_reason = reason;
        let mut newly_unhandled = false;
        let reactions: Vec<PromiseReaction> = heap.with_payload(self.inner, |body| {
            if body.state.is_settled() {
                return Vec::new();
            }
            body.state = PromiseState::Rejected(reason);
            // HostPromiseRejectionTracker(promise, "reject") fires only when no
            // reaction has yet observed the promise. A `.then`/`.catch`/`await`
            // attached while pending already set `is_handled`, suppressing the
            // unhandled-rejection notification.
            newly_unhandled = !body.is_handled;
            let taken = std::mem::take(&mut body.reject_reactions);
            body.fulfill_reactions.clear();
            taken
        });
        heap.record_write(self.inner, &barrier_reason);
        PromiseSettleJobs {
            jobs: reactions
                .into_iter()
                .filter_map(|r| new_promise_reaction_job(heap, r, reason))
                .collect(),
            unhandled_rejection: newly_unhandled.then(|| JsPromiseHandle::from_pure(*self)),
        }
    }

    fn perform_then_with_context(
        &self,
        heap: &mut otter_gc::GcHeap,
        on_fulfilled: Option<Value>,
        on_rejected: Option<Value>,
        capability: PromiseCapability,
        context: Option<ExecutionContext>,
        async_context: Value,
        fulfill_realm_id: u32,
        reject_realm_id: u32,
    ) -> PromiseThenOutcome {
        let outcome = self.perform_then_internal(
            heap,
            capability,
            context,
            async_context,
            fulfill_realm_id,
            reject_realm_id,
            |kind| match kind {
                ReactionKind::Fulfill => PromiseReactionHandler::Call(on_fulfilled),
                ReactionKind::Reject => PromiseReactionHandler::Call(on_rejected),
            },
        );
        self.finish_then_outcome(heap, outcome)
    }

    fn is_handled(&self, heap: &otter_gc::GcHeap) -> bool {
        heap.read_payload(self.inner, |body| body.is_handled)
    }

    fn ptr_eq(&self, other: &dyn JsPromise) -> bool {
        if let Some(other) = other.as_any().downcast_ref::<PurePromise>() {
            return self.inner == other.inner;
        }
        if let Some(other) = other.as_any().downcast_ref::<JsPromiseHandle>() {
            return other.as_pure().is_some_and(|p| p.inner == self.inner);
        }
        false
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// Concrete promise handle held by [`crate::Value::Promise`].
#[derive(Debug, Clone, Copy)]
pub struct JsPromiseHandle {
    inner: PromiseRepr,
}

#[derive(Debug, Clone, Copy)]
enum PromiseRepr {
    /// Pure-JS spec-faithful promise.
    Pure(PurePromise),
}

impl JsPromiseHandle {
    /// Wrap a [`PurePromise`] as the value-level handle.
    #[must_use]
    pub fn from_pure(p: PurePromise) -> Self {
        Self {
            inner: PromiseRepr::Pure(p),
        }
    }

    /// PerformPromiseThen's settled-promise step for a reaction about to be
    /// queued directly: mark the promise handled and return its result with
    /// `true` for fulfillment, or `None` while it is pending.
    pub(crate) fn handle_settled(&self, heap: &mut otter_gc::GcHeap) -> Option<(Value, bool)> {
        let PromiseRepr::Pure(promise) = self.inner;
        heap.with_payload(promise.inner, |body| match body.state {
            PromiseState::Pending => None,
            PromiseState::Fulfilled(value) => {
                body.is_handled = true;
                Some((value, true))
            }
            PromiseState::Rejected(reason) => {
                body.is_handled = true;
                Some((reason, false))
            }
        })
    }

    /// Read the lazy expando bag — only populated by user
    /// installations such as `promise.then = fn`.
    #[must_use]
    pub fn expando(&self, heap: &otter_gc::GcHeap) -> Option<crate::object::JsObject> {
        match &self.inner {
            PromiseRepr::Pure(p) => p.expando(heap),
        }
    }

    /// Install / replace the lazy expando bag.
    pub fn set_expando(&self, heap: &mut otter_gc::GcHeap, expando: crate::object::JsObject) {
        match &self.inner {
            PromiseRepr::Pure(p) => p.set_expando(heap, expando),
        }
    }

    #[must_use]
    pub(crate) fn prototype_override(&self, heap: &otter_gc::GcHeap) -> Option<Value> {
        match &self.inner {
            PromiseRepr::Pure(p) => p.prototype_override(heap),
        }
    }

    pub(crate) fn set_prototype_override(&self, heap: &mut otter_gc::GcHeap, proto: Option<Value>) {
        match &self.inner {
            PromiseRepr::Pure(p) => p.set_prototype_override(heap, proto),
        }
    }

    /// Convenience: pending pure promise.
    pub fn pending(heap: &mut otter_gc::GcHeap) -> Result<Self, otter_gc::OutOfMemory> {
        Ok(Self::from_pure(PurePromise::pending(heap)?))
    }

    /// Convenience: pending pure promise with caller-owned roots.
    pub(crate) fn pending_with_roots(
        heap: &mut otter_gc::GcHeap,
        external_visit: &mut RootSlotVisitor<'_>,
    ) -> Result<Self, otter_gc::OutOfMemory> {
        Ok(Self::from_pure(PurePromise::pending_with_roots(
            heap,
            external_visit,
        )?))
    }

    /// Convenience: pre-fulfilled pure promise.
    pub fn fulfilled(
        heap: &mut otter_gc::GcHeap,
        value: Value,
    ) -> Result<Self, otter_gc::OutOfMemory> {
        Ok(Self::from_pure(PurePromise::fulfilled(heap, value)?))
    }

    /// Convenience: pre-fulfilled pure promise with caller-owned roots.
    pub(crate) fn fulfilled_with_roots(
        heap: &mut otter_gc::GcHeap,
        value: Value,
        external_visit: &mut RootSlotVisitor<'_>,
    ) -> Result<Self, otter_gc::OutOfMemory> {
        Ok(Self::from_pure(PurePromise::fulfilled_with_roots(
            heap,
            value,
            external_visit,
        )?))
    }

    /// Convenience: pre-rejected pure promise.
    pub fn rejected(
        heap: &mut otter_gc::GcHeap,
        reason: Value,
    ) -> Result<Self, otter_gc::OutOfMemory> {
        Ok(Self::from_pure(PurePromise::rejected(heap, reason)?))
    }

    /// Convenience: pre-rejected pure promise with caller-owned roots.
    pub(crate) fn rejected_with_roots(
        heap: &mut otter_gc::GcHeap,
        reason: Value,
        external_visit: &mut RootSlotVisitor<'_>,
    ) -> Result<Self, otter_gc::OutOfMemory> {
        Ok(Self::from_pure(PurePromise::rejected_with_roots(
            heap,
            reason,
            external_visit,
        )?))
    }

    /// Borrow the underlying pure promise.
    #[must_use]
    pub fn as_pure(&self) -> Option<PurePromise> {
        match self.inner {
            PromiseRepr::Pure(p) => Some(p),
        }
    }

    /// Raw handle used by root tracing.
    #[must_use]
    pub(crate) fn raw(&self) -> RawGc {
        match self.inner {
            PromiseRepr::Pure(p) => p.raw(),
        }
    }

    /// Stable identity token.
    #[must_use]
    pub fn identity_addr(&self) -> *const () {
        match self.inner {
            PromiseRepr::Pure(p) => p.identity_addr(),
        }
    }

    #[cfg(test)]
    pub(crate) fn debug_fulfill_reactions(&self, heap: &otter_gc::GcHeap) -> Vec<PromiseReaction> {
        match self.inner {
            PromiseRepr::Pure(p) => p.debug_fulfill_reactions(heap),
        }
    }

    /// Trace this handle as a root slot.
    pub(crate) fn trace_value_slots(&self, visitor: &mut SlotVisitor<'_>) {
        match &self.inner {
            PromiseRepr::Pure(promise) => {
                let p = &promise.inner as *const otter_gc::Gc<PurePromiseBody> as *mut RawGc;
                visitor(p);
            }
        }
    }

    /// Attach parked-frame reactions for `await` with explicit
    /// context ownership.
    pub fn perform_async_resume_then(
        &self,
        heap: &mut otter_gc::GcHeap,
        parked: crate::generator::ParkedFrame,
        await_dst: u16,
        capability: PromiseCapability,
        owner: Option<crate::generator::JsGenerator>,
        context: Option<ExecutionContext>,
        async_context: Value,
        realm_id: u32,
    ) -> PromiseThenOutcome {
        match self.inner {
            PromiseRepr::Pure(p) => p.perform_async_resume_then(
                heap,
                parked,
                await_dst,
                capability,
                owner,
                context,
                async_context,
                realm_id,
            ),
        }
    }
}

impl JsPromise for JsPromiseHandle {
    fn state(&self, heap: &otter_gc::GcHeap) -> PromiseState {
        match self.inner {
            PromiseRepr::Pure(p) => p.state(heap),
        }
    }

    fn fulfill(&self, heap: &mut otter_gc::GcHeap, value: Value) -> PromiseSettleJobs {
        match self.inner {
            PromiseRepr::Pure(p) => p.fulfill(heap, value),
        }
    }

    fn reject(&self, heap: &mut otter_gc::GcHeap, reason: Value) -> PromiseSettleJobs {
        match self.inner {
            PromiseRepr::Pure(p) => p.reject(heap, reason),
        }
    }

    fn perform_then_with_context(
        &self,
        heap: &mut otter_gc::GcHeap,
        on_fulfilled: Option<Value>,
        on_rejected: Option<Value>,
        capability: PromiseCapability,
        context: Option<ExecutionContext>,
        async_context: Value,
        fulfill_realm_id: u32,
        reject_realm_id: u32,
    ) -> PromiseThenOutcome {
        match self.inner {
            PromiseRepr::Pure(p) => p.perform_then_with_context(
                heap,
                on_fulfilled,
                on_rejected,
                capability,
                context,
                async_context,
                fulfill_realm_id,
                reject_realm_id,
            ),
        }
    }

    fn is_handled(&self, heap: &otter_gc::GcHeap) -> bool {
        match self.inner {
            PromiseRepr::Pure(p) => p.is_handled(heap),
        }
    }

    fn ptr_eq(&self, other: &dyn JsPromise) -> bool {
        if let Some(other) = other.as_any().downcast_ref::<JsPromiseHandle>() {
            return self.raw() == other.raw();
        }
        match self.inner {
            PromiseRepr::Pure(p) => p.ptr_eq(other),
        }
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// ECMA-262 §27.2.2.1 `NewPromiseReactionJob(reaction, argument)`.
///
/// Turns a queued [`PromiseReaction`] record into a [`Microtask`] the
/// drain can run. Spec returns a `{ [[Job]], [[Realm]] }` record;
/// Otter stores `[[Realm]]` separately from the admitted source context
/// and returns the job directly.
///
/// The async-resume reaction variants are Otter extensions that
/// settle a parked frame instead of invoking a JS callable. They
/// follow the same enqueue-to-microtask contract so the host
/// observes them in FIFO order alongside ordinary reactions.
///
/// Returns `None` when the reaction's parked frame has already been
/// consumed (e.g. a duplicate settlement raced the drain); the
/// caller skips the empty job.
#[must_use]
pub fn new_promise_reaction_job(
    heap: &mut otter_gc::GcHeap,
    reaction: PromiseReaction,
    value: Value,
) -> Option<Microtask> {
    use crate::microtask::MicrotaskCapability;
    use smallvec::smallvec;

    let async_context = reaction.async_context;
    match reaction.handler {
        PromiseReactionHandler::Call(handler) => {
            let capability = reaction.capability;
            let target = (!capability.promise.is_undefined()).then_some(MicrotaskCapability {
                promise: capability.promise,
                resolve: capability.resolve,
                reject: capability.reject,
            });
            let fulfilled = reaction.kind == ReactionKind::Fulfill;
            let (callee, result_capability, kind) = match handler {
                Some(h) => (h, target, MicrotaskKind::Call),
                // Identity / thrower: a bare capability settles its promise
                // directly; resolving functions are called with the value.
                None => match target {
                    Some(target) if target.is_bare() => (
                        Value::undefined(),
                        Some(target),
                        MicrotaskKind::PassThrough { fulfilled },
                    ),
                    _ if fulfilled => (capability.resolve, None, MicrotaskKind::Call),
                    _ => (capability.reject, None, MicrotaskKind::Call),
                },
            };
            Some(Microtask {
                callee,
                this_value: Value::undefined(),
                args: smallvec![value],
                context: reaction.context,
                realm_id: reaction.realm_id,
                result_capability,
                kind,
                async_context,
            })
        }
        PromiseReactionHandler::AsyncResume {
            parked,
            await_dst,
            fulfilled,
        } => {
            let (frame, cold) = crate::generator::take_parked_frame(parked, heap)?;
            Some(Microtask {
                callee: Value::undefined(),
                this_value: Value::undefined(),
                args: smallvec![value],
                context: reaction.context,
                realm_id: reaction.realm_id,
                result_capability: None,
                kind: MicrotaskKind::AsyncResume {
                    frame,
                    cold,
                    await_dst,
                    fulfilled,
                },
                async_context,
            })
        }
        PromiseReactionHandler::AsyncGenResume {
            parked,
            await_dst,
            owner,
            fulfilled,
        } => {
            let (frame, cold) = crate::generator::take_parked_frame(parked, heap)?;
            Some(Microtask {
                callee: Value::undefined(),
                this_value: Value::undefined(),
                args: smallvec![value],
                context: reaction.context,
                realm_id: reaction.realm_id,
                result_capability: None,
                async_context,
                kind: MicrotaskKind::AsyncGenResume {
                    frame,
                    cold,
                    await_dst,
                    fulfilled,
                    owner,
                },
            })
        }
    }
}

fn record_reaction_barriers(
    parent: otter_gc::Gc<PurePromiseBody>,
    heap: &mut otter_gc::GcHeap,
    reaction: &PromiseReaction,
) {
    heap.record_write(parent, reaction);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn n(v: i32) -> Value {
        Value::number_i32(v)
    }

    fn cap_for(heap: &mut otter_gc::GcHeap) -> PromiseCapability {
        let p = JsPromiseHandle::pending(heap).expect("cap promise");
        PromiseCapability {
            promise: Value::promise(p),
            resolve: Value::undefined(),
            reject: Value::undefined(),
            context: None,
        }
    }

    fn empty_context() -> ExecutionContext {
        ExecutionContext::from_module(
            crate::test_support::minimal_bytecode_module("promise-test"),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture")
    }

    #[test]
    fn pending_promise_starts_pending() {
        let mut heap = otter_gc::GcHeap::new().expect("heap");
        let p = PurePromise::pending(&mut heap).expect("promise");
        assert!(matches!(p.state(&heap), PromiseState::Pending));
        assert!(!p.is_handled(&heap));
    }

    #[test]
    fn fulfilled_promise_settles_and_rejects_no_op() {
        let mut heap = otter_gc::GcHeap::new().expect("heap");
        let p = PurePromise::pending(&mut heap).expect("promise");
        let jobs = p.fulfill(&mut heap, n(7));
        assert!(matches!(p.state(&heap), PromiseState::Fulfilled(_)));
        assert!(jobs.jobs.is_empty());
        let no_jobs = p.reject(&mut heap, n(99));
        assert!(no_jobs.jobs.is_empty());
        assert!(matches!(p.state(&heap), PromiseState::Fulfilled(_)));
    }

    #[test]
    fn rejected_promise_settles_and_fulfill_no_op() {
        let mut heap = otter_gc::GcHeap::new().expect("heap");
        let p = PurePromise::pending(&mut heap).expect("promise");
        p.reject(&mut heap, n(7));
        assert!(matches!(p.state(&heap), PromiseState::Rejected(_)));
        p.fulfill(&mut heap, n(99));
        assert!(matches!(p.state(&heap), PromiseState::Rejected(_)));
    }

    #[test]
    fn perform_then_on_pending_attaches_no_immediate_job() {
        let mut heap = otter_gc::GcHeap::new().expect("heap");
        let p = PurePromise::pending(&mut heap).expect("promise");
        let cap = cap_for(&mut heap);
        let outcome =
            p.perform_then_with_context(&mut heap, None, None, cap, None, Value::undefined(), 0, 0);
        assert!(outcome.immediate_job.is_none());
        assert!(p.is_handled(&heap));
    }

    #[test]
    fn perform_then_on_settled_returns_immediate_job() {
        let mut heap = otter_gc::GcHeap::new().expect("heap");
        let p = PurePromise::fulfilled(&mut heap, n(42)).expect("promise");
        let cap = cap_for(&mut heap);
        let outcome =
            p.perform_then_with_context(&mut heap, None, None, cap, None, Value::undefined(), 0, 0);
        assert!(outcome.immediate_job.is_some());
    }

    #[test]
    fn reaction_context_is_explicit_and_not_inferred_from_capability() {
        let mut heap = otter_gc::GcHeap::new().expect("heap");
        let p = PurePromise::fulfilled(&mut heap, n(42)).expect("promise");
        let mut cap = cap_for(&mut heap);
        cap.context = Some(empty_context());
        let outcome =
            p.perform_then_with_context(&mut heap, None, None, cap, None, Value::undefined(), 0, 0);
        let job = outcome.immediate_job.expect("reaction job");
        assert!(
            job.context.is_none(),
            "native-only reaction retains explicit None"
        );
        // The capability keeps its own context; a handler-less reaction on a
        // bare capability settles that capability's promise directly.
        assert!(
            matches!(job.kind, MicrotaskKind::PassThrough { fulfilled: true })
                && job.callee.is_undefined()
                && job
                    .result_capability
                    .as_ref()
                    .is_some_and(crate::microtask::MicrotaskCapability::is_bare),
            "handler-less reaction on a bare capability passes its value through"
        );
        let cap = cap_for(&mut heap);
        let outcome = p.perform_then_with_context(
            &mut heap,
            None,
            None,
            cap,
            Some(empty_context()),
            Value::undefined(),
            0,
            0,
        );
        assert!(
            outcome
                .immediate_job
                .expect("explicit reaction job")
                .context
                .is_some()
        );
    }

    #[test]
    fn fulfill_drains_pending_reactions_into_jobs() {
        let mut heap = otter_gc::GcHeap::new().expect("heap");
        let p = PurePromise::pending(&mut heap).expect("promise");
        let cap = cap_for(&mut heap);
        p.perform_then_with_context(&mut heap, None, None, cap, None, Value::undefined(), 0, 0);
        let cap = cap_for(&mut heap);
        p.perform_then_with_context(&mut heap, None, None, cap, None, Value::undefined(), 0, 0);
        let jobs = p.fulfill(&mut heap, n(11));
        assert_eq!(jobs.jobs.len(), 2);
    }

    /// FIFO order on a fulfill drain. ECMA-262 §27.2.1.4 step 5.b
    /// requires reactions to enqueue in registration order; this
    /// pins the invariant at the [`PurePromise`] level so a future
    /// reactions-storage change cannot silently reorder them.
    #[test]
    fn fulfill_jobs_preserve_reaction_registration_order() {
        let mut heap = otter_gc::GcHeap::new().expect("heap");
        let p = PurePromise::pending(&mut heap).expect("promise");
        let mut caps = Vec::new();
        for tag in 0..4 {
            let mut cap = cap_for(&mut heap);
            // Use the (otherwise undefined) resolve slot as a tag so
            // we can assert per-job identity after the drain.
            cap.resolve = n(tag);
            caps.push(cap.clone());
            p.perform_then_with_context(&mut heap, None, None, cap, None, Value::undefined(), 0, 0);
        }
        let jobs = p.fulfill(&mut heap, n(99));
        assert_eq!(jobs.jobs.len(), caps.len());
        // The fulfill-side reaction with handler `None` resolves the
        // downstream capability by invoking its `resolve` callable —
        // exactly the slot we tagged above. The microtask's
        // `callee` is that resolve value.
        let observed_tags: Vec<i32> = jobs
            .jobs
            .iter()
            .map(|job| {
                job.callee
                    .as_number()
                    .and_then(|n| n.as_smi())
                    .expect("tagged resolve")
            })
            .collect();
        assert_eq!(observed_tags, vec![0, 1, 2, 3]);
    }

    #[test]
    fn ptr_eq_uses_handle_identity() {
        let mut heap = otter_gc::GcHeap::new().expect("heap");
        let p = PurePromise::pending(&mut heap).expect("promise");
        let clone = p;
        assert!(p.ptr_eq(&clone as &dyn JsPromise));
        let other = PurePromise::pending(&mut heap).expect("promise");
        assert!(!p.ptr_eq(&other as &dyn JsPromise));
    }
}
