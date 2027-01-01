//! Shared invocation and receiver construction for published VM calls.
//!
//! # Contents
//! - Direct register construction and family-owned receiver/prototype setup.
//! - Same-stack synchronous re-entry and reusable lean callback frames.
//!
//! # Invariants
//! - Staged bytecode calls retain their source PC until successful resume.
//!   Register-only completions return to the current dispatch loop.
//!   Tail calls snapshot their actuals before replacing the current frame.
//! - The activation stack owns staging. The trampoline classifies each
//!   callable after the caller has published its continuation.
//! - The published host turn owns native calls, constructors and error
//!   projection. Synchronous native callbacks own their actuals here.
//! - Derived bytecode constructors enter with no receiver and preserve the
//!   caller's stable argument window; their direct `super(...)` dispatch owns
//!   the single prototype lookup and receiver allocation.
//! - The canonical construction packet/frame owns the allocated receiver
//!   and exact family ticket until terminal completion. Constructor layouts
//!   retain no receivers and require no pre-GC observation flush.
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

use crate::activation_stack::ActivationStack;
use crate::runtime_activation::CommittedValueError;
use smallvec::SmallVec;

use crate::{
    CodeBlock, ExecutionContext, Interpreter, NativeCallInfo, NativeCtx, Value, VmError,
    VmPropertyKey,
};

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
    /// Native bodies run over owned inputs on this turn. VM intrinsics and
    /// JavaScript calls enter the trampoline with the caller still published.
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
            && let call = native.call_target(&self.gc_heap)
            && !matches!(
                call,
                crate::native_function::NativeCallTarget::VmIntrinsic(_)
            )
        {
            let realm = self.native_target_realm_global(&native);
            self.record_runtime_native_call()?;
            self.enter_sync_reentry()?;
            let invoke = |vm: &mut Interpreter| {
                vm.with_native_args(this_value, args, |vm, info, args| {
                    let turn = crate::runtime_cx::RuntimeTurn::from_rooted_parts(vm, stack);
                    let mut ctx = NativeCtx::from_runtime_turn(turn, info, context);
                    let result = call.invoke(&mut ctx, args);
                    let (vm, stack) = ctx.cx.into_parts();
                    Ok(result.map_err(|error| {
                        let error = match crate::error_ops::native_error_to_committed_with_stack(
                            vm, stack, context, error,
                        ) {
                            CommittedValueError::JavaScript(error)
                            | CommittedValueError::Fatal(error) => error,
                        };
                        vm.record_throw_site();
                        error
                    }))
                })
            };
            let result = match realm {
                Some(global) => self.with_host_realm_global(global, invoke),
                None => invoke(self),
            };
            self.leave_sync_reentry();
            return result?;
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
