//! Non-owning view of the common native JavaScript frame chain.
//!
//! # Contents
//! - [`ActivationStack`] indexes caller-linked frames published by execution.
//! - [`DispatchFrame`] lends one published frame or its stack, never both.
//! - [`ActivationFloor`] bounds one execution region.
//! - Queued call ownership and runtime-turn root publication.
//!
//! # Invariants
//! The trampoline owns active frames and registers. This view owns only a
//! prepared input packet and borrows the execution context's frame cell.
//! Completing a frame changes its logical visibility while its physical roots
//! remain published until the trampoline returns. Host frames keep their
//! caller's depth and are skipped: they are physical, not logical, activations. Iteration never changes
//! linkage. Queued input and cold records stay rooted before native entry.
//! Turn exit restores the enclosing context and root ownership on unwind.
//! A turn publishes the owned input queue independently of the stack address.
//! Dispatch polls only the presence bits on the stack. The queue owns all
//! GC edges. Marking and relocation never change which entries are present.
//! Marking borrows queued inputs read-only. Evacuation borrows them
//! exclusively; staging cannot collect while it fills the argument span.
//!
//! # See also
//! - [`crate::native_abi::call_trampoline`] for stack storage and dispatch.
//! - [`crate::prepared_call`] for inputs before publication.

mod entry;

use crate::{
    Interpreter, PreparedCall, Value, VmError,
    native_abi::{Frame, JitCtx},
    runtime_cx::RuntimeTurn,
};
use otter_gc::{FrameRoots, RootStorage};
use otter_gc::{GcEdge, GcStore, RootRelocator};

/// First frame at or below `frame` that is a JavaScript activation. Host
/// frames carry their caller's depth and are not logical activations.
fn skip_host_frames(mut frame: *mut Frame) -> *mut Frame {
    // SAFETY: published frames link only to live caller records.
    while !frame.is_null()
        && unsafe { (*frame).header.kind } == crate::native_abi::NativeFrameKind::Host
    {
        frame = unsafe { (*frame).caller_frame() };
    }
    frame
}

/// Receiver and construction rules for a bytecode call.
#[derive(Clone, Copy)]
pub(crate) enum CallKind {
    Plain,
    Method(Value),
    /// Function.prototype.call consumes the first actual as the receiver.
    Forwarded(Value),
    Construct,
    Super,
}

/// One trampoline-owned activation, borrowed for a dispatch run. A nested
/// entry can collect or change logical depth, but cannot free this record.
/// Stack access and frame access both borrow the same guard, so no reference
/// to the record can survive a call through the stack.
pub(crate) struct DispatchFrame<'a> {
    stack: &'a mut ActivationStack,
    record: std::ptr::NonNull<Frame>,
}

impl<'a> DispatchFrame<'a> {
    #[inline]
    pub(crate) fn current(stack: &'a mut ActivationStack) -> Option<Self> {
        let record = std::ptr::NonNull::new(stack.top_pointer())?;
        Some(Self { stack, record })
    }

    #[inline]
    pub(crate) fn is_current(&self) -> bool {
        self.record.as_ptr() == self.stack.top_pointer()
    }

    #[inline]
    pub(crate) fn depth(&mut self) -> usize {
        // SAFETY: the published chain is live and exclusively borrowed while
        // logical_depth fills any missing depth caches.
        unsafe { Frame::logical_depth(self.record.as_ptr()) as usize }
    }

    #[inline]
    pub(crate) fn frame(&self) -> &Frame {
        // SAFETY: the trampoline keeps the record live until dispatch returns.
        unsafe { self.record.as_ref() }
    }

    #[inline]
    pub(crate) fn frame_mut(&mut self) -> &mut Frame {
        // SAFETY: the guard exclusively borrows the stack for this access.
        unsafe { self.record.as_mut() }
    }

    #[inline]
    pub(crate) fn stack(&mut self) -> &mut ActivationStack {
        self.stack
    }

    #[inline]
    pub(crate) fn stage_call(
        &mut self,
        callee: Value,
        kind: CallKind,
        dst: u16,
        operands: crate::argument_window::ArgumentOperands<'_>,
        argc: usize,
    ) -> Result<(), VmError> {
        let first = match kind {
            CallKind::Method(_) => 4,
            CallKind::Forwarded(_) => 5,
            CallKind::Plain | CallKind::Construct | CallKind::Super => 3,
        };
        self.stage(callee, kind, dst, |caller, out| {
            crate::argument_window::BytecodeArgumentWindow::from_operands(
                caller, operands, first, argc,
            )
            .copy_into(out)
        })
    }

    #[inline]
    pub(crate) fn stage_spread(
        &mut self,
        callee: Value,
        kind: CallKind,
        dst: u16,
        arguments: Value,
        heap: &otter_gc::GcHeap,
    ) -> Result<(), VmError> {
        let array = arguments.as_array().ok_or(VmError::TypeMismatch)?;
        self.stage(callee, kind, dst, |_, out| {
            crate::array::with_elements(array, heap, |elements| out.extend_from_slice(elements));
            Ok(())
        })
    }

    /// Publish one fully initialized packet before advancing the caller.
    #[inline]
    fn stage(
        &mut self,
        callee: Value,
        kind: CallKind,
        dst: u16,
        fill: impl FnOnce(&Frame, &mut smallvec::SmallVec<[Value; 8]>) -> Result<(), VmError>,
    ) -> Result<(), VmError> {
        // SAFETY: only the disjoint input queue is mutated while the caller
        // is borrowed. Both private fill paths copy without GC or reentry.
        let caller = unsafe { self.record.as_ref() };
        let next = caller.pc.checked_add(1).ok_or(VmError::InvalidOperand)?;
        let undef = Value::undefined();
        let (receiver, target, origin) = match kind {
            CallKind::Plain => (undef, None, 0),
            CallKind::Method(this) | CallKind::Forwarded(this) => (this, None, 0),
            CallKind::Construct => (undef, Some(callee), 0),
            CallKind::Super => {
                let inherited = caller.new_target();
                let target = if inherited.is_undefined() {
                    callee
                } else {
                    inherited
                };
                (undef, Some(target), self.record.as_ptr() as u64)
            }
        };
        self.stack
            .publish_call_with(callee, receiver, target, Some(dst), origin, |out| {
                fill(caller, out)
            })?;
        self.frame_mut().pc = next;
        Ok(())
    }

    /// Re-enter a freshly compiled body with the current, relocated inputs.
    /// The trampoline inherits the caller linkage and constructor state.
    pub(crate) fn stage_lazy_tail(
        &mut self,
        request: &mut crate::native_abi::CallRequest,
        caller_return_pc: u64,
    ) -> Result<(), crate::VmError> {
        // SAFETY: this dispatch guard owns the live machine activation.
        // Only the independent input queue is mutated during staging.
        let record = unsafe { self.record.as_ref() };
        let active = crate::ActiveFrameRef::from_frame(record);
        let count = active.incoming_argument_count();
        self.stack.stage_call_with(
            active.self_value(),
            record.this_value(),
            record.is_construct().then(|| record.new_target()),
            None,
            |out| {
                out.reserve(count);
                for index in 0..count {
                    out.push(active.incoming_argument(index)?);
                }
                Ok::<_, crate::VmError>(())
            },
        )?;
        if !self.stack.publish_call(request) {
            return Err(crate::VmError::InvalidOperand);
        }
        request.return_destination = record.return_destination;
        request.caller = record.caller;
        request.caller_return_pc = caller_return_pc;
        request.construct_layout = record.construct_layout.get();
        request.construct_receiver = record.construct_receiver.get();
        request.super_origin = record.super_origin;
        let inherited =
            record.header.flags.bits() & crate::native_abi::NativeFrameFlags::DERIVED_CONSTRUCTOR;
        request.header.flags = crate::native_abi::NativeFrameFlags::from_bits(
            request.header.flags.bits()
                | inherited
                | crate::native_abi::NativeFrameFlags::TAIL_CALL,
        );
        Ok(())
    }

    pub(crate) fn complete(&mut self) -> &mut Frame {
        self.stack.complete(self.record.as_ptr())
    }
}

/// View of caller-linked JavaScript activations for one mutator turn.
#[derive(Debug)]
pub struct ActivationStack {
    context: *mut JitCtx,
    inputs: FrameRoots<QueuedInputs>,
    ready: ReadyInputs,
    runtime_root_owner: Option<usize>,
}

/// Mutator-only dispatch state. A handed-off argument span stays rooted
/// until the trampoline copies it, independently of prepared continuations.
#[derive(Debug, Default)]
struct ReadyInputs {
    prepared: bool,
    request: bool,
    span: bool,
}

/// One borrow covers the request and its argument span. The trampoline
/// copies the span before collection or the next staging operation.
#[derive(Debug, Default)]
struct QueuedInputs {
    pending: Option<PreparedCall>,
    request: Option<crate::native_abi::CallRequest>,
    staged: smallvec::SmallVec<[crate::Value; 8]>,
}

/// Where an activation's PC stands when a throw starts unwinding it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ThrowSite {
    /// At the instruction that raised the throw, or that is waiting on the
    /// call that raised it.
    Instruction,
    /// One past the call instruction, or suspension, whose completion raised
    /// it.
    AfterCall,
}

/// Own the dynamic interpreter state outside the collector registration.
/// Restore the enclosing turn before releasing the last shape pins.
struct TurnState<'a> {
    interp: &'a mut Interpreter,
    stack: &'a mut ActivationStack,
    enclosing_context: Option<std::ptr::NonNull<JitCtx>>,
}

impl Drop for TurnState<'_> {
    fn drop(&mut self) {
        self.stack.runtime_root_owner = None;
        self.interp.jit_context = self.enclosing_context;
        self.interp.runtime_turn_depth -= 1;
        if self.interp.runtime_turn_depth == 0 {
            self.interp
                .shape_runtime
                .unpin_turn_shapes(&self.interp.gc_heap);
        }
    }
}

/// Number of caller frames below an execution region.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActivationFloor {
    depth: usize,
}
impl ActivationFloor {
    /// Empty caller region.
    pub const ROOT: Self = Self { depth: 0 };
    /// Number of caller-owned frames.
    pub const fn depth(self) -> usize {
        self.depth
    }
    pub(crate) const fn at_depth(depth: usize) -> Self {
        Self { depth }
    }
}
impl Default for ActivationStack {
    fn default() -> Self {
        Self::new()
    }
}
impl ActivationStack {
    /// Empty activation view; native execution binds its frame cell.
    pub fn new() -> Self {
        Self {
            context: std::ptr::null_mut(),
            inputs: FrameRoots::default(),
            ready: ReadyInputs::default(),
            runtime_root_owner: None,
        }
    }
    pub(crate) fn is_runtime_rooted_by(&self, interp: &Interpreter) -> bool {
        self.runtime_root_owner == Some(interp as *const Interpreter as usize)
    }
    /// # Safety
    /// The fixture owns this stationary context and its chain for the entire view.
    #[cfg(test)]
    pub(crate) unsafe fn bind_fixture(&mut self, context: &mut JitCtx) {
        assert!(self.context.is_null());
        self.context = context;
    }
    pub(crate) fn clear_completion(&mut self) {
        if self.context.is_null() {
            return;
        }
        let current = unsafe { (*self.context).native_frame };
        if let Some(frame) = unsafe { current.as_mut() } {
            let completed = crate::native_abi::NativeFrameFlags::COMPLETED;
            let bits = frame.header.flags.bits() & !completed;
            frame.header.flags = crate::native_abi::NativeFrameFlags::from_bits(bits);
        }
    }
    pub(crate) fn execution_context(&self) -> *mut JitCtx {
        self.context
    }
    pub(crate) fn frame_roots(&self) -> otter_gc::FramePublication {
        self.inputs.publication()
    }

    pub(crate) fn update_pending<R>(
        &mut self,
        f: impl FnOnce(&mut PreparedCall) -> R,
    ) -> Option<R> {
        self.inputs.update(|inputs| inputs.pending.as_mut().map(f))
    }

    #[inline]
    pub(crate) fn has_pending_call(&self) -> bool {
        debug_assert_eq!(
            self.ready.request,
            self.inputs.read(|q| q.request.is_some())
        );
        self.ready.request || self.has_prepared_call()
    }

    #[inline]
    pub(crate) fn has_prepared_call(&self) -> bool {
        debug_assert_eq!(
            self.ready.prepared,
            self.inputs.read(|q| q.pending.is_some())
        );
        self.ready.prepared
    }

    /// Queue an ordinary `[[Call]]` (or `[[Construct]]` when `new_target` is
    /// present) for the trampoline to classify. Nothing about the callee is
    /// inspected here. `arguments` yields already materialized values without
    /// entering the VM or collecting while staging borrows the span.
    pub(crate) fn stage_call(
        &mut self,
        callee: crate::Value,
        receiver: crate::Value,
        new_target: Option<crate::Value>,
        arguments: impl IntoIterator<Item = crate::Value>,
        return_register: Option<u16>,
    ) {
        self.stage_call_with(callee, receiver, new_target, return_register, |staged| {
            staged.extend(arguments);
            Ok::<_, std::convert::Infallible>(())
        })
        .unwrap()
    }

    /// [`Self::stage_call`] whose actual arguments `fill` writes straight
    /// into the staged span, with no intermediate buffer. A failed fill
    /// stages nothing. `fill` only copies already materialized values: it
    /// must not enter the VM or collect while it borrows the staged span.
    pub(crate) fn stage_call_with<E>(
        &mut self,
        callee: crate::Value,
        receiver: crate::Value,
        new_target: Option<crate::Value>,
        return_register: Option<u16>,
        fill: impl FnOnce(&mut smallvec::SmallVec<[crate::Value; 8]>) -> Result<(), E>,
    ) -> Result<(), E> {
        self.publish_call_with(callee, receiver, new_target, return_register, 0, fill)
    }

    #[inline]
    fn publish_call_with<E>(
        &mut self,
        callee: crate::Value,
        receiver: crate::Value,
        new_target: Option<crate::Value>,
        return_register: Option<u16>,
        super_origin: u64,
        fill: impl FnOnce(&mut smallvec::SmallVec<[crate::Value; 8]>) -> Result<(), E>,
    ) -> Result<(), E> {
        assert!(
            !self.has_pending_call(),
            "one pending call per execution boundary"
        );
        self.inputs.update(|inputs| {
            self.ready.span = false;
            inputs.staged.clear();
            if let Err(error) = fill(&mut inputs.staged) {
                inputs.staged.clear();
                return Err(error);
            }
            let request = inputs.request.insert(crate::native_abi::CallRequest::EMPTY);
            request.super_origin = super_origin;
            request.callee = callee;
            request.receiver = receiver;
            if let Some(new_target) = new_target {
                request.new_target = new_target;
                request.header.flags = crate::native_abi::NativeFrameFlags::from_bits(
                    crate::native_abi::NativeFrameFlags::CONSTRUCT,
                );
            }
            request.return_destination = return_register.map_or(u32::MAX, u32::from);
            self.ready.request = true;
            Ok(())
        })
    }

    /// Stage only the actual span of a request a generated caller writes
    /// itself. Returns the span; it stays valid until the next staging.
    /// `arguments` must not enter the VM or collect while yielding values.
    pub(crate) fn stage_arguments(
        &mut self,
        arguments: impl IntoIterator<Item = crate::Value>,
    ) -> Option<(*const crate::Value, u32)> {
        self.inputs.update(|inputs| {
            assert!(
                inputs.request.is_none(),
                "one pending call per execution boundary"
            );
            let staged = &mut inputs.staged;
            staged.clear();
            staged.extend(arguments);
            self.ready.span = !staged.is_empty();
            Some((staged.as_ptr(), u32::try_from(staged.len()).ok()?))
        })
    }

    pub(crate) fn update_request<R>(
        &mut self,
        f: impl FnOnce(&mut crate::native_abi::CallRequest) -> R,
    ) -> Option<R> {
        self.inputs.update(|inputs| inputs.request.as_mut().map(f))
    }

    pub(crate) fn read_request<R>(
        &self,
        f: impl FnOnce(&crate::native_abi::CallRequest) -> R,
    ) -> Option<R> {
        self.inputs.read(|inputs| inputs.request.as_ref().map(f))
    }

    /// Publish the next call directly into the trampoline mailbox. A prepared
    /// continuation stays rooted until entry consumes it. An ordinary request
    /// transfers its values now and retains the span until the trampoline copies it.
    pub(crate) fn publish_call(&mut self, slot: &mut crate::native_abi::CallRequest) -> bool {
        if !self.ready.request {
            return self.inputs.read(|inputs| {
                let Some(call) = &inputs.pending else {
                    return false;
                };
                *slot = call.packet();
                true
            });
        }
        self.inputs.update(|inputs| {
            let Some(request) = inputs.request.as_ref() else {
                return false;
            };
            let Ok(count) = u32::try_from(inputs.staged.len()) else {
                return false;
            };
            *slot = *request;
            inputs.request = None;
            self.ready.request = false;
            self.ready.span = count != 0;
            slot.arguments = inputs.staged.as_ptr();
            slot.argument_count = count;
            true
        })
    }

    #[inline]
    pub(crate) fn clear_staged(&mut self) {
        if self.ready.span {
            self.inputs.update(|inputs| inputs.staged.clear());
            self.ready.span = false;
        }
    }
    pub(crate) fn consume_pending(&mut self) -> crate::prepared_call::ResumeInput {
        self.inputs.update(|inputs| {
            if let Some(mut call) = inputs.pending.take() {
                inputs.pending = call.child.take().map(|child| *child);
                self.ready.prepared = inputs.pending.is_some();
                call.resume
            } else {
                crate::prepared_call::ResumeInput::Normal
            }
        })
    }
    pub(crate) fn take_pending(&mut self) -> Option<PreparedCall> {
        let call = self.inputs.update(|inputs| inputs.pending.take());
        self.ready.prepared = false;
        call
    }
    pub(crate) fn push(&mut self, call: PreparedCall) {
        self.inputs.update(|inputs| {
            assert!(
                inputs.pending.is_none(),
                "one pending call per execution boundary"
            );
            inputs.pending = Some(call);
            self.ready.prepared = true;
        })
    }
    fn top_pointer(&self) -> *mut Frame {
        if self.context.is_null() {
            return std::ptr::null_mut();
        }
        // SAFETY: the execution extent binds a live context and frame chain.
        let mut current = unsafe { (*self.context).native_frame };
        if !current.is_null()
            && unsafe {
                (*current)
                    .header
                    .flags
                    .contains(crate::native_abi::NativeFrameFlags::COMPLETED)
            }
        {
            current = unsafe { (*current).caller_frame() };
        }
        skip_host_frames(current)
    }
    /// A detached allocation needs the initialized logical fields only.
    /// Follow each caller once, without populating depth caches or borrowing
    /// any frame exclusively while the stack is shared.
    pub(crate) fn trace_detached_fields(&self, trace: &mut otter_gc::RootTrace<'_>) {
        let mut current = self.top_pointer();
        // SAFETY: the stack's execution extent keeps the published chain live
        // throughout the pause. The only writable roots here are cells.
        while let Some(frame) = unsafe { current.as_ref() } {
            frame.trace_fields(trace);
            current = skip_host_frames(frame.caller_frame());
        }
    }

    fn frame_pointer(&self, index: usize) -> *mut Frame {
        let mut frame = self.top_pointer();
        while !frame.is_null() {
            let depth = unsafe { Frame::logical_depth(frame) } as usize;
            if depth == index.saturating_add(1) {
                return frame;
            }
            if depth <= index {
                break;
            }
            frame = skip_host_frames(unsafe { (*frame).caller_frame() });
        }
        std::ptr::null_mut()
    }
    /// Total live logical depth in the published chain.
    pub fn len(&self) -> usize {
        let top = self.top_pointer();
        if top.is_null() {
            return 0;
        }
        // SAFETY: the bound chain is live for this execution turn.
        unsafe { Frame::logical_depth(top) as usize }
    }
    /// Whether this view has no live logical activation.
    pub fn is_empty(&self) -> bool {
        self.top_pointer().is_null()
    }
    /// Mark the current activation as logically complete. Physical ownership
    /// and root publication remain with the trampoline until its entry returns.
    pub(crate) fn pop(&mut self) -> Option<&mut Frame> {
        let frame = self.top_pointer();
        (!frame.is_null()).then(|| self.complete(frame))
    }
    /// [`Self::pop`] of the innermost activation the caller already holds.
    fn complete(&mut self, frame: *mut Frame) -> &mut Frame {
        assert_eq!(
            frame,
            unsafe { (*self.context).native_frame },
            "an entry completes only its own activation"
        );
        // SAFETY: the published innermost record is live and mutator-owned.
        let record = unsafe { &mut *frame };
        record.header.flags = crate::native_abi::NativeFrameFlags::from_bits(
            record.header.flags.bits() | crate::native_abi::NativeFrameFlags::COMPLETED,
        );
        record
    }
    /// Innermost live logical frame.
    pub fn last(&self) -> Option<&Frame> {
        unsafe { self.top_pointer().as_ref() }
    }
    /// Mutable innermost live logical frame.
    pub fn last_mut(&mut self) -> Option<&mut Frame> {
        unsafe { self.top_pointer().as_mut() }
    }
    /// Frame at an absolute chain index.
    pub fn get(&self, index: usize) -> Option<&Frame> {
        unsafe { self.frame_pointer(index).as_ref() }
    }
    /// Mutable frame at an absolute chain index.
    pub fn get_mut(&mut self, index: usize) -> Option<&mut Frame> {
        unsafe { self.frame_pointer(index).as_mut() }
    }
    /// Current caller depth marker.
    pub fn floor(&self) -> ActivationFloor {
        ActivationFloor::at_depth(self.len())
    }
    /// Frames above a caller marker.
    pub fn len_above(&self, floor: ActivationFloor) -> usize {
        self.len().saturating_sub(floor.depth)
    }
    /// Whether no logical frame remains above a caller marker.
    pub fn is_at_floor(&self, floor: ActivationFloor) -> bool {
        self.len() <= floor.depth
    }
    /// Iterate the native chain from outermost to innermost.
    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &Frame> {
        (0..self.len()).map(move |index| self.get(index).expect("complete caller chain"))
    }
}

impl RootStorage for QueuedInputs {
    fn mark(&self, visit: &mut dyn FnMut(GcEdge)) {
        let inputs = self;
        if let Some(call) = inputs.pending.as_ref() {
            call.mark(visit);
        }
        if let Some(request) = inputs.request.as_ref() {
            request.callee.visit_gc_edges(visit);
            request.receiver.visit_gc_edges(visit);
            request.new_target.visit_gc_edges(visit);
            request.construct_receiver.visit_gc_edges(visit);
            request.arguments_object.visit_gc_edges(visit);
            request.construct_layout.visit_gc_edges(visit);
            request.derived_this_context.visit_gc_edges(visit);
        }
        for value in inputs.staged.iter() {
            value.visit_gc_edges(visit);
        }
    }

    fn relocate(&mut self, relocator: &mut RootRelocator<'_>) {
        let inputs = self;
        if let Some(call) = inputs.pending.as_mut() {
            call.relocate(relocator);
        }
        if let Some(request) = inputs.request.as_mut() {
            request.callee.relocate_root(relocator);
            request.receiver.relocate_root(relocator);
            request.new_target.relocate_root(relocator);
            request.construct_receiver.relocate_root(relocator);
            request.arguments_object.relocate_root(relocator);
            request.construct_layout.relocate_root(relocator);
            request.derived_this_context.relocate_root(relocator);
        }
        for value in inputs.staged.iter_mut() {
            value.relocate_root(relocator);
        }
    }
}

impl Interpreter {
    /// Run `body` inside one explicit mutator turn rooted by `stack`.
    ///
    /// Only the exact stack registered for this interpreter can create
    /// a [`RuntimeTurn`]. Nested dispatch keeps its caller registered.
    pub(crate) fn with_runtime_turn<R>(
        &mut self,
        stack: &mut ActivationStack,
        body: impl FnOnce(RuntimeTurn<'_>) -> R,
    ) -> R {
        assert!(stack.runtime_root_owner.is_none());
        let enclosing_context = self.jit_context;
        self.runtime_turn_depth += 1;
        stack.runtime_root_owner = Some(std::ptr::from_ref(self) as usize);
        let state = TurnState {
            interp: self,
            stack,
            enclosing_context,
        };
        // SAFETY: a bound context stays live for the entire activation.
        if let Some(context) = unsafe { state.stack.execution_context().as_mut() } {
            if context.native_frame.is_null() {
                context.native_frame = state.interp.jit_innermost_native_frame();
            }
            state.interp.jit_context = Some(std::ptr::NonNull::from(context));
        }
        let roots = state.stack.frame_roots();
        state.interp.with_runtime_roots(|vm| {
            otter_gc::GcHeap::with_frame_roots(
                vm,
                roots,
                |vm| &mut vm.gc_heap,
                |vm| body(RuntimeTurn::from_rooted_parts(vm, state.stack)),
            )
        })
    }
}

impl std::ops::Index<usize> for ActivationStack {
    type Output = Frame;
    fn index(&self, index: usize) -> &Frame {
        self.get(index).expect("live activation index")
    }
}
impl std::ops::IndexMut<usize> for ActivationStack {
    fn index_mut(&mut self, index: usize) -> &mut Frame {
        self.get_mut(index).expect("live activation index")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::panic::{AssertUnwindSafe, catch_unwind};

    #[test]
    fn interpreter_keeps_a_cold_record_alive_before_stack_publication() {
        let mut vm = Interpreter::new().unwrap();
        vm.gc_heap.set_gc_stress(0, false);
        let object =
            crate::object::alloc_fixture_object_with_roots(&mut vm.gc_heap, &mut |_| {}).unwrap();
        let original = object.raw();
        let index = vm.cold_frames.acquire();
        vm.cold_frames.get_mut(index).pending_iterator_next =
            Some(crate::frame_state::PendingIteratorNext {
                pc: 0,
                value_dst: 1,
                done_dst: 2,
                result_reg: 3,
                iterator: crate::Value::object(object),
            });
        vm.with_runtime_roots(|vm| {
            assert!(!vm.gc_heap.has_frame_root_providers());
            vm.gc_heap.collect_minor(otter_gc::EmptyRoots).unwrap();
            let iterator = vm
                .cold_frames
                .get(index)
                .pending_iterator_next
                .as_ref()
                .unwrap()
                .iterator;
            assert_ne!(iterator.as_raw_gc().unwrap(), original);
            vm.cold_frames.release(index);
        })
    }

    #[test]
    fn dispatch_readiness_tracks_handoff_and_span_release() {
        let mut stack = ActivationStack::new();
        let value = crate::Value::undefined();
        for count in [0, 1, 12, 0] {
            stack.stage_call(value, value, None, std::iter::repeat_n(value, count), None);
            assert!(stack.has_pending_call());
            stack.clear_staged();
            let mut packet = crate::native_abi::CallRequest::EMPTY;
            assert!(stack.publish_call(&mut packet));
            assert!(!stack.publish_call(&mut packet));
            assert_eq!(packet.argument_count as usize, count);
            assert!(!stack.has_pending_call());
            assert_eq!(stack.inputs.read(|q| q.staged.len()), count);
            stack.clear_staged();
            assert!(stack.inputs.read(|q| q.staged.is_empty()));
            stack
                .stage_arguments(std::iter::repeat_n(value, count))
                .unwrap();
            assert!(!stack.has_pending_call());
            stack.clear_staged();
            assert!(stack.inputs.read(|q| q.staged.is_empty()));
        }
    }

    #[test]
    fn failed_argument_fill_releases_every_partial_root() {
        let mut stack = ActivationStack::new();
        let value = crate::Value::undefined();
        let result = stack.stage_call_with(value, value, None, None, |staged| {
            staged.extend([value; 12]);
            Err(37)
        });
        assert_eq!(result, Err(37));
        assert!(!stack.has_pending_call());
        assert!(stack.inputs.read(|inputs| inputs.staged.is_empty()));
        stack.stage_call(value, value, None, [value], None);
        let mut packet = crate::native_abi::CallRequest::EMPTY;
        assert!(stack.publish_call(&mut packet));
        assert_eq!(packet.argument_count, 1);
    }

    #[test]
    fn detached_request_and_spilled_arguments_follow_the_same_cell() {
        let mut vm = Interpreter::new().unwrap();
        vm.gc_heap.set_gc_stress(0, false);
        let mut stack = ActivationStack::new();
        let original =
            crate::object::alloc_fixture_object_with_roots(&mut vm.gc_heap, &mut |_| {}).unwrap();
        let value = crate::Value::object(original);
        stack.stage_call(value, value, Some(value), [value; 12], None);
        stack
            .update_request(|request| request.arguments_object = original)
            .unwrap();
        let mut edges = Vec::new();
        stack
            .inputs
            .read(|inputs| inputs.mark(&mut |edge| edges.push(edge)));
        assert_eq!(edges, vec![GcEdge::from_gc(original).unwrap(); 16]);
        vm.with_allocation_roots(&stack, |vm| {
            vm.gc_heap.collect_minor(otter_gc::EmptyRoots).unwrap()
        });
        assert!(!vm.gc_heap.has_frame_root_providers());
        let mut request = crate::native_abi::CallRequest::EMPTY;
        assert!(stack.publish_call(&mut request));
        assert_ne!(request.callee, value);
        assert_eq!(request.receiver, request.callee);
        assert_eq!(
            crate::Value::object(request.arguments_object),
            request.callee
        );
        assert_eq!(request.new_target, request.callee);
        assert_eq!(
            stack.inputs.read(|inputs| inputs.staged.clone()).as_slice(),
            &[request.callee; 12]
        );
    }

    #[test]
    fn nested_turn_unwind_restores_outer_roots_and_depth() {
        let mut vm = Interpreter::new().unwrap();
        vm.gc_heap.set_gc_stress(0, false);
        let mut outer = crate::test_support::FrameChainFixture::new();
        let mut inner = crate::test_support::FrameChainFixture::new();
        let outer_context = std::ptr::NonNull::new(outer.execution_context());
        let inner_context = std::ptr::NonNull::new(inner.execution_context());
        let result = vm.with_runtime_turn(&mut outer, |turn| {
            let (vm, stack) = turn.into_parts();
            let object =
                crate::object::alloc_fixture_object_with_roots(&mut vm.gc_heap, &mut |_| {})
                    .unwrap();
            let original = object.raw();
            stack
                .stage_arguments([crate::Value::object(object)])
                .unwrap();
            let failed = catch_unwind(AssertUnwindSafe(|| {
                vm.with_runtime_turn(&mut inner, |turn| {
                    let (vm, _) = turn.into_parts();
                    assert_eq!(vm.runtime_turn_depth, 2);
                    assert_eq!(vm.jit_context, inner_context);
                    vm.gc_heap.collect_minor(otter_gc::EmptyRoots).unwrap();
                    panic!("nested turn");
                });
            }));
            assert!(failed.is_err());
            assert_eq!(vm.runtime_turn_depth, 1);
            assert_eq!(vm.jit_context, outer_context);
            assert!(stack.is_runtime_rooted_by(vm));
            assert!(!inner.is_runtime_rooted_by(vm));
            assert!(vm.gc_heap.has_extra_roots());
            assert!(vm.gc_heap.has_frame_root_providers());
            let moved = stack
                .inputs
                .read(|inputs| inputs.staged[0])
                .as_raw_gc()
                .unwrap();
            assert_ne!(moved, original);
            vm.gc_heap.collect_minor(otter_gc::EmptyRoots).unwrap();
            assert_ne!(
                stack
                    .inputs
                    .read(|inputs| inputs.staged[0])
                    .as_raw_gc()
                    .unwrap(),
                moved
            );
            Err::<(), _>("early return")
        });
        assert_eq!(result, Err("early return"));
        assert_eq!(vm.runtime_turn_depth, 0);
        assert!(vm.jit_context.is_none());
        assert!(!outer.is_runtime_rooted_by(&vm));
        assert!(!vm.gc_heap.has_extra_roots());
        assert!(!vm.gc_heap.has_frame_root_providers());
    }
}
