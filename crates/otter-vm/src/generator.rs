//! ECMA-262 §27 Generator objects and requests.
//!
//! Generator objects and async `await` suspension store owned frame snapshots
//! off the active interpreter stack. Those states contain no register-arena
//! pointers and are GC-managed roots until resume creates a fresh active window.
//!
//! # Contents
//!
//! - [`JsGenerator`] / [`GeneratorBody`] — generator object state.
//! - [`Suspension`] publishes frame, resume operands and scheduling state together.
//! - [`AsyncGeneratorRequest`] and the pending FIFO.
//!
//! # Invariants
//!
//! - Every operation that reads or mutates a body receives an explicit
//!   [`otter_gc::GcHeap`].
//! - State changes and frame extraction use noncapturing operations.
//!   New edges are installed from the inputs visited by their barrier.
//! - Stored states own register snapshots and never retain active windows.
//! - Relocation and remembered writes enumerate the same owned frame fields.
//! - Resume consumes a frame, its cold record and both register destinations
//!   under one borrow. A reentrant request cannot finish the running body.
//! - Dispatch takes the yield and its delegation flag together. Awaiting
//!   and completion are distinguished before any result allocation.
//! - An async request retains its resume value and result promise.
//!
//! # See also
//!
//! - <https://tc39.es/ecma262/#sec-generator-objects>
//! - <https://tc39.es/ecma262/#await>
//! - [GC API](../../../docs/book/src/engine/gc-api.md)

#![forbid(unsafe_code)]

use crate::heap_read::CurrentMutation as _;
use crate::heap_read::CurrentPayload as _;
use crate::heap_read::RootCurrent as _;
use crate::{GeneratorResumeKind, PreparedCall};
use otter_gc::BodyTracer;
use otter_gc::raw::RawGc;
use std::collections::VecDeque;

/// Reserved [`otter_gc::SafeTraceable::TYPE_TAG`] for [`GeneratorBody`].
pub const GENERATOR_BODY_TYPE_TAG: u8 = 0x1a;

/// Cheap-to-clone generator handle.
#[derive(Debug, Clone, Copy)]
pub struct JsGenerator {
    inner: otter_gc::Gc<GeneratorBody>,
}

otter_gc::image_record!(JsGenerator, inner);

/// A successful dispatch either suspended again or completed the body.
pub(crate) enum GeneratorExit {
    Yield {
        value: crate::Value,
        delegating: bool,
    },
    Await,
    Complete,
}

/// A checkpoint with no pending yield has already delivered the value.
/// Start has no resume destinations until the first actual suspension.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Suspension {
    Start,
    Yield {
        kind_dst: u16,
        value_dst: u16,
        delegating: bool,
        yielded: Option<crate::Value>,
    },
}

/// One suspension, traced and installed under a single owner borrow.
#[derive(Debug)]
pub(crate) struct ParkedState {
    pub(crate) frame: Box<PreparedCall>,
    pub(crate) suspension: Suspension,
}

impl ParkedState {
    pub(crate) fn trace(&mut self, visitor: &mut BodyTracer<'_>) {
        self.frame.trace_slots(visitor);
        if let Suspension::Yield {
            yielded: Some(value),
            ..
        } = &mut self.suspension
        {
            value.trace_body(visitor);
        }
    }

    pub(crate) fn install(body: &mut GeneratorBody, state: Self) {
        debug_assert!(matches!(body.state, GeneratorState::Running));
        if body.is_async && matches!(state.suspension, Suspension::Yield { .. }) {
            body.async_state = AsyncGeneratorState::SuspendedYield;
        }
        body.state = GeneratorState::Suspended(state);
    }
}

/// Running includes an async generator whose await reaction owns the image.
#[derive(Debug)]
pub(crate) enum GeneratorState {
    Running,
    Suspended(ParkedState),
    Completed,
}

impl crate::pelt::PeltField for GeneratorState {
    fn pelt_trace(&mut self, visitor: &mut BodyTracer<'_>) {
        if let Self::Suspended(state) = self {
            state.trace(visitor);
        }
    }
}

/// Async-generator scheduling state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AsyncGeneratorState {
    /// Body is parked before its first user statement.
    SuspendedStart,
    /// Body is parked at an async-generator `yield`.
    SuspendedYield,
    /// Body is running on an interpreter stack.
    Executing,
    /// Body is parked on an awaited promise.
    Awaiting,
    /// The front `return` request's value is being awaited
    /// (§27.6.3.5.1 AsyncGeneratorAwaitReturn).
    AwaitingReturn,
    /// Body finished; queued requests drain as done.
    Draining,
    /// No frame or queued work remains.
    Completed,
}

impl crate::heap_read::RootData for AsyncGeneratorState {}

/// Queued `.next` / `.return` / `.throw` request.
#[derive(Debug, Clone)]
pub struct AsyncGeneratorRequest {
    /// Resume operation to inject into the generator body.
    pub resume: GeneratorResumeKind,
    /// The result promise is settled directly when this request completes.
    pub promise: crate::JsPromiseHandle,
}

impl otter_gc::GcStore for AsyncGeneratorRequest {
    fn visit_gc_edges(&self, visitor: &mut (impl FnMut(otter_gc::GcEdge) + ?Sized)) {
        match &self.resume {
            GeneratorResumeKind::Next(value)
            | GeneratorResumeKind::Return(value)
            | GeneratorResumeKind::Throw(value) => value.visit_gc_edges(visitor),
        }
        self.promise.body_handle().visit_gc_edges(visitor);
    }
}

/// Internal generator storage.
#[derive(Debug, otter_macros::Pelt)]
#[pelt(tag = GENERATOR_BODY_TYPE_TAG, value_cell)]
#[repr(C)]
pub struct GeneratorBody {
    /// Map word: this value cell's type, at body offset 0.
    pub(crate) map: otter_gc::cell_map::TypeMap<GENERATOR_BODY_TYPE_TAG>,
    pub(crate) state: GeneratorState,
    /// `true` for `async function*` generators.
    #[pelt(skip)]
    pub is_async: bool,
    /// `[[Prototype]]` captured from the generator function's own
    /// `prototype` property at call time.
    pub prototype_override: Option<crate::Value>,
    /// Lazily-allocated bag for ordinary user-defined own properties
    /// (`gen.x = 1`, `Object.defineProperty(gen, …)`); generators are
    /// ordinary extensible objects per §27.5.2.
    pub expando: Option<crate::Value>,
    /// FIFO of outstanding requests and their result promises.
    #[pelt(via = trace_async_generator_queue)]
    pub async_requests: VecDeque<AsyncGeneratorRequest>,
    /// Async-generator state. Ignored for sync generators.
    #[pelt(skip)]
    pub async_state: AsyncGeneratorState,
}

impl GeneratorBody {
    fn running(is_async: bool) -> Self {
        Self {
            map: otter_gc::cell_map::TypeMap::NEW,
            state: GeneratorState::Running,
            is_async,
            prototype_override: None,
            expando: None,
            async_requests: VecDeque::new(),
            async_state: AsyncGeneratorState::SuspendedStart,
        }
    }

    pub(crate) fn source_function(&self) -> Option<u32> {
        match &self.state {
            GeneratorState::Suspended(state) => Some(state.frame.function_id),
            _ => None,
        }
    }

    pub(crate) fn visit_function_ids(&self, visitor: &mut dyn FnMut(u32)) {
        if let GeneratorState::Suspended(state) = &self.state {
            state.frame.visit_function_ids(visitor);
            if let Suspension::Yield {
                yielded: Some(value),
                ..
            } = &state.suspension
            {
                crate::code_liveness::visit_value(value, visitor);
            }
        }
        for value in [self.prototype_override, self.expando]
            .into_iter()
            .flatten()
        {
            crate::code_liveness::visit_value(&value, visitor);
        }
        for request in &self.async_requests {
            match &request.resume {
                GeneratorResumeKind::Next(value)
                | GeneratorResumeKind::Return(value)
                | GeneratorResumeKind::Throw(value) => {
                    crate::code_liveness::visit_value(value, visitor);
                }
            }
        }
    }
}

fn trace_async_generator_queue(
    field: &mut VecDeque<AsyncGeneratorRequest>,
    visitor: &mut BodyTracer<'_>,
) {
    for request in field {
        match &mut request.resume {
            GeneratorResumeKind::Next(value)
            | GeneratorResumeKind::Return(value)
            | GeneratorResumeKind::Throw(value) => value.trace_body(visitor),
        }
        visitor.handle(request.promise.body_handle_mut());
    }
}

impl JsGenerator {
    /// Allocate the generator of a generator-function activation that is
    /// running its prologue. `GeneratorStart` parks that live activation into
    /// it, and only then does the generator own a frame.
    pub fn new_for_running_activation(
        heap: &mut otter_gc::GcHeap,
        is_async: bool,
    ) -> Result<Self, otter_gc::OutOfMemory> {
        Ok(Self {
            inner: heap.alloc_old(GeneratorBody::running(is_async))?,
        })
    }

    /// Raw handle used by root tracing and write barriers.
    #[must_use]
    pub(crate) fn raw(&self) -> RawGc {
        self.inner.raw()
    }

    /// Reinterpret a body handle as the public [`JsGenerator`] wrapper.
    /// Used by [`crate::value::Value::as_generator`] after a
    /// `GcHeader::type_tag` check has confirmed the body is a
    /// [`GeneratorBody`].
    #[inline]
    #[must_use]
    pub fn from_gc(inner: otter_gc::Gc<GeneratorBody>) -> Self {
        Self { inner }
    }

    /// Stable identity token.
    #[must_use]
    pub fn identity_addr(&self) -> *const () {
        self.inner.as_header_ptr() as *const ()
    }

    /// Identity comparison.
    #[must_use]
    pub fn ptr_eq(&self, other: &Self) -> bool {
        self.inner == other.inner
    }

    pub(crate) fn body_handle_mut(&mut self) -> &mut otter_gc::Gc<GeneratorBody> {
        &mut self.inner
    }

    /// Trace this handle as a mutable root slot.
    pub(crate) fn trace_value_slots_mut(&mut self, visitor: &mut BodyTracer<'_>) {
        visitor.handle(&mut self.inner);
    }

    /// Read-only body access.
    pub fn with_body<R>(&self, heap: &otter_gc::GcHeap, f: impl FnOnce(&GeneratorBody) -> R) -> R {
        heap.read_payload(self.inner, f)
    }

    /// §9.1.14 GetPrototypeFromConstructor outcome — installed AFTER
    /// FunctionDeclarationInstantiation runs (parameter side effects
    /// may replace `fn.prototype` first). `None` falls back to the
    /// realm's shared `%GeneratorPrototype%` / `%AsyncGeneratorPrototype%`.
    pub fn set_prototype_override(&self, heap: &mut otter_gc::GcHeap, proto: Option<crate::Value>) {
        heap.store_field(self.inner, proto, |body| &mut body.prototype_override);
    }

    /// `true` for async generators.
    #[must_use]
    pub fn is_async(&self, heap: &otter_gc::GcHeap) -> bool {
        heap.read_payload(self.inner, |body| body.is_async)
    }

    /// Call-time `[[Prototype]]` override.
    #[must_use]
    pub fn prototype_override(&self, heap: &otter_gc::GcHeap) -> Option<crate::Value> {
        heap.read_payload(self.inner, |body| body.prototype_override)
    }

    /// Ordinary own-property bag, if one has been materialised.
    #[must_use]
    pub fn expando(&self, heap: &otter_gc::GcHeap) -> Option<crate::object::JsObject> {
        heap.read_payload(self.inner, |body| body.expando)
            .and_then(|v| v.as_object())
    }

    /// Install the lazily-allocated own-property bag.
    pub fn set_expando(&self, heap: &mut otter_gc::GcHeap, bag: crate::object::JsObject) {
        heap.store_field(self.inner, Some(crate::Value::object(bag)), |body| {
            &mut body.expando
        });
    }

    /// `true` when a frame is currently saved on the generator.
    #[must_use]
    pub fn has_frame(&self, heap: &otter_gc::GcHeap) -> bool {
        heap.read_payload(self.inner, |body| {
            matches!(body.state, GeneratorState::Suspended(_))
        })
    }

    /// `true` once the body ran to completion (or was force-finished).
    /// A generator with no parked frame that is *not* done is
    /// currently executing (§27.5.3.2 GeneratorValidate).
    #[must_use]
    pub fn is_done(&self, heap: &otter_gc::GcHeap) -> bool {
        heap.read_payload(self.inner, |body| {
            matches!(body.state, GeneratorState::Completed)
        })
    }

    /// Consume the saved frame together with its resume metadata. No
    /// collection can run until the caller has published the activation.
    pub(crate) fn take_frame(&self, heap: &mut otter_gc::GcHeap) -> Option<ParkedState> {
        heap.edit_current(self.inner, (), |body, ()| {
            if !matches!(body.state, GeneratorState::Suspended(_)) {
                return None;
            }
            let GeneratorState::Suspended(state) =
                std::mem::replace(&mut body.state, GeneratorState::Running)
            else {
                unreachable!()
            };
            Some(state)
        })
    }

    /// Publish the entire suspension in one mutation, including the
    /// scheduling transition for an async yield. Only the already delivered
    /// checkpoint case lacks a pending value at a yield site.
    pub(crate) fn park(
        &self,
        heap: &mut otter_gc::GcHeap,
        frame: Box<PreparedCall>,
        suspension: Suspension,
    ) {
        let scope = otter_gc::HandleScope::new(heap.handle_stack());
        let owner = scope.local(self.inner, heap);
        crate::heap_read::park_generator(owner.borrow_mut(heap), ParkedState { frame, suspension });
    }

    /// Read and consume the successful dispatch outcome before handing any
    /// values to code that can reenter the mutator.
    pub(crate) fn finish_dispatch(&self, heap: &mut otter_gc::GcHeap) -> GeneratorExit {
        heap.edit_current(self.inner, (), |body, ()| match &mut body.state {
            GeneratorState::Suspended(ParkedState {
                suspension:
                    Suspension::Yield {
                        yielded,
                        delegating,
                        ..
                    },
                ..
            }) => GeneratorExit::Yield {
                value: yielded.take().expect("dispatch produced a yield"),
                delegating: *delegating,
            },
            GeneratorState::Running
                if body.is_async && body.async_state == AsyncGeneratorState::Awaiting =>
            {
                GeneratorExit::Await
            }
            _ => {
                body.state = GeneratorState::Completed;
                GeneratorExit::Complete
            }
        })
    }

    /// Mark done and drop any saved image.
    pub fn mark_done(&self, heap: &mut otter_gc::GcHeap) {
        heap.edit_current(self.inner, (), |body, ()| {
            body.state = GeneratorState::Completed
        });
    }

    /// Read async-generator scheduling state.
    #[must_use]
    pub fn async_state(&self, heap: &otter_gc::GcHeap) -> AsyncGeneratorState {
        heap.read_payload(self.inner, |body| body.async_state)
    }

    /// Set async-generator scheduling state.
    pub fn set_async_state(&self, heap: &mut otter_gc::GcHeap, state: AsyncGeneratorState) {
        heap.edit_current(self.inner, state, |body, state| body.async_state = state);
    }

    /// Enqueue an async-generator request. Returns the queue length after
    /// the push, so the caller can tell whether the new request is the
    /// front — only then may it drive the generator itself; otherwise the
    /// front request's settlement chain owns the next resume
    /// (§27.6.3.5.2 AsyncGeneratorResumeNext).
    pub fn enqueue_async_request(
        &self,
        heap: &mut otter_gc::GcHeap,
        resume: GeneratorResumeKind,
        promise: crate::JsPromiseHandle,
    ) -> usize {
        let request = AsyncGeneratorRequest { resume, promise };
        heap.store_with(self.inner, request, (), |body, request, ()| {
            body.async_requests.push_back(request);
            body.async_requests.len()
        })
    }

    /// Clear all queued async-generator requests.
    pub fn clear_async_requests(&self, heap: &mut otter_gc::GcHeap) {
        heap.edit_current(self.inner, (), |body, ()| body.async_requests.clear());
    }

    /// Pop the front async-generator request.
    pub fn pop_async_request(&self, heap: &mut otter_gc::GcHeap) -> Option<AsyncGeneratorRequest> {
        heap.edit_current(self.inner, (), |body, ()| body.async_requests.pop_front())
    }

    /// A blocked queue leaves the front request untouched. Completion wins
    /// over either suspended state for a generator that has already finished.
    pub(crate) fn next_async_resume(
        &self,
        heap: &otter_gc::GcHeap,
    ) -> Option<(AsyncGeneratorState, GeneratorResumeKind)> {
        heap.read_payload(self.inner, |body| {
            use AsyncGeneratorState::*;
            let state = match body.async_state {
                Executing | Awaiting | AwaitingReturn => return None,
                _ if matches!(body.state, GeneratorState::Completed) => Completed,
                state => state,
            };
            Some((state, body.async_requests.front()?.resume.clone()))
        })
    }

    /// `true` when queued async-generator requests exist.
    #[must_use]
    pub fn has_async_requests(&self, heap: &otter_gc::GcHeap) -> bool {
        heap.read_payload(self.inner, |body| !body.async_requests.is_empty())
    }
}

impl otter_gc::GcStore for JsGenerator {
    const SINGLE_SLOT: bool = true;

    #[inline]
    fn visit_gc_edges(&self, visitor: &mut (impl FnMut(otter_gc::GcEdge) + ?Sized)) {
        self.inner.visit_gc_edges(visitor);
    }
}

impl PartialEq for JsGenerator {
    fn eq(&self, other: &Self) -> bool {
        self.ptr_eq(other)
    }
}
