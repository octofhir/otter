//! Call and construct opcode helpers.
//!
//! Call handlers consume verified argument locations, prepare
//! frames, and may immediately invoke native/proxy/constructor paths. Keeping
//! that machinery here lets `lib.rs` stay closer to a dispatch map.
//!
//! # Contents
//! - One noncollecting register/array staging path for ordinary, explicit
//!   receiver, tail, base and derived constructor calls.
//! - Direct register construction and family-owned receiver/prototype setup.
//! - Spread, explicit-`this` and elided arguments forwarding through register calls.
//! - Same-stack synchronous re-entry and reusable lean callback frames.
//!
//! # Invariants
//! - Staged bytecode calls retain their source PC until successful resume.
//!   Register-only completions return to the current dispatch loop.
//!   Tail calls snapshot their actuals before replacing the current frame.
//! - The activation stack owns staging. The trampoline classifies each
//!   callable after the caller has published its continuation.
//! - Constructor dispatch preserves `new.target` and receiver substitution
//!   invariants used by `complete_activation`. Base dispatch roots the prototype lookup
//!   it owns, records whether the receiver used generic `%Object.prototype%`
//!   fallback, and passes that rooted receiver plus provenance through the
//!   native boundary. Constructor arguments remain in their canonical root
//!   slots until that observable lookup and receiver allocation finish.
//! - Derived bytecode constructors enter with no receiver and preserve the
//!   caller's stable argument window; their direct `super(...)` dispatch owns
//!   the single prototype lookup and receiver allocation.
//! - The canonical construction packet/frame owns the allocated receiver
//!   and exact family ticket until terminal completion. Constructor layouts
//!   retain no receivers and require no pre-GC observation flush.
//! - Apply snapshots evaluated operands before list getters. Both method and
//!   materialized arguments publish one call after the final getter succeeds.
//!   The committed method lookup is never replayed.
//! - Generated receiver allocation uses the same VM-planned shape/capacity
//!   contract as the ordinary allocator; a nursery-window miss returns here
//!   while all constructor inputs remain rooted and no effect has started.
//! - Raw native invocation retains its `NativeError` until the published Host
//!   owner projects it once inside the native's creation realm.
//! - Nested calls retain the published caller chain until the trampoline
//!   returns. Native boundary slots are collector-rewritten in place.
//! - A freshly-started generator remains in a moving GC root through observable
//!   `prototype` lookup and publication into the caller.
//! - Every bytecode frame is built with its exact SELF; building a frame
//!   allocates no GC memory, so call-site locals stay current until the frame
//!   is published. The callee reaches its outer bindings through SELF's
//!   context and creates its own contexts in its prologue.
//!
//! # See also
//! - [`crate::Frame`]
//! - [`crate::executable`]

mod constructor;
mod native;

use crate::ValueWindow;
use crate::activation_stack::DispatchFrame;
use crate::feedback::OrdinaryCallTarget;
use crate::interp::OpStep;
use otter_bytecode::{
    Op,
    wordcode::{ArgumentRegisters, CallArguments, CallKind, CallOperands},
};

use crate::activation_stack::ActivationStack;
use crate::runtime_activation::CommittedValueError;
use smallvec::SmallVec;

use crate::{
    CodeBlock, ExecutionContext, Interpreter, NativeCallInfo, NativeCtx, NativeFunction, Value,
    VmError, VmPropertyKey, argument_window::BytecodeArgumentWindow, read_register,
};

/// Run a native body for a published host frame. The frame traces its
/// callee and its actuals, which `args` reads in place; only the call info's
/// copy of the receiver is rooted here.
pub(crate) fn invoke_frame_native_call(
    interp: &mut Interpreter,
    stack: &mut ActivationStack,
    context: crate::runtime_cx::NativeContext<'_>,
    call: crate::native_function::NativeCallTarget,
    this_value: Value,
    args: ValueWindow<'_>,
) -> Result<Value, crate::NativeError> {
    with_frame_native_ctx(interp, stack, context, this_value, |ctx| {
        call.invoke(ctx, args)
    })
}

/// Run `body` on the native view of the current turn that a native call
/// with receiver `this_value` sees, rooted the same way.
pub(crate) fn with_frame_native_ctx<R>(
    interp: &mut Interpreter,
    stack: &mut ActivationStack,
    context: crate::runtime_cx::NativeContext<'_>,
    this_value: Value,
    body: impl FnOnce(&mut NativeCtx<'_>) -> R,
) -> R {
    let call_info = NativeCallInfo::call(this_value);
    // Pushed (not installed) so any outer scope's value/slice roots
    // stay visible to scavenges triggered inside this native.
    interp.with_native_info(call_info, |interp, call_info| {
        debug_assert!(interp.gc_heap.has_frame_root_providers());
        let turn = crate::runtime_cx::RuntimeTurn::from_rooted_parts(interp, stack);
        let mut ctx = NativeCtx::with_native_context(turn, call_info, context);
        body(&mut ctx)
    })
}

impl Interpreter {
    /// Attribute one generated derived-constructor completion boundary.
    pub fn record_jit_derived_construct_result_transition(&mut self) {
        self.jit_runtime_stats.derived_construct_result_transitions = self
            .jit_runtime_stats
            .derived_construct_result_transitions
            .saturating_add(1);
    }

    /// Attribute one generated derived-`this` binding boundary.
    pub fn record_jit_derived_this_bind_transition(&mut self) {
        self.jit_runtime_stats.derived_this_bind_transitions = self
            .jit_runtime_stats
            .derived_this_bind_transitions
            .saturating_add(1);
    }

    /// Attribute one exact-class superclass resolution boundary.
    pub fn record_jit_class_super_resolution_transition(&mut self) {
        self.jit_runtime_stats.class_super_resolution_transitions = self
            .jit_runtime_stats
            .class_super_resolution_transitions
            .saturating_add(1);
    }

    /// Apply the derived-constructor return rules to one generated callee.
    pub fn jit_derived_construct_result(
        &mut self,
        result: Value,
        bound_this: Value,
    ) -> Result<Value, VmError> {
        if result.is_object_type() {
            Ok(result)
        } else if result.is_undefined() {
            if bound_this.is_hole() {
                Err(self.err_this_uninit(
                    "must call super constructor in derived class before accessing 'this' or returning from derived constructor"
                        .to_string()
                        .into(),
                ))
            } else {
                Ok(bound_this)
            }
        } else {
            Err(self.err_type(
                "derived constructors may only return an object or undefined"
                    .to_string()
                    .into(),
            ))
        }
    }

    /// Read the live superclass identity from an exact class-constructor
    /// wrapper. Non-class inputs return the hole sentinel so generated code can
    /// side-exit before any construct effect.
    pub fn jit_class_super_constructor(&self, value: Value) -> Value {
        value
            .as_class_constructor()
            .map_or_else(Value::hole, |class| class.ctor_proto(&self.gc_heap))
    }

    /// Copy a compiler-collected spread argument array into an unpublished
    /// native callee frame without allocation or observable JavaScript work.
    ///
    /// # Safety
    ///
    /// `frame` must name an initialized, exclusively owned [`Frame`]
    /// whose register window remains live for this call. It is deliberately
    /// not published until the generated caller completes this copy.
    pub unsafe fn jit_copy_spread_arguments(
        &self,
        arguments: Value,
        frame: *mut crate::native_abi::Frame,
        parameter_count: u16,
    ) -> bool {
        let Some(array) = arguments.as_array() else {
            return false;
        };
        // SAFETY: upheld by the generated-linkage caller; the view validates
        // the raw frame and window descriptors before exposing scalar writes.
        let Ok(mut frame) = (unsafe { crate::ActiveFrameMut::from_ptr(frame) }) else {
            return false;
        };
        if usize::from(parameter_count) > frame.register_count() {
            return false;
        }
        crate::array::with_elements(array, &self.gc_heap, |elements| {
            for (index, value) in elements
                .iter()
                .take(usize::from(parameter_count))
                .enumerate()
            {
                if frame.write(index as u16, value).is_err() {
                    return false;
                }
            }
            true
        })
    }

    pub(crate) fn bind_bytecode_call_arguments(
        &mut self,
        function: &CodeBlock,
        frame: &mut crate::PreparedCall,
        args: SmallVec<[Value; 8]>,
    ) -> Result<(), VmError> {
        if function.param_count > function.register_count {
            return Err(VmError::InvalidOperand);
        }
        frame.arguments = args;
        Ok(())
    }

    pub(crate) fn invoke_native_construct_rooted(
        &mut self,
        stack: &mut ActivationStack,
        context: crate::runtime_cx::NativeContext<'_>,
        native: NativeFunction,
        this_value: &Value,
        new_target: &Value,
        used_object_prototype_fallback: bool,
        args: ValueWindow<'_>,
    ) -> Result<Value, crate::NativeError> {
        let call = native.call_target(&self.gc_heap);
        let new_target_is_callee = new_target
            .as_native_function()
            .is_some_and(|target| target.ptr_eq(&native));
        let call_info = NativeCallInfo::construct_with_receiver(
            *this_value,
            Some(*new_target),
            used_object_prototype_fallback,
            new_target_is_callee,
        );
        // `this` and `new.target` stay pinned across every collection the
        // constructor triggers; `args` is the published host frame's window,
        // which that frame traces in place.
        self.with_native_info(call_info, |vm, call_info| {
            let turn = crate::runtime_cx::RuntimeTurn::from_rooted_parts(vm, stack);
            let mut ctx = NativeCtx::with_native_context(turn, call_info, context);
            let raw = call.invoke(&mut ctx, args);
            let rooted_this = ctx.this_value().get();
            let (interp, _) = ctx.cx.into_parts();
            let result = raw?;
            // The constructor ran under its own realm. A body-slot exotic it
            // built carries no `[[Prototype]]`, so stamp the realm's
            // intrinsic before the value escapes into another one.
            interp.register_exotic_realm_proto(&result);
            Ok(if result.is_object_type() {
                result
            } else {
                rooted_this
            })
        })
    }

    /// Only a resolved native can complete here. Every JS callee enters the
    /// trampoline with its caller suspended at the original instruction.
    pub(crate) fn dispatch_register_call(
        &mut self,
        activation: &mut DispatchFrame<'_>,
        callee: Value,
        kind: CallKind<Value>,
        dst: u16,
        args: ArgumentRegisters<'_>,
    ) -> Result<OpStep, VmError> {
        let receiver = match kind {
            CallKind::Plain => Some(Value::UNDEFINED),
            CallKind::Method(receiver) => Some(receiver),
            CallKind::Construct | CallKind::Super => None,
        };
        if let Some(receiver) = receiver
            && let Some(native) = callee.as_native_function()
            && self.jit_hook.is_none()
            && self.cpu_profiler.is_none()
            && self.tracer.is_none()
            && !self.work_budget.enforces_on_exceedance()
            && !self.optimizing_tier_policy.has_retraining()
        {
            let depth = activation.depth();
            if let Some(value) = native::probe(
                self,
                native,
                receiver,
                BytecodeArgumentWindow::new(activation.frame(), args),
                depth,
            )? {
                self.record_runtime_native_call()?;
                crate::write_register(activation.frame_mut(), dst, value)?;
                return Ok(OpStep::Next);
            }
        }
        activation.stage_call(callee, kind, dst, args)?;
        Ok(OpStep::Call)
    }

    /// Resolve live values once. Only scalar target evidence can escape
    /// staging. No code here interprets a variadic operand header.
    #[inline]
    pub(crate) fn stage_opcode_call(
        &mut self,
        activation: &mut DispatchFrame<'_>,
        call: CallOperands<'_>,
        feedback: Option<Op>,
    ) -> Result<(OpStep, Option<OrdinaryCallTarget>), VmError> {
        let frame = activation.frame();
        let callee = read_register(frame, call.callee)?;
        let kind = match call.kind {
            CallKind::Plain => CallKind::Plain,
            CallKind::Method(reg) => CallKind::Method(read_register(frame, reg)?),
            CallKind::Construct => CallKind::Construct,
            CallKind::Super => CallKind::Super,
        };
        let target = feedback.and_then(|op| self.opcode_call_target(op, callee, kind));
        let dst = call.dst;
        match call.args {
            CallArguments::Spread(list) => {
                let args = read_register(frame, list)?;
                activation.stage_spread(callee, kind, dst, args, &self.gc_heap)?;
            }
            CallArguments::Tail(args) => {
                if self.can_replace_caller(activation, callee) {
                    activation.stage_tail_call(callee, args)?;
                    self.finish_frame(activation.frame_mut());
                } else {
                    activation.stage_call(callee, CallKind::Plain, dst, args)?;
                }
            }
            CallArguments::Registers(args) => {
                if let CallKind::Method(receiver) = kind
                    && self.stage_forwarding_intrinsic(activation, callee, receiver, args, dst)?
                {
                    return Ok((OpStep::Call, target));
                }
                return Ok((
                    self.dispatch_register_call(activation, callee, kind, dst, args)?,
                    target,
                ));
            }
        }
        Ok((OpStep::Call, target))
    }

    /// §15.10.3 PrepareForTailCall. Constructors and suspension owners must
    /// process the result. A Proxy must also retain its calling realm.
    fn can_replace_caller(&self, activation: &mut DispatchFrame<'_>, callee: Value) -> bool {
        let frame = activation.frame();
        if self.frame_has_suspension_owner(frame) || frame.is_construct() {
            return false;
        }
        if callee.as_proxy().is_none() {
            return true;
        }
        let realm = self.calling_realm(Some(frame));
        let below = activation.depth().checked_sub(2);
        realm == self.calling_realm(below.map(|index| &activation.stack()[index]))
    }

    /// Stage `target(...)` in place of `target.apply(thisArg, argArray)` or
    /// `target.call(thisArg, ...args)` on the realm's intrinsics, when no step
    /// of the intrinsic is observable: `target` is callable and, for `apply`,
    /// `argArray` is nullish or a plain dense array, whose
    /// CreateListFromArrayLike is its elements. The call then takes one
    /// trampoline pass instead of a host frame and a second one. `false`
    /// stages nothing.
    fn stage_forwarding_intrinsic(
        &mut self,
        activation: &mut DispatchFrame<'_>,
        callee: Value,
        target: Value,
        args: ArgumentRegisters<'_>,
        dst: u16,
    ) -> Result<bool, VmError> {
        let Some(native) = callee.as_native_function() else {
            return Ok(false);
        };
        let apply = native.is_vm_intrinsic(
            &self.gc_heap,
            crate::native_function::VmIntrinsicFunction::FunctionPrototypeApply,
        );
        let call = !apply
            && native.is_vm_intrinsic(
                &self.gc_heap,
                crate::native_function::VmIntrinsicFunction::FunctionPrototypeCall,
            );
        if !(apply || call) || !self.is_callable_runtime(&target) {
            return Ok(false);
        }
        let window = BytecodeArgumentWindow::new(activation.frame(), args);
        let this_arg = window.argument(0)?;
        if call {
            activation.stage_call(
                target,
                CallKind::Method(this_arg),
                dst,
                args.without_receiver(),
            )?;
            return Ok(true);
        }
        if args.len() > 2 {
            return Ok(false);
        }
        let array_like = window.argument(1)?;
        if array_like.is_nullish() {
            activation.stage_call(
                target,
                CallKind::Method(this_arg),
                dst,
                ArgumentRegisters::Words(&[]),
            )?;
            return Ok(true);
        }
        let Some(array) = array_like.as_array() else {
            return Ok(false);
        };
        let staged = activation
            .stack()
            .stage_call_with(target, this_arg, None, Some(dst), |out| {
                crate::array::copy_plain_dense(array, &self.gc_heap, out)
                    .then_some(())
                    .ok_or(())
            });
        Ok(staged.is_ok())
    }

    /// Synchronously invoke `callee(args)` with the given `this` and return
    /// its completion, from a host callback with no enclosing turn.
    pub fn run_callable_sync(
        &mut self,
        context: &ExecutionContext,
        callee: &Value,
        this_value: Value,
        args: SmallVec<[Value; 8]>,
    ) -> Result<Value, VmError> {
        let mut activations = ActivationStack::new();
        self.with_runtime_turn(&mut activations, |turn| {
            let (interp, stack) = turn.into_parts();
            interp.run_callable_sync_rooted(stack, Some(context), callee, this_value, args)
        })
    }

    /// Synchronously invoke a callable above the current activation floor.
    ///
    /// The request enters the same classifying trampoline as a bytecode call;
    /// this host callback retains only its own Rust frame while it runs.
    pub(crate) fn run_callable_sync_rooted(
        &mut self,
        stack: &mut ActivationStack,
        context: Option<&ExecutionContext>,
        callee: &Value,
        this_value: Value,
        args: SmallVec<[Value; 8]>,
    ) -> Result<Value, VmError> {
        if !stack.is_runtime_rooted_by(self) {
            return Err(VmError::InvalidOperand);
        }
        if let Some(native) = callee.as_native_function()
            && !matches!(
                native.call_target(&self.gc_heap),
                crate::native_function::NativeCallTarget::VmIntrinsic(_)
            )
        {
            return self.run_native_sync_rooted(stack, context, native, this_value, args);
        }
        if let Some(result) =
            self.call_in_live_execution(stack, context, *callee, this_value, &args)
        {
            return result;
        }
        let source = self.callable_context(context, *callee)?;
        self.enter_sync_reentry()?;
        stack.stage_call(*callee, this_value, None, args, None);
        let result = self.execute_prepared_call(source.as_ref(), stack);
        self.leave_sync_reentry();
        result
    }

    /// [`Self::run_callable_sync_rooted`] inside a running execution: the
    /// call enters `callee` through the JavaScript call ABI on the live
    /// context, as a generated call site does, so a compiled callee's
    /// prologue builds the one frame of the call and nothing is staged,
    /// classified or rebuilt per call. When the innermost record is generated
    /// code (a runtime helper of its), a Host record goes between: it names
    /// no return address into that code, so the generated record keeps its
    /// stamped helper recipe. `None` leaves the call to a fresh execution: no
    /// execution is running, a request mailbox is in flight, or the span is
    /// long.
    fn call_in_live_execution(
        &mut self,
        stack: &mut ActivationStack,
        context: Option<&ExecutionContext>,
        callee: Value,
        this_value: Value,
        args: &[Value],
    ) -> Option<Result<Value, VmError>> {
        let ctx = self.jit_context()?.as_ptr();
        // SAFETY: a set jit_context names the live context of the running
        // execution, which outlives this call.
        let caller = unsafe {
            let frame = (*ctx).native_frame;
            if frame.is_null()
                || (*ctx).pending_call.caller_return_pc != 0
                || args.len() > crate::native_abi::NATIVE_TO_JS_MAX_ARGUMENTS
            {
                return None;
            }
            frame
        };
        if let Err(error) = self.enter_sync_reentry() {
            return Some(Err(error));
        }
        // SAFETY: as above.
        let completion = if unsafe { (*caller).code_object_id } == 0 {
            // SAFETY: as above; the caller's record has no generated code.
            unsafe { enter_from_native(ctx, callee, this_value, args) }
        } else {
            let mut record = crate::native_abi::Frame::new(
                crate::native_abi::VmFrameHeader {
                    function_id: crate::native_abi::HostCallKind::Native as u32,
                    pc: 0,
                    register_count: 0,
                    kind: crate::native_abi::NativeFrameKind::Host,
                    flags: crate::native_abi::NativeFrameFlags::empty(),
                },
                std::ptr::NonNull::<Value>::dangling().as_ptr() as u64,
                callee,
                this_value,
            );
            record.caller = caller as u64;
            // SAFETY: as above; the record stays published, and in place,
            // until the call returns.
            unsafe {
                (*ctx).native_frame = &raw mut record;
                let completion = enter_from_native(ctx, callee, this_value, args);
                (*ctx).native_frame = caller;
                completion
            }
        };
        self.release_prepared_inputs(stack);
        self.leave_sync_reentry();
        Some(self.finish_trampoline(context, completion, || {
            // SAFETY: the execution owns its error slot through this return.
            unsafe { (*ctx).error.as_mut() }.and_then(Option::take)
        }))
    }

    /// [`Self::run_callable_sync_rooted`] of a native body: the body runs
    /// directly over the runtime turn, with no staged request, classifier
    /// pass or host frame. A body that runs JavaScript enters it through the
    /// same turn. The call owns the argument cells until completion.
    fn run_native_sync_rooted(
        &mut self,
        stack: &mut ActivationStack,
        context: Option<&ExecutionContext>,
        native: NativeFunction,
        this_value: Value,
        args: SmallVec<[Value; 8]>,
    ) -> Result<Value, VmError> {
        self.record_runtime_native_call()?;
        self.enter_sync_reentry()?;
        let call = native.call_target(&self.gc_heap);
        let realm_global = self.native_target_realm_global(&native);
        let invoke = |vm: &mut Interpreter| {
            vm.with_native_args(this_value, args, |vm, info, args| {
                let turn = crate::runtime_cx::RuntimeTurn::from_rooted_parts(vm, stack);
                let mut ctx = NativeCtx::from_runtime_turn(turn, info, context);
                let result = call.invoke(&mut ctx, args);
                let (vm, stack) = ctx.cx.into_parts();
                // A failure projects once at this boundary, as a native body's
                // completion does in its host frame.
                Ok(result.map_err(|error| {
                    let error = match crate::error_ops::native_error_to_committed_with_stack(
                        vm, stack, context, error,
                    ) {
                        crate::CommittedValueError::JavaScript(error)
                        | crate::CommittedValueError::Fatal(error) => error,
                    };
                    vm.record_throw_site();
                    error
                }))
            })
        };
        let result = match realm_global {
            Some(global) => self.with_host_realm_global(global, invoke),
            None => invoke(self),
        };
        self.leave_sync_reentry();
        result?
    }

    /// Synchronously construct above the current rooted activation floor.
    pub(crate) fn run_construct_sync_rooted(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        target: &Value,
        new_target: Value,
        args: SmallVec<[Value; 8]>,
        super_origin: u64,
    ) -> Result<Value, VmError> {
        if !stack.is_runtime_rooted_by(self) {
            return Err(VmError::InvalidOperand);
        }
        self.enter_sync_reentry()?;
        stack.stage_call(
            *target,
            Value::undefined(),
            Some((new_target, super_origin)),
            args,
            None,
        );
        let result = self.execute_prepared_call(Some(context), stack);
        self.leave_sync_reentry();
        result
    }

    pub(crate) fn construct_prototype_for_callee(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        callee: &Value,
    ) -> Result<Option<Value>, CommittedValueError> {
        self.with_handle_scope(|vm, scope| {
            let callee = vm.scoped_value(scope, *callee);
            let proto = vm.get_scoped(
                stack,
                Some(context),
                callee,
                &VmPropertyKey::String("prototype"),
            )?;
            // A primitive result requires GetFunctionRealm, which rejects
            // a Proxy revoked during the observable prototype read.
            if !proto.is_object_type()
                && crate::abstract_ops::constructor_target(vm.escape_scoped(callee), &vm.gc_heap)
                    .is_none()
            {
                return Err(CommittedValueError::JavaScript(
                    vm.err_type("Cannot get prototype from a revoked proxy".into()),
                ));
            }
            Ok(proto.is_object_type().then_some(proto))
        })
    }

    /// Stage Function.prototype.apply from either bytecode form. Getters
    /// may collect or reenter before the stack owns the request. Return
    /// the relocated target for the forwarding site's feedback.
    pub(crate) fn stage_apply(
        &mut self,
        activation: &mut DispatchFrame<'_>,
        context: &ExecutionContext,
        target: Value,
        receiver: Value,
        list: Value,
        dst: u16,
    ) -> Result<Value, CommittedValueError> {
        let stack = activation.stack();
        let target = if list.is_nullish() {
            stack.stage_call(target, receiver, None, [], Some(dst));
            target
        } else {
            self.with_handle_scope(|vm, scope| {
                let target = vm.scoped_value(scope, target);
                let receiver = vm.scoped_value(scope, receiver);
                vm.with_array_like(
                    stack,
                    crate::runtime_cx::NativeContext::Exact(Some(context)),
                    list,
                    |vm, stack, values| {
                        let target = vm.escape_scoped(target);
                        stack.stage_call(
                            target,
                            vm.escape_scoped(receiver),
                            None,
                            values,
                            Some(dst),
                        );
                        target
                    },
                )
            })?
        };
        Ok(target)
    }

    /// Handle `Op::CallForwardArguments`: `callee.apply(this_arg, arguments)`
    /// for a body whose every use of `arguments` is such a forward.
    ///
    /// `method` already holds the observable `GetV(callee, "apply")`. When it
    /// is %Function.prototype.apply%, the activation's incoming arguments are
    /// forwarded to `callee` directly — the arguments object is never built.
    /// Any other method value receives the activation's arguments object,
    /// materialized once per frame, exactly as a materialized `arguments`
    /// binding would have supplied it.
    pub(crate) fn stage_forward_arguments(
        &mut self,
        activation: &mut DispatchFrame<'_>,
        context: &ExecutionContext,
        function: &CodeBlock,
        (dst, method_reg, callee_reg, this_reg): (u16, u16, u16, u16),
    ) -> Result<Value, CommittedValueError> {
        use CommittedValueError::{Fatal, JavaScript};
        let read =
            |frame: &DispatchFrame<'_>, reg| read_register(frame.frame(), reg).map_err(Fatal);
        let method = read(activation, method_reg)?;
        let callee = read(activation, callee_reg)?;
        if crate::method_ops::is_function_prototype_intrinsic_value(
            method,
            &self.gc_heap,
            crate::native_function::VmIntrinsicFunction::FunctionPrototypeApply,
        ) {
            if !self.is_callable_runtime(&callee) {
                return Err(JavaScript(VmError::NotCallable));
            }
            let receiver = read(activation, this_reg)?;
            if let Some(existing) = activation.frame().arguments_object() {
                return self.stage_apply(
                    activation,
                    context,
                    callee,
                    receiver,
                    Value::object(existing),
                    dst,
                );
            }
            activation.stage_incoming(self, function, callee, receiver, dst)?;
            return Ok(callee);
        }
        let stack = activation.stack();
        let arguments = self
            .materialize_frame_arguments_object(context, stack, stack.len() - 1)
            .map_err(JavaScript)?;
        let method = read(activation, method_reg)?;
        let receiver = read(activation, callee_reg)?;
        let this_value = read(activation, this_reg)?;
        activation
            .stack()
            .stage_call(method, receiver, None, [this_value, arguments], Some(dst));
        Ok(method)
    }
}

/// Enter `callee` from a native body whose record is the innermost published
/// one, through [`crate::native_abi::call_from_native`]. A callee that
/// retired itself for a tail call it staged returns `Continue`; that call is
/// entered in its place, as a generated caller does.
///
/// # Safety
/// `ctx` is the live context of the running execution; its innermost record
/// has no generated code; `args` obeys the thunk's bound.
unsafe fn enter_from_native(
    ctx: *mut crate::native_abi::JitCtx,
    callee: Value,
    this_value: Value,
    args: &[Value],
) -> crate::native_abi::NativeResultPair {
    use crate::native_abi::NativeFrameFlags;
    // SAFETY: the caller's contract; the span is read before anything
    // collects, and the callee and receiver travel in the call ABI registers.
    let mut completion = unsafe {
        crate::native_abi::call_from_native(
            ctx,
            callee.to_abi_bits(),
            this_value.to_abi_bits(),
            args.len() as u32,
            args.as_ptr(),
        )
    };
    while completion.is_continue() {
        // SAFETY: as above.
        unsafe {
            let request = &mut (*ctx).pending_call;
            let staged = request.header.flags.bits()
                & (NativeFrameFlags::TIER_ENTRY | NativeFrameFlags::TAIL_CALL)
                != 0;
            if request.caller_return_pc == 0 && !staged {
                request.caller = (*ctx).native_frame as u64;
            }
            completion = crate::native_abi::call_trampoline(ctx);
        }
    }
    completion
}
