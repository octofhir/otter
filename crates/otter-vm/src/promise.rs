//! ECMA-262 promises, reactions and microtask creation.
//!
//! # Contents
//! - [`JsPromiseHandle`] directly references one GC-managed [`PromiseBody`].
//! - [`PromiseState`] — pending / fulfilled / rejected.
//! - [`PromiseReaction`] — queued reaction payloads, including
//!   explicit parked-frame resume payloads for async functions.
//! - [`PromiseCapability`] — the settlement triple shared with microtasks.
//!   The subscription owns its execution context.
//!
//! # Invariants
//!
//! - Settlement is one-shot: fulfilling or rejecting an already
//!   settled promise is a no-op.
//! - Each subscription enters one FIFO. Settlement selects its handler and
//!   realm once. A parked frame occupies a single traced slot until delivery.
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
impl crate::heap_read::RootData for ReactionKind {}

use crate::heap_read::CurrentMutation as _;
use crate::heap_read::CurrentPayload as _;
use crate::microtask::{Microtask, MicrotaskKind};
use otter_gc::BodyTracer;
use otter_gc::raw::RawGc;

/// Reserved [`otter_gc::SafeTraceable::TYPE_TAG`] for [`PromiseBody`].
pub const PROMISE_BODY_TYPE_TAG: u8 = 0x19;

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
    fn pelt_trace(&mut self, visitor: &mut BodyTracer<'_>) {
        match self {
            Self::Fulfilled(value) | Self::Rejected(value) => value.trace_body(visitor),
            Self::Pending => {}
        }
    }
}

/// One registration owns both outcomes. Only settlement chooses the
/// §27.2.1.6 reaction that becomes a job.
#[derive(Debug, Clone)]
pub(crate) struct PromiseReaction {
    pub(crate) handler: PromiseReactionHandler,
    context: Option<ExecutionContext>,
    pub(crate) async_context: Value,
}

#[derive(Debug, Clone)]
pub(crate) enum PromiseReactionHandler {
    Then {
        capability: PromiseCapability,
        on_fulfilled: Option<Value>,
        on_rejected: Option<Value>,
        fulfill_realm_id: u32,
        reject_realm_id: u32,
    },
    Await {
        parked: crate::generator::ParkedFrame,
        await_dst: u16,
        realm_id: u32,
    },
}

impl crate::pelt::PeltField for PromiseReaction {
    fn pelt_trace(&mut self, visitor: &mut BodyTracer<'_>) {
        match &mut self.handler {
            PromiseReactionHandler::Then {
                capability,
                on_fulfilled,
                on_rejected,
                ..
            } => {
                capability.promise.trace_body(visitor);
                capability.resolve.trace_body(visitor);
                capability.reject.trace_body(visitor);
                if let Some(value) = on_fulfilled {
                    value.trace_body(visitor);
                }
                if let Some(value) = on_rejected {
                    value.trace_body(visitor);
                }
            }
            PromiseReactionHandler::Await { parked, .. } => {
                visitor.handle(parked);
            }
        }
        self.async_context.trace_body(visitor);
    }
}

impl otter_gc::GcStore for PromiseReaction {
    fn visit_gc_edges(&self, visitor: &mut (impl FnMut(otter_gc::GcEdge) + ?Sized)) {
        match &self.handler {
            PromiseReactionHandler::Then {
                capability,
                on_fulfilled,
                on_rejected,
                ..
            } => {
                capability.visit_gc_edges(visitor);
                on_fulfilled.visit_gc_edges(visitor);
                on_rejected.visit_gc_edges(visitor);
            }
            PromiseReactionHandler::Await { parked, .. } => {
                parked.visit_gc_edges(visitor);
            }
        }
        self.async_context.visit_gc_edges(visitor);
    }
}

/// Whether a reaction handles fulfillment or rejection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReactionKind {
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
/// the VM’s `new_promise_capability` for construction of the resolving pair.
///
/// The engine can settle a native promise directly when resolving functions
/// never escape. Such a [`Self::bare`] capability stores undefined in both
/// callable slots. An await subscription owns a parked frame instead.
#[derive(Debug, Clone)]
pub struct PromiseCapability {
    /// `[[Promise]]` — the promise this capability settles.
    pub promise: Value,
    /// `[[Resolve]]` — native function: `resolve(v)` settles `promise` as fulfilled.
    pub resolve: Value,
    /// `[[Reject]]` — native function: `reject(reason)` settles `promise` as rejected.
    pub reject: Value,
}

impl PromiseCapability {
    /// Native settlement needs no callable when its functions never escape.
    #[must_use]
    pub fn is_bare(&self) -> bool {
        self.resolve.is_undefined()
    }

    /// A capability over the native `promise` with no resolving functions.
    #[must_use]
    pub fn bare(promise: JsPromiseHandle) -> Self {
        Self {
            promise: Value::promise(promise),
            resolve: Value::undefined(),
            reject: Value::undefined(),
        }
    }
}

impl otter_gc::GcStore for PromiseCapability {
    fn visit_gc_edges(&self, visitor: &mut (impl FnMut(otter_gc::GcEdge) + ?Sized)) {
        self.promise.visit_gc_edges(visitor);
        self.resolve.visit_gc_edges(visitor);
        self.reject.visit_gc_edges(visitor);
    }
}

/// Output of [`JsPromiseHandle::fulfill`] / [`JsPromiseHandle::reject`].
#[derive(Debug, Default)]
pub struct PromiseSettleJobs {
    /// Microtasks to enqueue, in FIFO order.
    pub jobs: Vec<Microtask>,
    /// Set by [`JsPromiseHandle::reject`] when this call transitioned a still-pending
    /// promise to rejected while no reaction had yet been attached
    /// (`[[PromiseIsHandled]]` was `false`). The HTML
    /// HostPromiseRejectionTracker "reject" operation: the interpreter records
    /// the handle so the post-drain checkpoint can fire `unhandledrejection` if
    /// it is still unhandled. `None` for fulfillments and already-settled or
    /// already-handled rejections.
    pub unhandled_rejection: Option<JsPromiseHandle>,
}

/// Concrete spec-faithful promise handle.
#[derive(Debug, Clone, Copy)]
pub struct JsPromiseHandle {
    inner: otter_gc::Gc<PromiseBody>,
}

impl JsPromiseHandle {
    /// Borrow pending subscriptions in registration order for snapshot export.
    pub(crate) fn with_checkpoint_reactions<R>(
        self,
        heap: &otter_gc::GcHeap,
        read: impl FnOnce(&[PromiseReaction]) -> R,
    ) -> Option<R> {
        heap.read_payload(self.inner, |body| {
            if !matches!(body.state, PromiseState::Pending)
                || body.is_handled == body.reactions.is_empty()
                || body.expando.is_some()
                || body.prototype_override.is_some()
            {
                return None;
            }
            Some(read(&body.reactions))
        })
    }

    /// Debug: raw handle bits for identity tracing.
    #[doc(hidden)]
    #[must_use]
    pub fn raw_handle_debug(&self) -> String {
        format!("{:?}", self.inner)
    }
}

/// GC-allocated promise body.
#[derive(Debug, otter_macros::Pelt)]
#[pelt(tag = PROMISE_BODY_TYPE_TAG, value_cell)]
#[repr(C)]
pub struct PromiseBody {
    /// Map word: this value cell's type, at body offset 0.
    pub(crate) map: otter_gc::cell_map::TypeMap<PROMISE_BODY_TYPE_TAG>,
    state: PromiseState,
    reactions: Vec<PromiseReaction>,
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

impl PromiseBody {
    fn new(state: PromiseState) -> Self {
        Self {
            map: otter_gc::cell_map::TypeMap::NEW,
            state,
            reactions: Vec::new(),
            is_handled: false,
            expando: None,
            prototype_override: None,
        }
    }

    pub(crate) fn visit_function_ids(&self, visitor: &mut dyn FnMut(u32)) {
        match &self.state {
            PromiseState::Fulfilled(value) | PromiseState::Rejected(value) => {
                crate::code_liveness::visit_value(value, visitor);
            }
            PromiseState::Pending => {}
        }
        for reaction in &self.reactions {
            crate::code_liveness::visit_value(&reaction.async_context, visitor);
            if let PromiseReactionHandler::Then {
                capability,
                on_fulfilled,
                on_rejected,
                ..
            } = &reaction.handler
            {
                for value in [&capability.promise, &capability.resolve, &capability.reject]
                    .into_iter()
                    .chain(on_fulfilled)
                    .chain(on_rejected)
                {
                    crate::code_liveness::visit_value(value, visitor);
                }
            }
        }
        if let Some(value) = &self.prototype_override {
            crate::code_liveness::visit_value(value, visitor);
        }
    }
}

impl JsPromiseHandle {
    /// The pending body traces its own state across collection before
    /// publication. Only the initial state differs between the three paths.
    fn allocate(
        heap: &mut otter_gc::GcHeap,
        state: PromiseState,
    ) -> Result<Self, otter_gc::OutOfMemory> {
        Ok(Self {
            inner: heap.alloc_old(PromiseBody::new(state))?,
        })
    }

    /// Construct a fresh pending promise.
    pub fn pending(heap: &mut otter_gc::GcHeap) -> Result<Self, otter_gc::OutOfMemory> {
        Self::allocate(heap, PromiseState::Pending)
    }

    /// Construct a pre-fulfilled promise.
    pub fn fulfilled(
        heap: &mut otter_gc::GcHeap,
        value: Value,
    ) -> Result<Self, otter_gc::OutOfMemory> {
        Self::allocate(heap, PromiseState::Fulfilled(value))
    }

    /// Construct a pre-rejected promise.
    pub fn rejected(
        heap: &mut otter_gc::GcHeap,
        reason: Value,
    ) -> Result<Self, otter_gc::OutOfMemory> {
        Self::allocate(heap, PromiseState::Rejected(reason))
    }

    /// Reinterpret a body handle as the public [`JsPromiseHandle`]
    /// wrapper. Used by [`crate::value::Value::as_promise`] after a
    /// `GcHeader::type_tag` check has confirmed the body is a
    /// [`PromiseBody`].
    #[inline]
    #[must_use]
    pub fn from_gc(inner: otter_gc::Gc<PromiseBody>) -> Self {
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
        heap.store_field(self.inner, Some(expando), |body| &mut body.expando);
    }

    #[must_use]
    pub(crate) fn prototype_override(&self, heap: &otter_gc::GcHeap) -> Option<Value> {
        heap.read_payload(self.inner, |body| body.prototype_override)
    }

    pub(crate) fn set_prototype_override(&self, heap: &mut otter_gc::GcHeap, proto: Option<Value>) {
        heap.store_field(self.inner, proto, |body| &mut body.prototype_override);
    }

    #[cfg(test)]
    pub(crate) fn debug_reactions(&self, heap: &otter_gc::GcHeap) -> Vec<PromiseReaction> {
        heap.read_payload(self.inner, |body| body.reactions.clone())
    }

    /// Attach explicit parked-frame reactions for `await`.
    pub(crate) fn perform_async_resume_then(
        &self,
        heap: &mut otter_gc::GcHeap,
        parked: crate::generator::ParkedFrame,
        await_dst: u16,
        context: Option<ExecutionContext>,
        async_context: Value,
        realm_id: u32,
    ) -> Option<Microtask> {
        self.subscribe(
            heap,
            PromiseReaction {
                handler: PromiseReactionHandler::Await {
                    parked,
                    await_dst,
                    realm_id,
                },
                context,
                async_context,
            },
        )
    }

    fn subscribe(
        &self,
        heap: &mut otter_gc::GcHeap,
        reaction: PromiseReaction,
    ) -> Option<Microtask> {
        let (kind, value) = match self.state(heap) {
            PromiseState::Pending => {
                heap.store_with(self.inner, reaction, (), |body, reaction, ()| {
                    body.reactions.push(reaction);
                    body.is_handled = true;
                });
                return None;
            }
            PromiseState::Fulfilled(value) => (ReactionKind::Fulfill, value),
            PromiseState::Rejected(value) => (ReactionKind::Reject, value),
        };
        heap.set_scalar(
            self.inner,
            otter_gc::gc_field!(PromiseBody, is_handled),
            true,
        );
        new_promise_reaction_job(heap, reaction, kind, value)
    }

    /// Take the queue once, before creating any jobs. A second
    /// settlement publishes no edges and cannot signal a second rejection.
    fn settle(
        &self,
        heap: &mut otter_gc::GcHeap,
        kind: ReactionKind,
        value: Value,
    ) -> PromiseSettleJobs {
        if heap.read_payload(self.inner, |body| body.state.is_settled()) {
            return PromiseSettleJobs::default();
        }
        let (reactions, newly_unhandled) =
            heap.store_with(self.inner, value, kind, |body, value, kind| {
                body.state = match kind {
                    ReactionKind::Fulfill => PromiseState::Fulfilled(value),
                    ReactionKind::Reject => PromiseState::Rejected(value),
                };
                (
                    std::mem::take(&mut body.reactions),
                    kind == ReactionKind::Reject && !body.is_handled,
                )
            });
        PromiseSettleJobs {
            jobs: reactions
                .into_iter()
                .filter_map(|r| new_promise_reaction_job(heap, r, kind, value))
                .collect(),
            unhandled_rejection: newly_unhandled.then_some(*self),
        }
    }
}

impl JsPromiseHandle {
    /// Read the current settlement state.
    pub fn state(&self, heap: &otter_gc::GcHeap) -> PromiseState {
        heap.read_payload(self.inner, |body| body.state.clone())
    }

    /// Fulfill once and return the ready jobs.
    pub fn fulfill(&self, heap: &mut otter_gc::GcHeap, value: Value) -> PromiseSettleJobs {
        self.settle(heap, ReactionKind::Fulfill, value)
    }

    /// Reject once and report a newly unhandled rejection.
    pub fn reject(&self, heap: &mut otter_gc::GcHeap, reason: Value) -> PromiseSettleJobs {
        self.settle(heap, ReactionKind::Reject, reason)
    }

    /// Store paired reactions while pending or return one ready job.
    pub fn perform_then_with_context(
        &self,
        heap: &mut otter_gc::GcHeap,
        on_fulfilled: Option<Value>,
        on_rejected: Option<Value>,
        capability: PromiseCapability,
        context: Option<ExecutionContext>,
        async_context: Value,
        fulfill_realm_id: u32,
        reject_realm_id: u32,
    ) -> Option<Microtask> {
        self.subscribe(
            heap,
            PromiseReaction {
                handler: PromiseReactionHandler::Then {
                    capability,
                    on_fulfilled,
                    on_rejected,
                    fulfill_realm_id,
                    reject_realm_id,
                },
                context,
                async_context,
            },
        )
    }

    /// Whether the promise has had a reaction attached.
    pub fn is_handled(&self, heap: &otter_gc::GcHeap) -> bool {
        heap.read_payload(self.inner, |body| body.is_handled)
    }

    /// Identity comparison for strict equality.
    pub fn ptr_eq(&self, other: &Self) -> bool {
        self.inner == other.inner
    }

    /// PerformPromiseThen's settled-promise step for a reaction about to be
    /// queued directly: mark the promise handled and return its result with
    /// `true` for fulfillment, or `None` while it is pending.
    pub(crate) fn handle_settled(&self, heap: &mut otter_gc::GcHeap) -> Option<(Value, bool)> {
        heap.edit_current(self.inner, (), |body, ()| match body.state {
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

    pub(crate) fn body_handle(&self) -> otter_gc::Gc<PromiseBody> {
        self.inner
    }

    pub(crate) fn body_handle_mut(&mut self) -> &mut otter_gc::Gc<PromiseBody> {
        &mut self.inner
    }

    pub(crate) fn raw(&self) -> RawGc {
        self.inner.raw()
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
fn new_promise_reaction_job(
    heap: &mut otter_gc::GcHeap,
    reaction: PromiseReaction,
    outcome: ReactionKind,
    value: Value,
) -> Option<Microtask> {
    let fulfilled = outcome == ReactionKind::Fulfill;
    let (realm_id, callee, result_capability, kind) = match reaction.handler {
        PromiseReactionHandler::Then {
            capability,
            on_fulfilled,
            on_rejected,
            fulfill_realm_id,
            reject_realm_id,
        } => {
            let (realm, handler, settler) = if fulfilled {
                (fulfill_realm_id, on_fulfilled, capability.resolve)
            } else {
                (reject_realm_id, on_rejected, capability.reject)
            };
            let target = (!capability.promise.is_undefined()).then_some(capability);
            match handler {
                Some(h) => (realm, h, target, MicrotaskKind::Call),
                None if target.as_ref().is_some_and(PromiseCapability::is_bare) => (
                    realm,
                    Value::undefined(),
                    target,
                    MicrotaskKind::PassThrough { fulfilled },
                ),
                None => (realm, settler, None, MicrotaskKind::Call),
            }
        }
        PromiseReactionHandler::Await {
            parked,
            await_dst,
            realm_id,
        } => {
            let (frame, cold) = crate::generator::take_parked_frame(parked, heap)?;
            let kind = MicrotaskKind::AsyncResume {
                frame,
                cold,
                await_dst,
                fulfilled,
            };
            (realm_id, Value::undefined(), None, kind)
        }
    };
    Some(Microtask {
        callee,
        this_value: Value::undefined(),
        args: smallvec::smallvec![value],
        context: reaction.context,
        realm_id,
        result_capability,
        kind,
        async_context: reaction.async_context,
    })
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
    fn pending_import_survives_without_interpreter_publication() {
        let mut heap = otter_gc::GcHeap::new().unwrap();
        heap.set_gc_stress(0, false);
        let body = heap.alloc(PromiseBody::new(PromiseState::Pending)).unwrap();
        let original = body.offset();
        let promise = JsPromiseHandle::from_gc(body);
        let token = heap
            .isolate_roots_mut::<crate::gc_trace::HeapRoots>()
            .cached
            .dynamic_import_registry
            .insert(promise, empty_context(), 7);
        assert_eq!(token, 1);
        assert!(!heap.has_extra_roots());
        heap.collect_minor_with_roots(&mut |_| {}).unwrap();
        let registry = &mut heap
            .isolate_roots_mut::<crate::gc_trace::HeapRoots>()
            .cached
            .dynamic_import_registry;
        assert_eq!(registry.realm_id(token), Some(7));
        let (moved, _) = registry.take(token).unwrap();
        assert!(registry.is_empty());
        assert_ne!(moved.body_handle().offset(), original);
        assert!(matches!(moved.state(&heap), PromiseState::Pending));
    }

    #[test]
    fn moving_import_gate_settles_original_promise_once() {
        let mut vm = crate::Interpreter::new().unwrap();
        vm.with_handle_scope(|vm, scope| {
            let url: std::sync::Arc<str> = "file:///import-gate.mjs".into();
            let env = vm.scoped_object_bare(scope).unwrap();
            vm.register_module_env(url.clone(), vm.escape_scoped(env).as_object().unwrap());
            // Production promises currently start tenured. Exercise a real
            // relocation to detect visitors that only update a temporary.
            let body = vm
                .gc_heap_mut()
                .alloc(PromiseBody::new(PromiseState::Pending))
                .unwrap();
            let original = body.offset();
            let promise = JsPromiseHandle::from_gc(body);
            let observer = vm.scoped_value(scope, Value::promise(promise));
            let token = vm
                .dynamic_import_registry_mut()
                .insert(promise, empty_context(), 0);
            let record = vm.module_record_mut(&url).unwrap();
            record.status = crate::module_records::ModuleStatus::EvaluatingAsync;
            record.evaluation_promise = Some(crate::gc_trace::RootCell::new(body));
            vm.collect_minor_tracing_runtime_roots();
            let moved = vm.escape_scoped(observer).as_promise().unwrap();
            assert_ne!(original, moved.body_handle().offset());
            assert_eq!(
                vm.module_record(&url).unwrap().gate().unwrap().raw(),
                moved.raw()
            );
            let target = "file:///import-result.mjs";
            let env = vm.scoped_object_bare(scope).unwrap();
            vm.register_module_env(target.into(), vm.escape_scoped(env).as_object().unwrap());
            let import = crate::dynamic_import::LinkedImport::direct(target);
            assert!(vm.settle_dynamic_import(token, Ok(import)).unwrap());
            assert!(!vm.settle_dynamic_import(token, Err(n(9))).unwrap());
            let moved = vm.escape_scoped(observer).as_promise().unwrap();
            let PromiseState::Fulfilled(value) = moved.state(vm.gc_heap()) else {
                panic!("the original import must resolve to its namespace");
            };
            assert_eq!(
                value.as_object(),
                vm.module_record(target)
                    .unwrap()
                    .namespace
                    .as_ref()
                    .map(crate::gc_trace::RootCell::get)
            );
        });
    }

    #[test]
    fn pending_promise_starts_pending() {
        let mut heap = otter_gc::GcHeap::new().expect("heap");
        let p = JsPromiseHandle::pending(&mut heap).expect("promise");
        assert!(matches!(p.state(&heap), PromiseState::Pending));
        assert!(!p.is_handled(&heap));
    }

    #[test]
    fn fulfilled_promise_settles_and_rejects_no_op() {
        let mut heap = otter_gc::GcHeap::new().expect("heap");
        let p = JsPromiseHandle::pending(&mut heap).expect("promise");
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
        let p = JsPromiseHandle::pending(&mut heap).expect("promise");
        p.reject(&mut heap, n(7));
        assert!(matches!(p.state(&heap), PromiseState::Rejected(_)));
        p.fulfill(&mut heap, n(99));
        assert!(matches!(p.state(&heap), PromiseState::Rejected(_)));
    }

    #[test]
    fn perform_then_on_pending_attaches_no_immediate_job() {
        let mut heap = otter_gc::GcHeap::new().expect("heap");
        let p = JsPromiseHandle::pending(&mut heap).expect("promise");
        let cap = cap_for(&mut heap);
        let outcome =
            p.perform_then_with_context(&mut heap, None, None, cap, None, Value::undefined(), 0, 0);
        assert!(outcome.is_none());
        assert!(p.is_handled(&heap));
    }

    #[test]
    fn perform_then_on_settled_returns_immediate_job() {
        let mut heap = otter_gc::GcHeap::new().expect("heap");
        let p = JsPromiseHandle::fulfilled(&mut heap, n(42)).expect("promise");
        let cap = cap_for(&mut heap);
        let outcome =
            p.perform_then_with_context(&mut heap, None, None, cap, None, Value::undefined(), 0, 0);
        assert!(outcome.is_some());
    }

    #[test]
    fn reaction_retains_its_registration_context() {
        let mut heap = otter_gc::GcHeap::new().expect("heap");
        let p = JsPromiseHandle::fulfilled(&mut heap, n(42)).expect("promise");
        let cap = cap_for(&mut heap);
        let outcome =
            p.perform_then_with_context(&mut heap, None, None, cap, None, Value::undefined(), 0, 0);
        let job = outcome.expect("reaction job");
        assert!(
            job.context.is_none(),
            "native-only reaction retains explicit None"
        );
        // A handler-less reaction on a
        // bare capability settles that capability's promise directly.
        assert!(
            matches!(job.kind, MicrotaskKind::PassThrough { fulfilled: true })
                && job.callee.is_undefined()
                && job
                    .result_capability
                    .as_ref()
                    .is_some_and(PromiseCapability::is_bare),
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
        assert!(outcome.expect("explicit reaction job").context.is_some());
    }

    #[test]
    fn fulfill_drains_pending_reactions_into_jobs() {
        let mut heap = otter_gc::GcHeap::new().expect("heap");
        let p = JsPromiseHandle::pending(&mut heap).expect("promise");
        let cap = cap_for(&mut heap);
        p.perform_then_with_context(&mut heap, None, None, cap, None, Value::undefined(), 0, 0);
        let cap = cap_for(&mut heap);
        p.perform_then_with_context(&mut heap, None, None, cap, None, Value::undefined(), 0, 0);
        let jobs = p.fulfill(&mut heap, n(11));
        assert_eq!(jobs.jobs.len(), 2);
    }

    /// FIFO order on a fulfill drain. ECMA-262 §27.2.1.4 step 5.b
    /// requires reactions to enqueue in registration order; this
    /// pins the invariant at the [`JsPromiseHandle`] level so a future
    /// reactions-storage change cannot silently reorder them.
    #[test]
    fn fulfill_jobs_preserve_reaction_registration_order() {
        let mut heap = otter_gc::GcHeap::new().expect("heap");
        let p = JsPromiseHandle::pending(&mut heap).expect("promise");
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
        let p = JsPromiseHandle::pending(&mut heap).expect("promise");
        let clone = p;
        assert!(p.ptr_eq(&clone));
        let other = JsPromiseHandle::pending(&mut heap).expect("promise");
        assert!(!p.ptr_eq(&other));
    }
}
