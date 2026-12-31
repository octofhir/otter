//! ECMA-262 §27 Generator and parked-frame state.
//!
//! Generator objects and async `await` suspension store owned frame snapshots
//! off the active interpreter stack. Those states contain no register-arena
//! pointers and are GC-managed roots until resume creates a fresh active window.
//!
//! # Contents
//!
//! - [`JsGenerator`] / [`GeneratorBody`] — generator object state.
//! - [`Suspension`] publishes frame, resume operands and scheduling state together.
//! - [`ParkedFrame`] / [`ParkedFrameBody`] — async-await suspension
//!   payload retained by one subscription until settlement.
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
//! - A [`ParkedFrame`] transfers its frame once. An async request retains
//!   just the resume value and result promise until it reaches the queue front.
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
use crate::{GeneratorResumeKind, frame_state::ParkedFrameState};
use otter_gc::BodyTracer;
use otter_gc::raw::RawGc;
use std::collections::VecDeque;

/// Reserved [`otter_gc::SafeTraceable::TYPE_TAG`] for [`GeneratorBody`].
pub const GENERATOR_BODY_TYPE_TAG: u8 = 0x1a;

/// Reserved [`otter_gc::SafeTraceable::TYPE_TAG`] for [`ParkedFrameBody`].
pub const PARKED_FRAME_BODY_TYPE_TAG: u8 = 0x1b;

/// Cheap-to-clone generator handle.
#[derive(Debug, Clone, Copy)]
pub struct JsGenerator {
    inner: otter_gc::Gc<GeneratorBody>,
}

otter_gc::image_record!(JsGenerator, inner);

/// Everything needed for a noncollecting handoff to the activation stack.
pub(crate) struct ResumeFrame {
    pub frame: Box<ParkedFrameState>,
    pub cold: Option<Box<crate::cold_frame::ColdFrame>>,
    pub registers: Option<(u16, u16)>,
    pub is_async: bool,
}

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
#[derive(Clone, Copy)]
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
pub(crate) struct ParkedState {
    frame: ParkedFrameState,
    cold: Option<Box<crate::cold_frame::ColdFrame>>,
    suspension: Suspension,
}

impl ParkedState {
    pub(crate) fn trace(&mut self, visitor: &mut BodyTracer<'_>) {
        self.frame.trace_slots(visitor);
        trace_generator_cold(&mut self.cold, visitor);
        if let Suspension::Yield {
            yielded: Some(value),
            ..
        } = &mut self.suspension
        {
            value.trace_body(visitor);
        }
    }

    pub(crate) fn install(body: &mut GeneratorBody, state: Self) {
        let Self {
            frame,
            cold,
            suspension,
        } = state;
        let (kind_dst, value_dst, delegating, yielded) = match suspension {
            Suspension::Start => (0, JsGenerator::RESUME_DST_NONE, false, None),
            Suspension::Yield {
                kind_dst,
                value_dst,
                delegating,
                yielded,
            } => (kind_dst, value_dst, delegating, yielded),
        };
        body.frame = Some(Box::new(frame));
        body.cold = cold;
        body.resume_kind_dst = kind_dst;
        body.resume_dst = value_dst;
        body.yielded = yielded;
        body.delegating = delegating;
        if body.is_async && matches!(suspension, Suspension::Yield { .. }) {
            body.async_state = AsyncGeneratorState::SuspendedYield;
        }
    }
}

/// GC-managed parked async frame handle.
pub type ParkedFrame = otter_gc::Gc<ParkedFrameBody>;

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
    /// `Some(frame)` when the generator can still resume; `None`
    /// once done or while an async-generator await owns the frame.
    #[pelt(via = trace_parked_frame_state)]
    pub frame: Option<Box<ParkedFrameState>>,
    /// Detached cold record for the suspended frame. Acquired by
    /// the interpreter at yield time via
    /// [`crate::Interpreter::frame_detach_cold`]; re-attached on
    /// resume so async parking and other cold state
    /// survive the suspension.
    #[pelt(via = trace_generator_cold)]
    pub cold: Option<Box<crate::cold_frame::ColdFrame>>,
    /// Register slot that the most recent `Op::Yield` paused on.
    #[pelt(skip)]
    pub resume_dst: u16,
    /// Register receiving the resume KIND (0 = next, 1 = throw,
    /// 2 = return) when the frame is parked on `Op::Yield` or
    /// `Op::YieldDelegate`: abrupt resumes are data the compiled code
    /// after the suspension acts on.
    #[pelt(skip)]
    pub resume_kind_dst: u16,
    /// `true` while the frame is parked on `Op::YieldDelegate`: the
    /// yielded value is the inner iterator result and must surface
    /// from `.next()` verbatim (no re-wrapping).
    #[pelt(skip)]
    pub delegating: bool,
    /// `true` once the body has returned, thrown, or had `.return()`
    /// invoked.
    #[pelt(skip)]
    pub done: bool,
    /// Most recent value yielded by the body.
    pub yielded: Option<crate::Value>,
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
            frame: None,
            cold: None,
            resume_dst: 0,
            done: false,
            yielded: None,
            resume_kind_dst: 0,
            delegating: false,
            is_async,
            prototype_override: None,
            expando: None,
            async_requests: VecDeque::new(),
            async_state: AsyncGeneratorState::SuspendedStart,
        }
    }

    fn finish(&mut self) {
        self.done = true;
        self.frame = None;
        self.cold = None;
    }

    pub(crate) fn visit_function_ids(&self, visitor: &mut dyn FnMut(u32)) {
        if let Some(frame) = &self.frame {
            frame.visit_function_ids(visitor);
        }
        if let Some(cold) = &self.cold {
            cold.visit_function_ids(visitor);
        }
        for value in [self.yielded, self.prototype_override, self.expando]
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

fn trace_parked_frame_state(
    field: &mut Option<Box<ParkedFrameState>>,
    visitor: &mut BodyTracer<'_>,
) {
    if let Some(state) = field {
        state.trace_slots(visitor);
    }
}

fn trace_generator_cold(
    field: &mut Option<Box<crate::cold_frame::ColdFrame>>,
    visitor: &mut BodyTracer<'_>,
) {
    if let Some(cold) = field {
        cold.trace_cold_slots(visitor);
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

/// GC-managed async suspension payload.
///
/// `frame.cold` is `None` while parked — the cold record is detached
/// out of the interpreter pool at suspend time and stored alongside
/// the frame so pool slots can be reused while the parked frame
/// sleeps. The matching attach happens on resume.
#[derive(Debug, otter_macros::Pelt)]
#[pelt(tag = PARKED_FRAME_BODY_TYPE_TAG)]
pub struct ParkedFrameBody {
    #[pelt(via = trace_parked_frame_state)]
    frame: Option<Box<ParkedFrameState>>,
    #[pelt(via = trace_generator_cold)]
    cold: Option<Box<crate::cold_frame::ColdFrame>>,
}

impl ParkedFrameBody {
    pub(crate) fn visit_function_ids(&self, visitor: &mut dyn FnMut(u32)) {
        if let Some(frame) = &self.frame {
            frame.visit_function_ids(visitor);
        }
        if let Some(cold) = &self.cold {
            cold.visit_function_ids(visitor);
        }
    }
}

impl JsGenerator {
    /// Allocate a fresh generator over `frame`.
    pub fn new(
        heap: &mut otter_gc::GcHeap,
        frame: ParkedFrameState,
    ) -> Result<Self, otter_gc::OutOfMemory> {
        Self::new_with_prototype(heap, frame, None, None)
    }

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

    /// Allocate a fresh generator over `frame` and its detached cold ownership
    /// record, with the call-time generator prototype.
    pub fn new_with_prototype(
        heap: &mut otter_gc::GcHeap,
        frame: ParkedFrameState,
        cold: Option<Box<crate::cold_frame::ColdFrame>>,
        prototype_override: Option<crate::Value>,
    ) -> Result<Self, otter_gc::OutOfMemory> {
        Ok(Self {
            inner: heap.alloc_old(GeneratorBody {
                frame: Some(Box::new(frame)),
                cold,
                prototype_override,
                ..GeneratorBody::running(false)
            })?,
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

    /// Set the async-generator flag.
    pub fn set_async(&self, heap: &mut otter_gc::GcHeap, is_async: bool) {
        heap.edit_current(self.inner, is_async, |body, is_async| {
            body.is_async = is_async;
            if is_async {
                body.async_state = AsyncGeneratorState::SuspendedStart;
            }
        });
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
        heap.read_payload(self.inner, |body| body.frame.is_some())
    }

    /// `true` once the body ran to completion (or was force-finished).
    /// A generator with no parked frame that is *not* done is
    /// currently executing (§27.5.3.2 GeneratorValidate).
    #[must_use]
    pub fn is_done(&self, heap: &otter_gc::GcHeap) -> bool {
        heap.read_payload(self.inner, |body| body.done)
    }

    /// Consume the saved frame together with its resume metadata. No
    /// collection can run until the caller has published the activation.
    pub(crate) fn take_frame(&self, heap: &mut otter_gc::GcHeap) -> Option<ResumeFrame> {
        heap.edit_current(self.inner, (), |body, ()| {
            let frame = body.frame.take()?;
            body.delegating = false;
            Some(ResumeFrame {
                frame,
                cold: body.cold.take(),
                registers: (body.resume_dst != Self::RESUME_DST_NONE)
                    .then_some((body.resume_kind_dst, body.resume_dst)),
                is_async: body.is_async,
            })
        })
    }

    /// Publish the entire suspension in one mutation, including the
    /// scheduling transition for an async yield. Only the already delivered
    /// checkpoint case lacks a pending value at a yield site.
    pub(crate) fn park(
        &self,
        heap: &mut otter_gc::GcHeap,
        frame: ParkedFrameState,
        cold: Option<Box<crate::cold_frame::ColdFrame>>,
        suspension: Suspension,
    ) {
        let scope = otter_gc::HandleScope::new(heap.handle_stack());
        let owner = scope.local(self.inner, heap);
        crate::heap_read::park_generator(
            owner.borrow_mut(heap),
            ParkedState {
                frame,
                cold,
                suspension,
            },
        );
    }

    /// Sentinel `resume_dst` for a frame parked at `GeneratorStart`:
    /// §27.5.3.3 discards the value passed to the first `next()`, so
    /// resume must not write it into any register (register 0 is a
    /// live local — e.g. the `arguments` binding).
    pub const RESUME_DST_NONE: u16 = u16::MAX;

    /// Read and consume the successful dispatch outcome before handing any
    /// values to code that can reenter the mutator.
    pub(crate) fn finish_dispatch(&self, heap: &mut otter_gc::GcHeap) -> GeneratorExit {
        heap.edit_current(self.inner, (), |body, ()| {
            if let Some(value) = body.yielded.take() {
                GeneratorExit::Yield {
                    value,
                    delegating: body.delegating,
                }
            } else if body.is_async
                && body.frame.is_none()
                && body.async_state == AsyncGeneratorState::Awaiting
            {
                GeneratorExit::Await
            } else {
                body.finish();
                GeneratorExit::Complete
            }
        })
    }

    /// Mark done and clear the saved frame.
    pub fn mark_done(&self, heap: &mut otter_gc::GcHeap) {
        heap.edit_current(self.inner, (), |body, ()| body.finish());
    }

    /// Clear the saved frame without marking done.
    pub fn clear_frame(&self, heap: &mut otter_gc::GcHeap) {
        heap.edit_current(self.inner, (), |body, ()| {
            body.frame = None;
            body.cold = None;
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
                _ if body.done => Completed,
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

    /// Install the generator self-reference into the saved frame's cold record.
    /// Every generator needs the record, while ordinary sync frames never pay
    /// for the backlink in their hot layout.
    pub fn install_owner_on_frame(&self, heap: &mut otter_gc::GcHeap) {
        heap.store_with(self.inner, *self, (), |body, owner, ()| {
            debug_assert!(body.frame.is_some(), "new generator must own a frame");
            body.cold
                .get_or_insert_with(|| Box::new(crate::cold_frame::ColdFrame::default()))
                .suspension = Some(crate::frame_state::SuspensionOwner::Generator(owner));
        });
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

/// Allocate a parked async frame. `cold` is the detached cold record
/// pulled out of the interpreter's pool at suspend time (None if the
/// frame had no cold state).
pub fn alloc_parked_frame(
    heap: &mut otter_gc::GcHeap,
    frame: ParkedFrameState,
    cold: Option<Box<crate::cold_frame::ColdFrame>>,
) -> Result<ParkedFrame, otter_gc::OutOfMemory> {
    // The pending payload participates in cap-triggered collections.
    // Old-space publication barriers the very same slots it just traced.
    heap.alloc_old(ParkedFrameBody {
        frame: Some(Box::new(frame)),
        cold,
    })
}

/// Inspect a live await subscription without consuming the frame.
pub(crate) fn inspect_parked_frame<R>(
    parked: ParkedFrame,
    heap: &otter_gc::GcHeap,
    read: impl FnOnce(&ParkedFrameState, &crate::cold_frame::ColdFrame) -> R,
) -> Option<R> {
    heap.read_payload(parked, |body| {
        Some(read(body.frame.as_deref()?, body.cold.as_deref()?))
    })
}

/// Take a parked frame along with its detached cold record. Returns
/// `None` if the frame was already consumed.
pub fn take_parked_frame(
    parked: ParkedFrame,
    heap: &mut otter_gc::GcHeap,
) -> Option<(
    Box<ParkedFrameState>,
    Option<Box<crate::cold_frame::ColdFrame>>,
)> {
    heap.edit_current(parked, (), |body, ()| {
        let frame = body.frame.take()?;
        let cold = body.cold.take();
        Some((frame, cold))
    })
}
