//! Host bodies and activation preparation for the classifying call trampoline.
//!
//! # Contents
//! - [`host_call_entry`] runs a [`NativeFrameKind::Host`] frame: native bodies,
//!   proxy traps, objects with an internal native `[[Call]]`, and the call
//!   errors the trampoline selected.
//! - [native] owns native admission, receiver preparation and forwarding.
//! - [`prepare_activation`] converts a sloppy primitive receiver or creates a
//!   base constructor's receiver on an already published bytecode frame.
//!   The original receiver, ticket and this are installed together before
//!   the suspended caller receives source feedback.
//! - [`derived_construct_result`] applies the derived-constructor return rule
//!   when a generated body returned a non-object.
//! - [`promote_entered_function`] runs the optimizing promotion policy for a
//!   generation whose canonical source work reached its absolute target.
//!
//! # Invariants
//! The trampoline classified the callee; these bodies dispatch only on the
//! host kind it wrote into `header.function_id`. Every input is a traced slot
//! of the published frame and is re-read after each allocation or reentry.
//! The host turn borrows the initialized argument cells once. A zero count
//! permits a null ABI base; it becomes an empty slice without dereferencing it.
//! A host body that must run JavaScript next stores the child's callee,
//! receiver and actuals in the request, records its resumption state in
//! `header.pc` and returns `Continue`; it never executes a bytecode callee
//! itself. The host or queue roots each child span until it is copied by the
//! trampoline before any allocation. A native body receives the source owner
//! of its innermost JavaScript caller (GetActiveScriptOrModule), never a
//! different chunk the activation was entered through. Native bodies and
//! semantic Host errors project once while the source/root and creation realm
//! remain published; failed materialization returns the exact error behind a
//! final Fatal pair.
//!
//! # See also
//! - [`crate::native_abi::call_trampoline`] for classification and linkage.
//! - [`super::call_dispatch`] for the interpreter entry on the same stack.

mod native;
use crate::native_abi::CommittedValueError;
use crate::{
    ActivationStack, ExecutionContext, Interpreter, Value, VmError,
    native_abi::{
        CallRequest, Frame, HOST_FRAME_REGISTER_COUNT, HostCallKind, JitCtx, NativeFrameFlags,
        NativeFrameKind, NativeResultDomain, NativeResultPair, NativeResultStatus,
    },
};
use smallvec::SmallVec;
use std::borrow::Cow;
use std::cell::Cell;

/// Resumption states stored in a host frame's `header.pc`.
const HOST_START: u32 = 0;
/// A child call's completion is the host body's own completion.
const HOST_FORWARD_CHILD: u32 = 1;
/// A proxy `construct` trap returned; its result must be an object.
const HOST_PROXY_CONSTRUCT_RESULT: u32 = 2;

/// The target stays in the first actual slot from before GetMethod through
/// child entry. Two private roots retain the handler and the loaded trap.
const TRAP_ARITY: usize = 3;
const PROXY_TARGET_REGISTER: usize = 0;
const PROXY_HANDLER_REGISTER: usize = TRAP_ARITY;
const PROXY_TRAP_REGISTER: usize = TRAP_ARITY + 1;
const _: () = assert!(PROXY_TRAP_REGISTER < HOST_FRAME_REGISTER_COUNT as usize);

/// One step of a host body.
enum HostStep {
    /// The body completed in the one execution result domain.
    Complete(NativeResultPair),
    /// `ctx.pending_call` holds a child request; resume afterwards.
    Child,
}

struct HostTurn<'a> {
    vm: &'a mut Interpreter,
    stack: &'a mut ActivationStack,
    context: Option<&'a ExecutionContext>,
    frame: *mut Frame,
    // The trampoline keeps this span published until the host entry returns.
    actuals: &'a [Cell<Value>],
}

impl HostTurn<'_> {
    fn frame(&self) -> &Frame {
        // SAFETY: the trampoline keeps this frame published for the entry.
        unsafe { &*self.frame }
    }

    fn frame_mut(&mut self) -> &mut Frame {
        // SAFETY: the trampoline keeps this frame published for the entry and
        // no other reference to it is live across this short borrow.
        unsafe { &mut *self.frame }
    }

    fn register(&self, index: usize) -> Value {
        self.frame()
            .registers
            .get(index)
            .unwrap_or(Value::UNDEFINED)
    }

    fn set_register(&mut self, index: usize, value: Value) {
        let _ = self.frame_mut().registers.set(index, value);
    }

    fn is_construct(&self) -> bool {
        self.frame()
            .header
            .flags
            .contains(NativeFrameFlags::CONSTRUCT)
    }
}

/// §9.4.1 GetActiveScriptOrModule for a native body, resolved when the body
/// first asks: the source owner of the innermost JavaScript activation below
/// its host frame. Built-in frames carry no script, so intermediate Host
/// frames are skipped; a generated caller names the inlined function at its
/// exact return anchor. A caller the admitted context already owns, or the
/// only context of a host-entered activation, keeps the admitted context.
pub(crate) struct CallerContext<'a> {
    admitted: Option<&'a ExecutionContext>,
    frame: *mut Frame,
    /// A foreign caller stays live for this host turn, even when nested
    /// execution displaces its entry. None selects the admitted context.
    resolved: std::cell::OnceCell<Option<ExecutionContext>>,
}

impl Interpreter {
    /// Only source identity is invariant across invocations at this return
    /// anchor. An admitted context can change even at the same stack address.
    fn caller_source_at_return(&self, code_object_id: u32, return_pc: u64, outer: u32) -> u32 {
        if let Some((code, pc, source)) = self.caller_source_cache.get()
            && code == code_object_id
            && pc == return_pc
        {
            return source;
        }
        let source = self
            .jit_code_registry
            .return_pc_record(u64::from(code_object_id), return_pc)
            .and_then(|record| record.inline_frames.last().map(|inline| inline.function_id))
            .unwrap_or(outer);
        self.caller_source_cache
            .set(Some((code_object_id, return_pc, source)));
        source
    }
}

impl<'a> CallerContext<'a> {
    fn new(turn: &HostTurn<'a>) -> Self {
        Self::of_host_frame(turn.context, turn.frame)
    }

    /// The caller context of a native running in the published Host record
    /// `frame`, such as the exit record of a direct native entry.
    pub(crate) fn of_host_frame(admitted: Option<&'a ExecutionContext>, frame: *mut Frame) -> Self {
        Self {
            admitted,
            frame,
            resolved: std::cell::OnceCell::new(),
        }
    }

    /// The source owner, or the admitted context.
    pub(crate) fn get(&self, vm: &Interpreter) -> Option<&ExecutionContext> {
        self.resolved
            .get_or_init(|| self.resolve(vm))
            .as_ref()
            .or(self.admitted)
    }

    fn resolve(&self, vm: &Interpreter) -> Option<ExecutionContext> {
        let mut child = self.frame;
        loop {
            // SAFETY: the host frame stays published for the whole native
            // body, and every published record stays live and linked to its
            // caller meanwhile.
            let callee = unsafe { &*child };
            let caller = callee.caller_frame();
            // SAFETY: as above; a null caller ends the published chain.
            let frame = unsafe { caller.as_ref() }?;
            if frame.header.kind == NativeFrameKind::Host {
                child = caller;
                continue;
            }
            // SAFETY: as above; the callee stays anchored at its machine frame.
            let return_pc = unsafe { callee.return_pc_into_caller() };
            let source = if frame.code_object_id == 0 || return_pc == 0 {
                frame.header.function_id
            } else {
                vm.caller_source_at_return(
                    frame.code_object_id,
                    return_pc,
                    frame.header.function_id,
                )
            };
            return match vm.entry_owner(self.admitted, source).ok()? {
                Cow::Borrowed(_) => None,
                Cow::Owned(owner) => Some(owner),
            };
        }
    }
}

/// Bind the trampoline-published activation for one host/prepare entry.
fn with_turn(
    ctx: *mut JitCtx,
    body: impl FnOnce(&mut HostTurn<'_>, &mut JitCtx) -> Result<HostStep, CommittedValueError>,
) -> NativeResultPair {
    // SAFETY: the trampoline retains this context, its services and its frame.
    let ctx = unsafe { &mut *ctx };
    let Some(activation) = ctx.checked_activation().copied() else {
        return NativeResultPair::fatal_internal();
    };
    let (Some(vm), Some(stack)) = (unsafe { activation.vm.as_mut() }, unsafe {
        activation.stack.as_mut()
    }) else {
        return NativeResultPair::fatal_internal();
    };
    let frame = ctx.native_frame;
    if frame.is_null() {
        return NativeResultPair::fatal_internal();
    }
    // SAFETY: this entry owns the published descriptor. Its initialized
    // arguments remain live through the callback, including on reentry.
    let (base, count) = unsafe { ((*frame).actuals, (*frame).argument_count as usize) };
    let actuals = if count == 0 {
        &[][..]
    } else {
        if base.is_null() || !base.is_aligned() {
            return NativeResultPair::fatal_internal();
        }
        // SAFETY: the trampoline supplies count initialized tagged words.
        // Overlapping argument and register windows share Cell storage.
        unsafe { std::slice::from_raw_parts(base.cast::<Cell<Value>>(), count) }
    };
    let mut turn = HostTurn {
        actuals,
        vm,
        stack,
        context: unsafe { activation.context.as_ref() },
        frame,
    };
    let result = body(&mut turn, ctx);
    match result {
        Ok(HostStep::Complete(pair)) => pair,
        Ok(HostStep::Child) => NativeResultPair::continue_execution(),
        Err(error) => finish_vm_error(turn.vm, turn.stack, turn.context, ctx, error),
    }
}

/// Complete a semantic failure in its actual published owner.
/// Host bodies are completed call extents: an allocation failure here cannot
/// return to an earlier child/projection phase. JavaScript activation preparation
/// retains direct-source OOM materialization and its canonical catch handling.
fn finish_vm_error(
    vm: &mut Interpreter,
    stack: &ActivationStack,
    context: Option<&ExecutionContext>,
    ctx: &mut JitCtx,
    error: CommittedValueError,
) -> NativeResultPair {
    // The producer owns the disposition: local source semantics materialize
    // once; a completed child or pure admission failure is already terminal.
    let projected = match error {
        CommittedValueError::JavaScript(error) => {
            vm.vm_error_to_throwable_with_stack_roots(context, stack, &error)
        }
        CommittedValueError::Fatal(error) => Err(error),
    };
    // A terminal failure is reported with the frames it left, as a throw is.
    vm.record_throw_site();
    finish_projection(vm, ctx, projected)
}

/// Commit a projection while the exact published source and realm are live.
/// A failed Error allocation is already the final failure, so no caller may
/// send its `Fatal` result through JavaScript materialization again.
fn finish_projection(
    vm: &mut Interpreter,
    ctx: &mut JitCtx,
    projected: Result<Value, VmError>,
) -> NativeResultPair {
    match projected {
        Ok(exception) => NativeResultPair::throw_value(exception),
        Err(error) => {
            let _ = vm.take_pending_uncaught_throw();
            if let Some(slot) = unsafe { ctx.error.as_mut() } {
                *slot = Some(error);
            }
            NativeResultPair::fatal_internal()
        }
    }
}

/// A native body's result as one completion; a failure projects through
/// `context` while the native's frame is still published.
pub(super) fn finish_native_pair(
    vm: &mut Interpreter,
    stack: &ActivationStack,
    context: Option<&ExecutionContext>,
    ctx: &mut JitCtx,
    result: Result<Value, crate::NativeError>,
) -> NativeResultPair {
    match result {
        Ok(value) => NativeResultPair::success(value),
        Err(error) => {
            let projected =
                crate::error_ops::native_error_to_throwable_with_stack(vm, stack, context, error);
            // A terminal failure is reported with the frames it left, as a
            // throw is; an imported failure already carries its own.
            vm.record_throw_site();
            finish_projection(vm, ctx, projected)
        }
    }
}

/// An admission failure of a native call (its work budget): terminal, never
/// materialized as a JavaScript error.
#[cold]
#[inline(never)]
pub(super) fn finish_fatal(
    vm: &mut Interpreter,
    ctx: &mut JitCtx,
    error: VmError,
) -> NativeResultPair {
    vm.record_throw_site();
    finish_projection(vm, ctx, Err(error))
}

/// Publish exactly one child of a suspended host. Only a transparent
/// proxy construction passes new.target and the original super call on.
/// The actuals belong to the host frame or to the rooted staging queue.
fn request_child(
    ctx: &mut JitCtx,
    turn: &mut HostTurn<'_>,
    callee: Value,
    receiver: Value,
    new_target: Option<Value>,
    (arguments, argument_count): (*const Value, u32),
    resume: u32,
) -> HostStep {
    let mut request = CallRequest {
        callee,
        receiver,
        arguments,
        argument_count,
        ..CallRequest::EMPTY
    };
    let frame = turn.frame_mut();
    if let Some(target) = new_target {
        request.new_target = target;
        request.header.flags = NativeFrameFlags::from_bits(NativeFrameFlags::CONSTRUCT);
        request.super_origin = std::mem::take(&mut frame.super_origin);
    }
    ctx.pending_call = request;
    frame.header.pc = resume;
    HostStep::Child
}

/// Run one trampoline-selected host frame.
pub(crate) extern "C" fn host_call_entry(ctx: *mut JitCtx) -> NativeResultPair {
    // SAFETY: the trampoline retains this context and its published frame.
    let (completion, state) = unsafe {
        let ctx = &mut *ctx;
        let completion = ctx.completion;
        ctx.completion = NativeResultPair::success(Value::UNDEFINED);
        ctx.completion_destination = u32::MAX;
        (completion, (*ctx.native_frame).header.pc)
    };
    if state != HOST_START {
        return match completion.validate(NativeResultDomain::Execution) {
            Some(NativeResultStatus::Success) if state == HOST_PROXY_CONSTRUCT_RESULT => {
                if completion.payload_value().is_object_type() {
                    completion
                } else {
                    with_turn(ctx, |turn, _| {
                        Err(CommittedValueError::JavaScript(
                            turn.vm.err_type(
                                "Proxy construct trap returned non-object"
                                    .to_string()
                                    .into(),
                            ),
                        ))
                    })
                }
            }
            Some(
                NativeResultStatus::Success
                | NativeResultStatus::Throw
                | NativeResultStatus::Fatal
                | NativeResultStatus::StackOverflow,
            ) => completion,
            _ => NativeResultPair::fatal_internal(),
        };
    }
    with_turn(ctx, |turn, ctx| {
        let kind = HostCallKind::from_code(turn.frame().header.function_id)
            .ok_or(VmError::InvalidOperand)
            .map_err(CommittedValueError::Fatal)?;
        match kind {
            HostCallKind::Native => {
                let native = turn
                    .frame()
                    .self_value()
                    .as_native_function()
                    .ok_or(CommittedValueError::Fatal(VmError::InvalidOperand))?;
                if turn.is_construct() && !native.is_constructable(&turn.vm.gc_heap) {
                    return Err(CommittedValueError::JavaScript(VmError::NotCallable));
                }
                native::enter(turn, ctx, native)
            }
            HostCallKind::Other => {
                // Ordinary objects have independent [[Call]] and [[Construct]]
                // slots. The slot itself authorizes entry.
                let callee = turn.frame().self_value();
                let native = if turn.is_construct() {
                    callee.native_for_construct(&turn.vm.gc_heap)
                } else {
                    callee.native_for_call(&turn.vm.gc_heap)
                }
                .ok_or(CommittedValueError::JavaScript(VmError::NotCallable))?;
                native::enter(turn, ctx, native)
            }
            HostCallKind::Proxy => proxy_entry(turn, ctx),
            HostCallKind::ClassCall => Err(CommittedValueError::JavaScript(
                turn.vm.err_type(
                    "Class constructor cannot be invoked without 'new'"
                        .to_string()
                        .into(),
                ),
            )),
            HostCallKind::NotConstructor => Err(CommittedValueError::JavaScript(
                turn.vm
                    .err_type("function is not a constructor".to_string().into()),
            )),
        }
    })
}

/// §10.5.12 `[[Call]]` and §10.5.13 `[[Construct]]` of a proxy.
fn proxy_entry(turn: &mut HostTurn<'_>, ctx: &mut JitCtx) -> Result<HostStep, CommittedValueError> {
    let context = turn.context;
    let construct = turn.is_construct();
    let proxy = turn
        .frame()
        .self_value()
        .as_proxy()
        .ok_or(VmError::InvalidOperand)
        .map_err(CommittedValueError::Fatal)?;
    let admitted = if construct {
        crate::abstract_ops::is_constructor(
            &turn.frame().self_value(),
            context
                .ok_or(VmError::InvalidOperand)
                .map_err(CommittedValueError::Fatal)?,
            &turn.vm.gc_heap,
        )
    } else {
        proxy.is_callable(&turn.vm.gc_heap)
    };
    if !admitted {
        return Err(CommittedValueError::JavaScript(VmError::NotCallable));
    }
    if proxy.is_revoked(&turn.vm.gc_heap) {
        let message = if construct {
            "Cannot perform 'construct' on a revoked proxy"
        } else {
            "Cannot perform 'apply' on a proxy that has been revoked"
        };
        return Err(CommittedValueError::JavaScript(
            turn.vm.err_type(message.to_string().into()),
        ));
    }
    // [[ProxyTarget]] is captured before the observable GetMethod; a getter
    // may revoke the proxy, and both outcomes use this captured target.
    let target = proxy.target(&turn.vm.gc_heap);
    let handler = proxy.handler(&turn.vm.gc_heap);
    turn.set_register(PROXY_TARGET_REGISTER, target);
    turn.set_register(PROXY_HANDLER_REGISTER, handler);
    let trap_key = crate::VmPropertyKey::String(if construct { "construct" } else { "apply" });
    let trap = turn.vm.get_value(turn.stack, context, handler, &trap_key)?;
    if trap.is_nullish() {
        return Ok(request_child(
            ctx,
            turn,
            turn.register(PROXY_TARGET_REGISTER),
            turn.frame().this_value(),
            construct.then(|| turn.frame().new_target()),
            (turn.actuals.as_ptr().cast(), turn.frame().argument_count),
            HOST_FORWARD_CHILD,
        ));
    }
    if !turn.vm.is_callable_runtime(&trap) {
        let message = if construct {
            "Proxy construct trap is not callable"
        } else {
            "Proxy apply trap is not callable"
        };
        return Err(CommittedValueError::JavaScript(
            turn.vm.err_type(message.to_string().into()),
        ));
    }
    turn.set_register(PROXY_TRAP_REGISTER, trap);
    let argv = turn
        .vm
        .alloc_stack_array(
            turn.stack,
            turn.actuals
                .iter()
                .map(Cell::get)
                .collect::<SmallVec<[Value; 8]>>(),
        )
        .map_err(CommittedValueError::JavaScript)?;
    let (second, third, resume) = if construct {
        (
            Value::array(argv),
            turn.frame().new_target(),
            HOST_PROXY_CONSTRUCT_RESULT,
        )
    } else {
        (
            turn.frame().this_value(),
            Value::array(argv),
            HOST_FORWARD_CHILD,
        )
    };
    turn.set_register(1, second);
    turn.set_register(2, third);
    let arguments = turn.frame().registers.cells()[..TRAP_ARITY].as_ptr().cast();
    Ok(request_child(
        ctx,
        turn,
        turn.register(PROXY_TRAP_REGISTER),
        turn.register(PROXY_HANDLER_REGISTER),
        None,
        (arguments, TRAP_ARITY as u32),
        resume,
    ))
}

/// Convert a sloppy receiver or create a base constructor's receiver on the
/// published bytecode frame, before its body runs.
pub extern "C" fn prepare_activation(ctx: *mut JitCtx) -> NativeResultPair {
    with_turn(ctx, |turn, _| {
        let function_id = turn.frame().header.function_id;
        if turn.is_construct() {
            if !turn.frame().construct_layout.get().is_null() {
                return Err(CommittedValueError::Fatal(VmError::InvalidOperand));
            }
            turn.vm
                .record_runtime_construct_call()
                .map_err(CommittedValueError::Fatal)?;
            let callee = turn.frame().self_value();
            let new_target = turn.frame().new_target();
            let allocated = turn.vm.prepare_base_construct_receiver(
                turn.stack,
                turn.context,
                function_id,
                callee,
                new_target,
            )?;
            // Reload the published frame after any getter or collection.
            // Its ticket, original receiver and this precede source feedback.
            let receiver = allocated.publish(turn.frame_mut());
            turn.vm
                .note_published_constructor_receiver(turn.context, turn.frame(), receiver)
                .map_err(CommittedValueError::Fatal)?;
            return Ok(HostStep::Complete(NativeResultPair::success(
                Value::UNDEFINED,
            )));
        }
        // The entry flags already selected sloppy conversion. The frame
        // carries the callable's realm key even for a forwarded lazy body.
        let receiver = turn.frame().this_value();
        let receiver = turn
            .vm
            .convert_sloppy_receiver(function_id, turn.stack, receiver)
            .map_err(CommittedValueError::JavaScript)?;
        turn.frame_mut().set_this_value(receiver);
        Ok(HostStep::Complete(NativeResultPair::success(
            Value::UNDEFINED,
        )))
    })
}

/// Promote the function of the published frame, whose selected generation
/// reached its source-work target before this entry.
///
/// Compilation runs no JavaScript; the published frame roots every value of
/// the pending activation. A promoted body publishes through the function's
/// permanent entry cell, so this activation keeps its selected generation and
/// every later entry, from any caller, takes the new one.
///
/// # Safety
/// `ctx` must be the live context of the running compiled entry, with the
/// entering frame published.
pub unsafe extern "C" fn promote_entered_function(ctx: *mut JitCtx) -> NativeResultPair {
    // SAFETY: the call entry retains this context and its published frame.
    let ctx = unsafe { &mut *ctx };
    let Some(activation) = ctx.checked_activation().copied() else {
        return NativeResultPair::success(Value::UNDEFINED);
    };
    // SAFETY: the activation's services are live for the whole entry.
    // SAFETY: the call entry published this frame before the call.
    let function_id = unsafe { (*ctx.native_frame).header.function_id };
    let Some(vm) = (unsafe { activation.vm.as_mut() }) else {
        return NativeResultPair::fatal_internal();
    };
    // SAFETY: the activation retains its admitted source until promotion returns.
    let Some(context) = (unsafe { activation.owner_context(vm, function_id) }) else {
        return NativeResultPair::fatal_internal();
    };
    vm.promote_entered_function(&context, function_id);
    NativeResultPair::success(Value::UNDEFINED)
}

/// §10.2.2 step 10–12 for a generated derived constructor whose body returned
/// a non-object.
pub extern "C" fn derived_construct_result(ctx: *mut JitCtx, value: u64) -> NativeResultPair {
    let value = Value::from_abi_bits(value);
    with_turn(ctx, |turn, _| {
        let this_value = turn.frame().this_value();
        turn.vm
            .jit_derived_construct_result(value, this_value)
            .map(|value| HostStep::Complete(NativeResultPair::success(value)))
            .map_err(CommittedValueError::JavaScript)
    })
}
