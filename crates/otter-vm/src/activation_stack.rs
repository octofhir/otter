//! Non-owning view of the common native JavaScript frame chain.
//!
//! # Contents
//! - [`ActivationStack`] indexes caller-linked frames published by execution.
//! - [`DispatchFrame`] lends one published frame or its stack, never both.
//! - [`trampoline`] lends the physical frame for one interpreter turn.
//! - A FIFO queue owns continuation inputs in caller-to-callee order.
//! - A restored parent hands off to the next queued child before dispatch.
//! - Queued call ownership and runtime-turn root publication.
//! - Register calls share bound arguments between the native probe and handoff.
//! - Restored bodies keep their entry images in the prepared queue.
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
//! Outside a turn, allocation publishes only the detached input queue. Native
//! execution binds its frame chain after the runtime turn starts.
//! The stable heap publication identifies its owner even if the VM moves.
//! Queue ownership transfers at physical entry. A contiguous argument span
//! stays rooted in the suspended caller, including a caller earlier in the
//! same continuation chain. The queue owns all other inputs.
//! No borrowed address enters the queue. Only final mailbox publication
//! resolves coordinates, before the trampoline copies the span. Tail
//! transfers must own their actuals because they retire the caller.
//! Published continuations are traced and consumed in insertion order.
//! Only an empty queue may lend its allocation to a new reconstruction.
//! Marking borrows queued inputs read-only. Evacuation borrows them
//! exclusively; staging cannot collect while it fills the argument span.
//! Forwarded incoming windows and lazy tail entries copy into that span directly.
//!
//! # See also
//! - [`crate::native_abi::call_trampoline`] for stack storage and dispatch.
//! - [`crate::prepared_call`] for inputs before publication.

use std::collections::VecDeque;
mod entry;
mod trampoline;
pub(crate) use trampoline::{Delivery, Transfer, interpreter_entry};

use crate::{
    Interpreter, PreparedCall, Value, ValueWindow, VmError,
    native_abi::{CallRequest, Frame, JitCtx, NativeFrameFlags},
    runtime_cx::RuntimeTurn,
};
use otter_gc::{GcEdge, GcStore, RootRelocator};
use otter_gc::{RootBuffer, RootStorage};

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

use otter_bytecode::wordcode::{ArgumentRegisters, CallKind, RegisterSpan};

/// One trampoline-owned activation, borrowed for a dispatch run. A nested
/// entry can collect or change logical depth, but cannot free this record.
/// Stack access and frame access both borrow the same guard, so no reference
/// to the record can survive a call through the stack.
pub(crate) struct DispatchFrame<'a> {
    stack: &'a mut ActivationStack,
    record: std::ptr::NonNull<Frame>,
}

impl<'a> DispatchFrame<'a> {
    /// Borrow the top live JavaScript activation for a runtime instruction.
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

    /// A collecting VM operation must use slot-scoped access to the live
    /// record. The trampoline keeps both windows published for this loan.
    pub(crate) fn active_mut(&mut self) -> Result<crate::ActiveFrameMut<'_>, VmError> {
        // SAFETY: this guard exclusively owns the stationary activation.
        // No reference to a frame field survives a collecting operation.
        unsafe { crate::ActiveFrameMut::from_ptr(self.record.as_ptr()) }
            .map_err(|_| VmError::InvalidOperand)
    }

    /// The published frame and the queue are disjoint. Only noncollecting
    /// staging may use both at once.
    fn frame_and_inputs(&mut self) -> (&Frame, &mut RootBuffer<QueuedInputs>) {
        // SAFETY: the record remains anchored for the dispatch borrow. The
        // queue owns no part of its frame or registers.
        (unsafe { self.record.as_ref() }, &mut self.stack.inputs)
    }

    /// Capture the return destination and constructor provenance before
    /// binding operands. A super call retains the original frame pointer.
    fn request(&self, callee: Value, kind: CallKind<Value>, dst: u16) -> StagedCall {
        let (receiver, construct) = match kind {
            CallKind::Plain => (Value::UNDEFINED, None),
            CallKind::Method(this) => (this, None),
            CallKind::Construct => (Value::UNDEFINED, Some((callee, 0))),
            CallKind::Super => {
                let inherited = self.frame().new_target();
                let target = if inherited.is_undefined() {
                    callee
                } else {
                    inherited
                };
                (
                    Value::UNDEFINED,
                    Some((target, self.record.as_ptr() as u64)),
                )
            }
        };
        StagedCall {
            callee,
            receiver,
            construct,
            return_register: Some(dst),
            arguments: ArgumentSource::Staged,
        }
    }

    /// Bind each operand once. A probe can only do noncollecting work.
    /// On refusal the exact same actuals enter the trampoline. The queue
    /// retains coordinates for a suspended caller and owns scattered values.
    #[inline]
    pub(crate) fn call_registers(
        &mut self,
        callee: Value,
        kind: CallKind<Value>,
        dst: u16,
        args: ArgumentRegisters<'_>,
        probe: impl FnOnce(ValueWindow<'_>) -> Result<Option<Value>, VmError>,
    ) -> Result<Option<Value>, VmError> {
        let mut call = self.request(callee, kind, dst);
        let (frame, queue) = self.frame_and_inputs();
        queue.update(|inputs| {
            let values = match inputs.bind_registers(frame, args)? {
                Some((span, actuals)) => {
                    call.arguments = ArgumentSource::Caller(span);
                    actuals
                }
                None => ValueWindow::from_slice(&inputs.staged),
            };
            match probe(values) {
                Ok(None) => {
                    inputs.call = Some(call);
                    Ok(None)
                }
                result => {
                    inputs.staged.clear();
                    result
                }
            }
        })
    }

    /// Accessors and forwarded targets are already committed to a call.
    pub(crate) fn stage_call(
        &mut self,
        callee: Value,
        kind: CallKind<Value>,
        dst: u16,
        args: ArgumentRegisters<'_>,
    ) -> Result<(), VmError> {
        self.call_registers(callee, kind, dst, args, |_| Ok(None))
            .map(drop)
    }

    /// A tail transfer replaces its own machine frame. Capture the actuals
    /// even when the source registers happen to be adjacent.
    pub(crate) fn stage_tail_call(
        &mut self,
        callee: Value,
        args: ArgumentRegisters<'_>,
    ) -> Result<(), VmError> {
        let (frame, queue) = self.frame_and_inputs();
        queue.update(|inputs| {
            if let Some((_, borrowed)) = inputs.bind_registers(frame, args)? {
                inputs.staged.extend(borrowed);
            }
            inputs.call = Some(StagedCall {
                callee,
                receiver: Value::UNDEFINED,
                construct: None,
                return_register: None,
                arguments: ArgumentSource::Tail,
            });
            Ok(())
        })
    }

    pub(crate) fn stage_spread(
        &mut self,
        callee: Value,
        kind: CallKind<Value>,
        dst: u16,
        arguments: Value,
        heap: &otter_gc::GcHeap,
    ) -> Result<(), VmError> {
        let array = arguments.as_array().ok_or(VmError::TypeMismatch)?;
        let call = self.request(callee, kind, dst);
        self.stack.inputs.update(|inputs| {
            let out = inputs.begin_call();
            crate::array::with_elements(array, heap, |elements| out.extend(elements.iter()));
            inputs.call = Some(call);
        });
        Ok(())
    }

    /// Forward each supplied argument directly into the staged request.
    pub(crate) fn stage_incoming(
        &mut self,
        vm: &Interpreter,
        function: &crate::CodeBlock,
        callee: Value,
        receiver: Value,
        dst: u16,
    ) -> Result<(), crate::runtime_activation::CommittedValueError> {
        let call = self.request(callee, CallKind::Method(receiver), dst);
        let (frame, queue) = self.frame_and_inputs();
        let active = crate::ActiveFrameRef::from_frame(frame);
        queue.update(|inputs| {
            let out = inputs.begin_call();
            Interpreter::forward_actuals(function, &active, out, |storage| {
                vm.live_argument_binding(storage, |reg| active.read(reg))
                    .map_err(crate::CommittedValueError::JavaScript)
            })
            .inspect_err(|_| out.clear())?;
            inputs.call = Some(call);
            Ok(())
        })
    }

    pub(crate) fn complete(&mut self) -> &mut Frame {
        self.stack.complete(self.record.as_ptr())
    }

    /// The current frame already roots every input. Copy only the actuals
    /// that must survive replacement, then fill the mailbox directly.
    fn lazy_tail(&mut self) -> Result<CallRequest, VmError> {
        let (frame, queue) = self.frame_and_inputs();
        let active = crate::ActiveFrameRef::from_frame(frame);
        let (arguments, argument_count) = queue.update(|inputs| {
            debug_assert!(inputs.call.is_none());
            let out = &mut inputs.staged;
            out.clear();
            active
                .append_actuals(0..active.incoming_argument_count(), out)
                .inspect_err(|_| out.clear())?;
            Ok::<_, VmError>((
                out.as_ptr(),
                u32::try_from(out.len()).map_err(|_| VmError::InvalidOperand)?,
            ))
        })?;
        let mut request = CallRequest {
            callee: frame.self_value(),
            receiver: frame.this_value(),
            arguments,
            argument_count,
            construct_layout: frame.construct_layout.get(),
            construct_receiver: frame.construct_receiver.get(),
            super_origin: frame.super_origin,
            ..CallRequest::EMPTY
        };
        if frame.is_construct() {
            request.new_target = frame.new_target();
        }
        request.header.flags = NativeFrameFlags::from_bits(
            frame.header.flags.bits()
                & (NativeFrameFlags::CONSTRUCT | NativeFrameFlags::DERIVED_CONSTRUCTOR),
        );
        inherit_caller(&mut request, frame);
        Ok(request)
    }
}

/// Both tail transfers replace a still-published frame. No return address
/// or native caller pointer is retained in the queue.
fn inherit_caller(request: &mut CallRequest, frame: &Frame) {
    request.return_destination = frame.return_destination;
    request.caller = frame.caller;
    // SAFETY: the retiring record remains anchored until trampoline handoff.
    request.caller_return_pc = unsafe { frame.return_pc_into_caller() };
    request.header.flags = request.header.flags.with(NativeFrameFlags::TAIL_CALL);
}

/// View of caller-linked JavaScript activations for one mutator turn.
#[derive(Debug)]
pub struct ActivationStack {
    context: *mut JitCtx,
    inputs: RootBuffer<QueuedInputs>,
    runtime_root_owner: Option<std::ptr::NonNull<crate::interp::NativeFrames>>,
}

/// A caller span describes the frame that staged a non-tail request and
/// remains suspended until its result arrives. A gathered span belongs to
/// the queue and is released when the child has copied its input.
#[derive(Clone, Copy, Debug)]
enum ArgumentSource {
    Staged,
    Caller(RegisterSpan),
    /// Gathered actuals whose caller will be replaced before the callee runs.
    Tail,
}

/// Dynamic call inputs. The trampoline chooses the entry and frame shape.
/// No register pointer or machine return address survives a collection here.
#[derive(Debug)]
struct StagedCall {
    callee: Value,
    receiver: Value,
    /// Construct only, with the live super frame address or zero.
    construct: Option<(Value, u64)>,
    return_register: Option<u16>,
    arguments: ArgumentSource,
}

#[derive(Debug, Default)]
struct QueuedInputs {
    pending: VecDeque<PreparedCall>,
    call: Option<StagedCall>,
    staged: smallvec::SmallVec<[Value; 8]>,
}

impl QueuedInputs {
    fn begin_call(&mut self) -> &mut smallvec::SmallVec<[Value; 8]> {
        assert!(
            self.call.is_none() && self.pending.is_empty(),
            "one pending call per execution boundary"
        );
        self.staged.clear();
        &mut self.staged
    }

    /// Borrow a verified interval, or gather scattered registers directly
    /// into their final storage. A bad operand leaves no partial GC roots.
    fn bind_registers<'a>(
        &mut self,
        frame: &'a Frame,
        args: ArgumentRegisters<'_>,
    ) -> Result<Option<(RegisterSpan, ValueWindow<'a>)>, VmError> {
        let cells = frame.registers.cells();
        let out = self.begin_call();
        match args {
            ArgumentRegisters::Consecutive(span) => {
                let actuals = cells.get(span.range()).ok_or(VmError::InvalidOperand)?;
                Ok(Some((span, ValueWindow::from_cells(actuals))))
            }
            ArgumentRegisters::Words(words) => {
                out.reserve(words.len());
                for &reg in words {
                    let Some(value) = cells.get(reg as usize) else {
                        out.clear();
                        return Err(VmError::InvalidOperand);
                    };
                    out.push(value.get());
                }
                Ok(None)
            }
        }
    }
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
        self.interp.replace_jit_context(self.enclosing_context);
        self.interp.runtime_turn_depth -= 1;
        if self.interp.runtime_turn_depth == 0 {
            self.interp
                .shape_runtime
                .unpin_turn_shapes(&self.interp.gc_heap);
        }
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
            inputs: RootBuffer::default(),
            runtime_root_owner: None,
        }
    }
    pub(crate) fn is_runtime_rooted_by(&self, interp: &Interpreter) -> bool {
        self.runtime_root_owner == Some(std::ptr::NonNull::from(interp.native_frames()))
    }
    /// # Safety
    /// The fixture owns this stationary context and its chain for the entire view.
    #[cfg(test)]
    pub(crate) unsafe fn bind_fixture(&mut self, context: &mut JitCtx) {
        assert!(self.context.is_null());
        self.context = context;
    }
    #[cfg(test)]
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
    pub(crate) fn frame_roots(&self) -> otter_gc::RootPublication {
        self.inputs.publication()
    }

    #[inline]
    pub(crate) fn has_pending_call(&self) -> bool {
        self.inputs
            .read(|q| q.call.is_some() || !q.pending.is_empty())
    }

    /// Queue an ordinary `[[Call]]` (or `[[Construct]]` when a target and origin are
    /// present) for the trampoline to classify. Nothing about the callee is
    /// inspected here. `arguments` yields already materialized values without
    /// entering the VM or collecting while staging borrows the span.
    pub(crate) fn stage_call(
        &mut self,
        callee: crate::Value,
        receiver: crate::Value,
        construct: Option<(Value, u64)>,
        arguments: impl IntoIterator<Item = crate::Value>,
        return_register: Option<u16>,
    ) {
        self.inputs.update(|inputs| {
            inputs.begin_call().extend(arguments);
            inputs.call = Some(StagedCall {
                callee,
                receiver,
                construct,
                return_register,
                arguments: ArgumentSource::Staged,
            });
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
                inputs.call.is_none(),
                "one pending call per execution boundary"
            );
            let staged = &mut inputs.staged;
            staged.clear();
            staged.extend(arguments);
            Some((staged.as_ptr(), u32::try_from(staged.len()).ok()?))
        })
    }

    #[cfg(test)]
    pub(crate) fn staged_argument_for_test(&self, index: usize) -> crate::Value {
        self.inputs.read(|inputs| {
            if let Some(ArgumentSource::Caller(span)) =
                inputs.call.as_ref().map(|call| call.arguments)
            {
                self.last()
                    .unwrap()
                    .registers
                    .cells()
                    .get(span.range())
                    .unwrap()[index]
                    .get()
            } else {
                inputs.staged[index]
            }
        })
    }

    #[cfg(test)]
    pub(crate) fn take_test_destination(&mut self) -> Option<Option<u16>> {
        self.inputs
            .update(|q| Some(q.call.as_mut()?.return_register.take()))
    }

    pub(crate) fn staged_target(&self) -> Option<(Value, Value)> {
        self.inputs
            .read(|q| q.call.as_ref().map(|call| (call.callee, call.receiver)))
    }

    /// Create the sole machine packet at handoff. Prepared images stay
    /// rooted until entry. A dynamic call relinquishes its bindings here,
    /// retaining gathered actuals until the trampoline has copied them.
    pub(crate) fn take_call(&mut self) -> Option<CallRequest> {
        let context = self.context;
        self.inputs.update(|inputs| {
            let Some(call) = inputs.call.as_ref() else {
                return inputs.pending.front().map(PreparedCall::packet);
            };
            let caller = || {
                // SAFETY: only the queue is borrowed mutably. The published
                // record is stationary until the trampoline resumes.
                unsafe { Self::published_top(context).as_ref() }
            };
            let (arguments, argument_count) = match call.arguments {
                ArgumentSource::Caller(span) => {
                    let cells = caller()?.registers.cells().get(span.range())?;
                    (cells.as_ptr().cast::<Value>(), cells.len() as u32)
                }
                ArgumentSource::Staged | ArgumentSource::Tail => (
                    inputs.staged.as_ptr(),
                    u32::try_from(inputs.staged.len()).ok()?,
                ),
            };
            let mut request = CallRequest {
                callee: call.callee,
                receiver: call.receiver,
                arguments,
                argument_count,
                return_destination: call.return_register.map_or(u32::MAX, u32::from),
                ..CallRequest::EMPTY
            };
            if let Some((target, origin)) = call.construct {
                request.super_origin = origin;
                request.new_target = target;
                request.header.flags = request.header.flags.with(NativeFrameFlags::CONSTRUCT);
            }
            if matches!(call.arguments, ArgumentSource::Tail) {
                inherit_caller(&mut request, caller()?);
            }
            inputs.call = None;
            Some(request)
        })
    }

    /// A new physical frame consumes its own image. A restored caller
    /// with another image behind it must enter that child first. A rejected
    /// call can still own unclaimed inputs, which its caller releases.
    pub(crate) fn enter_frame(
        &mut self,
        delivery: &Delivery,
    ) -> (Option<crate::prepared_call::ResumeInput>, bool) {
        self.inputs.update(|inputs| {
            if inputs.call.is_none() {
                inputs.staged.clear();
            }
            let input = match delivery {
                Delivery::New => inputs.pending.pop_front().map(|call| call.resume),
                Delivery::Resume => None,
                _ => return (None, false),
            };
            let waiting = !inputs.pending.is_empty();
            debug_assert!(
                !waiting
                    || matches!(
                        input,
                        None | Some(crate::prepared_call::ResumeInput::Restored)
                    )
            );
            (input, waiting)
        })
    }

    #[cfg(test)]
    pub(crate) fn take_pending(&mut self) -> Option<PreparedCall> {
        self.inputs.update(|q| q.pending.pop_front())
    }

    pub(crate) fn push(&mut self, call: PreparedCall) {
        self.inputs.update(|q| {
            assert!(
                q.pending.is_empty(),
                "one pending call per execution boundary"
            );
            q.pending.push_back(call);
        });
    }

    /// Reuse the empty queue. Build outermost first without entering the VM.
    pub(crate) fn prepare_chain(&mut self, count: usize) -> VecDeque<PreparedCall> {
        let mut chain = self.inputs.update(|q| {
            assert!(
                q.pending.is_empty(),
                "reconstruction requires an empty queue"
            );
            std::mem::take(&mut q.pending)
        });
        chain.reserve(count);
        chain
    }

    pub(crate) fn publish_chain(&mut self, chain: VecDeque<PreparedCall>) {
        self.inputs.update(|q| {
            assert!(
                q.pending.is_empty(),
                "one pending chain per execution boundary"
            );
            q.pending = chain;
        });
    }

    fn top_pointer(&self) -> *mut Frame {
        Self::published_top(self.context)
    }

    fn published_top(context: *mut JitCtx) -> *mut Frame {
        if context.is_null() {
            return std::ptr::null_mut();
        }
        // SAFETY: the execution extent binds a live context and frame chain.
        let mut current = unsafe { (*context).native_frame };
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
    /// Fixture stacks can retire a frame without running an interpreter turn.
    #[cfg(test)]
    pub(crate) fn pop(&mut self) -> Option<&mut Frame> {
        let frame = self.top_pointer();
        (!frame.is_null()).then(|| self.complete(frame))
    }
    /// Mark the current activation as logically complete. Physical ownership
    /// and root publication remain with the trampoline until its entry returns.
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
    /// Walk logical callers from the current frame in a single pass.
    /// The shared stack borrow keeps every link stable throughout the walk.
    pub(crate) fn frames_from_top(&self) -> impl Iterator<Item = &Frame> {
        std::iter::successors(self.last(), |frame| {
            // SAFETY: the caller link is null or points at another live
            // activation in the same published chain. Host frames are transparent.
            unsafe { skip_host_frames(frame.caller_frame()).as_ref() }
        })
    }
}

impl RootStorage for QueuedInputs {
    fn mark(&self, visit: &mut dyn FnMut(GcEdge)) {
        let inputs = self;
        for call in &inputs.pending {
            call.mark(visit);
        }
        if let Some(call) = &inputs.call {
            call.callee.visit_gc_edges(visit);
            call.receiver.visit_gc_edges(visit);
            if let Some((target, _)) = &call.construct {
                target.visit_gc_edges(visit);
            }
        }
        for value in inputs.staged.iter() {
            value.visit_gc_edges(visit);
        }
    }

    fn relocate(&mut self, relocator: &mut RootRelocator<'_>) {
        let inputs = self;
        for call in &mut inputs.pending {
            call.relocate(relocator);
        }
        if let Some(call) = &mut inputs.call {
            call.callee.relocate_root(relocator);
            call.receiver.relocate_root(relocator);
            if let Some((target, _)) = &mut call.construct {
                target.relocate_root(relocator);
            }
        }
        for value in inputs.staged.iter_mut() {
            value.relocate_root(relocator);
        }
    }
}

impl Interpreter {
    /// Release the unentered suffix in one queue borrow. The native frame
    /// owns the cold record of any input already claimed by the trampoline.
    pub(crate) fn release_prepared_inputs(&mut self, stack: &mut ActivationStack) {
        stack.inputs.update(|inputs| {
            for call in inputs.pending.drain(..) {
                if let Some(index) = call.cold {
                    self.cold_frames_mut().release(index);
                }
            }
        });
    }

    /// An active turn already traces the native chain and the input queue.
    /// Otherwise the queue is the sole owner of staged inputs. Publishing
    /// its storage keeps the detached stack itself out of the collector.
    #[inline]
    pub(crate) fn with_allocation_roots<R>(
        &mut self,
        stack: &ActivationStack,
        body: impl FnOnce(&mut Self) -> R,
    ) -> R {
        if stack.is_runtime_rooted_by(self) {
            return body(self);
        }
        assert!(
            stack.runtime_root_owner.is_none(),
            "foreign activation stack"
        );
        // Only fixtures can own a native chain before entering a turn.
        #[cfg(test)]
        if let Some(context) = std::ptr::NonNull::new(stack.context) {
            return self.with_fixture_roots(stack, context, body);
        }
        debug_assert!(stack.context.is_null());
        otter_gc::GcHeap::with_frame_roots(self, stack.frame_roots(), |vm| &mut vm.gc_heap, body)
    }

    /// Give isolated opcode fixtures the regular native walk, including
    /// registers and incoming arguments. Unwind restores the enclosing view.
    #[cfg(test)]
    fn with_fixture_roots<R>(
        &mut self,
        stack: &ActivationStack,
        context: std::ptr::NonNull<JitCtx>,
        body: impl FnOnce(&mut Self) -> R,
    ) -> R {
        struct Restore<'a>(&'a mut Interpreter, Option<std::ptr::NonNull<JitCtx>>);
        impl Drop for Restore<'_> {
            fn drop(&mut self) {
                self.0.replace_jit_context(self.1);
            }
        }
        assert!(self.jit_context() == Some(context) || !self.jit_has_native_frames());
        let previous = self.replace_jit_context(Some(context));
        let restore = Restore(self, previous);
        otter_gc::GcHeap::with_frame_roots(
            restore.0,
            stack.frame_roots(),
            |vm| &mut vm.gc_heap,
            body,
        )
    }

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
        let enclosing_context = self.jit_context();
        self.runtime_turn_depth += 1;
        stack.runtime_root_owner = Some(std::ptr::NonNull::from(self.native_frames()));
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
            state
                .interp
                .replace_jit_context(Some(std::ptr::NonNull::from(context)));
        }
        let roots = state.stack.frame_roots();
        otter_gc::GcHeap::with_frame_roots(
            state.interp,
            roots,
            |vm| &mut vm.gc_heap,
            |vm| body(RuntimeTurn::from_rooted_parts(vm, state.stack)),
        )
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
    fn cold_record_moves_without_stack_or_interpreter_publication() {
        let mut vm = Interpreter::new().unwrap();
        vm.gc_heap.set_gc_stress(0, false);
        let object =
            crate::object::alloc_fixture_object_with_roots(&mut vm.gc_heap, &mut |_| {}).unwrap();
        let original = object.raw();
        let index = vm.cold_frames_mut().acquire();
        vm.cold_frames_mut().get_mut(index).protocol =
            Some(crate::frame_state::PendingProtocol::IteratorNext {
                done_dst: 1,
                iterator: crate::Value::object(object),
            });
        assert!(!vm.gc_heap.has_extra_roots());
        assert!(!vm.gc_heap.has_frame_root_providers());
        vm.gc_heap.collect_minor(otter_gc::EmptyRoots).unwrap();
        let Some(crate::frame_state::PendingProtocol::IteratorNext { iterator, .. }) =
            vm.cold_frames().get(index).protocol
        else {
            panic!("missing iterator root")
        };
        assert_ne!(iterator.as_raw_gc().unwrap(), original);
        vm.cold_frames_mut().release(index);
    }

    #[test]
    fn dispatch_readiness_tracks_handoff_and_span_release() {
        let mut stack = ActivationStack::new();
        let value = crate::Value::undefined();
        for count in [0, 1, 12, 0] {
            stack.stage_call(value, value, None, std::iter::repeat_n(value, count), None);
            assert!(stack.has_pending_call());
            stack.enter_frame(&super::Delivery::Resume);
            let packet = stack.take_call().unwrap();
            assert!(stack.take_call().is_none());
            assert_eq!(packet.argument_count as usize, count);
            assert!(!stack.has_pending_call());
            assert_eq!(stack.inputs.read(|q| q.staged.len()), count);
            stack.enter_frame(&super::Delivery::Resume);
            assert!(stack.inputs.read(|q| q.staged.is_empty()));
            stack
                .stage_arguments(std::iter::repeat_n(value, count))
                .unwrap();
            assert!(!stack.has_pending_call());
            stack.enter_frame(&super::Delivery::Resume);
            assert!(stack.inputs.read(|q| q.staged.is_empty()));
        }
    }

    #[test]
    fn detached_request_and_spilled_arguments_follow_the_same_cell() {
        let mut vm = Interpreter::new().unwrap();
        vm.gc_heap.set_gc_stress(0, false);
        let mut stack = ActivationStack::new();
        let original =
            crate::object::alloc_fixture_object_with_roots(&mut vm.gc_heap, &mut |_| {}).unwrap();
        let value = crate::Value::object(original);
        stack.stage_call(value, value, Some((value, 0)), [value; 12], None);
        let mut edges = Vec::new();
        stack
            .inputs
            .read(|inputs| inputs.mark(&mut |edge| edges.push(edge)));
        assert_eq!(edges, vec![GcEdge::from_gc(original).unwrap(); 15]);
        vm.with_allocation_roots(&stack, |vm| {
            assert!(!vm.gc_heap.has_extra_roots());
            assert!(vm.gc_heap.has_frame_root_providers());
            vm.gc_heap.collect_minor(otter_gc::EmptyRoots).unwrap()
        });
        assert!(!vm.gc_heap.has_frame_root_providers());
        let request = stack.take_call().unwrap();
        assert_ne!(request.callee, value);
        assert_eq!(request.receiver, request.callee);
        assert!(request.arguments_object.is_null());
        assert!(
            request
                .header
                .flags
                .contains(crate::native_abi::NativeFrameFlags::CONSTRUCT)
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
                    assert_eq!(vm.jit_context(), inner_context);
                    vm.gc_heap.collect_minor(otter_gc::EmptyRoots).unwrap();
                    panic!("nested turn");
                });
            }));
            assert!(failed.is_err());
            assert_eq!(vm.runtime_turn_depth, 1);
            assert_eq!(vm.jit_context(), outer_context);
            assert!(stack.is_runtime_rooted_by(vm));
            assert!(!inner.is_runtime_rooted_by(vm));
            assert!(!vm.gc_heap.has_extra_roots());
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
        assert!(vm.jit_context().is_none());
        assert!(!outer.is_runtime_rooted_by(&vm));
        assert!(!vm.gc_heap.has_extra_roots());
        assert!(!vm.gc_heap.has_frame_root_providers());
    }
}
