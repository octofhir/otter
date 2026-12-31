//! Published native frame fixtures for opcode and collector tests.
//!
//! # Contents
//! - Owned tagged buffers and stable frame records for isolated kernels.
//! - A fixture chain exposing the production activation view.
//! - Scoped runtime calls with independently traced register and actual windows.
//! - Native continuation execution for already prepared deopt fixtures.
//!
//! # Invariants
//! Buffers and records are pinned by their boxes. Fixtures never participate
//! in production call dispatch: execution tests enter through the trampoline.
//! A fixture chain publishes exactly the same frame cell and root layout as
//! a generated entry, without retaining a VM register arena.
//!
//! # See also
//! - [`crate::native_abi::Frame`]
//! - [`crate::activation_stack::ActivationStack`]

use crate::{ActivationStack, Frame, Interpreter, Value, VmError, native_abi::JitCtx};

/// Drive an already prepared physical fixture through the real trampoline.
/// The enclosing unit-test owner retains its VM, chain and tagged windows.
pub(crate) fn resume_prepared_frame(
    vm: &mut Interpreter,
    stack: &mut ActivationStack,
    context: &crate::ExecutionContext,
    frame: *mut Frame,
) -> Result<Value, VmError> {
    use crate::native_abi::{CallRequest, NativeResultPair};
    let ctx = stack.execution_context();
    if ctx.is_null() || unsafe { (*ctx).native_frame } != frame {
        return Err(VmError::InvalidOperand);
    }
    let mut thread = vm.trampoline_thread();
    let mut activation = crate::jit::VmRuntimeActivation::new(vm, stack, Some(context));
    thread.runtime_context = std::ptr::from_mut(&mut activation) as u64;
    thread.frame_cell = unsafe { std::ptr::from_mut(&mut (*ctx).native_frame) as u64 };
    let mut error = None;
    // SAFETY: the fixture's rooted turn retains the published frame and context.
    // These stack services stay live until the assembly continuation returns.
    let (previous_thread, previous_error, previous_window) = unsafe {
        let previous = ((*ctx).thread, (*ctx).error, (*ctx).alloc_window);
        (*ctx).thread = &mut thread;
        (*ctx).error = &mut error;
        (*ctx).alloc_window = vm.jit_allocation_window();
        previous
    };
    let result = unsafe {
        (*ctx).pending_call = CallRequest::resume_interpreter();
        (*ctx).completion = NativeResultPair::success(Value::UNDEFINED);
        (*ctx).completion_destination = u32::MAX;
        crate::native_abi::call_trampoline(ctx)
    };
    unsafe {
        (*ctx).thread = previous_thread;
        (*ctx).error = previous_error;
        (*ctx).alloc_window = previous_window;
    }
    vm.finish_trampoline(Some(context), result, || error)
}

/// Complete the call an opcode kernel staged, through the real classifying
/// trampoline, and deliver its value to the caller register it names.
pub(crate) fn complete_staged_call(
    vm: &mut Interpreter,
    stack: &mut ActivationStack,
    context: &crate::ExecutionContext,
) -> Result<(), VmError> {
    let destination = stack
        .take_test_destination()
        .ok_or(VmError::InvalidOperand)?;
    let value = vm.execute_prepared_call(Some(context), stack)?;
    if let Some(register) = destination {
        let top = stack.len().checked_sub(1).ok_or(VmError::InvalidOperand)?;
        crate::write_register(&mut stack[top], register, value)?;
    }
    Ok(())
}

pub(crate) struct FrameFixture {
    frame: Box<Frame>,
    _slots: Option<Box<[Value]>>,
}

impl From<Frame> for FrameFixture {
    fn from(frame: Frame) -> Self {
        Self {
            frame: Box::new(frame),
            _slots: None,
        }
    }
}

impl std::ops::Deref for FrameFixture {
    type Target = Frame;
    fn deref(&self) -> &Frame {
        &self.frame
    }
}
impl std::ops::DerefMut for FrameFixture {
    fn deref_mut(&mut self) -> &mut Frame {
        &mut self.frame
    }
}

impl Interpreter {
    pub(crate) fn test_frame_for_function(
        &mut self,
        function: &otter_bytecode::Function,
    ) -> Result<FrameFixture, VmError> {
        let count = usize::from(function.param_count)
            + usize::from(function.locals)
            + usize::from(function.scratch);
        let mut slots = vec![Value::UNDEFINED; count].into_boxed_slice();
        let frame = Frame::for_function(
            function,
            None,
            Value::function(function.id),
            Value::UNDEFINED,
            crate::RegisterWindow::attached(slots.as_mut_ptr(), count),
        );
        Ok(FrameFixture {
            frame: Box::new(frame),
            _slots: Some(slots),
        })
    }
}

pub(crate) struct FrameChainFixture {
    view: ActivationStack,
    context: Box<JitCtx>,
    frames: Vec<FrameFixture>,
}

impl FrameChainFixture {
    pub(crate) fn new() -> Self {
        let mut context = Box::new(JitCtx {
            thread: std::ptr::null_mut(),
            native_frame: std::ptr::null_mut(),
            error: std::ptr::null_mut(),
            generated_depth_limit: u64::MAX,
            global_this_offset: std::ptr::null(),
            native_stack_limit: 0,
            generated_feedback_clean: 1,
            alloc_window: crate::jit::JitMachineAllocationWindow::disabled(),
            runtime_stats: std::ptr::null_mut(),
            pending_call: crate::native_abi::CallRequest::EMPTY,
            completion: crate::native_abi::NativeResultPair::success(Value::UNDEFINED),
            completion_destination: u32::MAX,
            completion_generation: 0,
        });
        let mut view = ActivationStack::new();
        // SAFETY: the box keeps the context stationary for the fixture's life.
        unsafe { view.bind_fixture(&mut context) };
        Self {
            view,
            context,
            frames: Vec::new(),
        }
    }

    /// Lend one initialized optimizing frame and its register roots for
    /// exactly one runtime turn. The callback must reload movable operands
    /// through the call after every operation that can collect.
    pub(crate) fn with_call(
        vm: &mut Interpreter,
        context: &crate::ExecutionContext,
        function_id: u32,
        pc: u32,
        registers: &mut [Value],
        body: impl FnOnce(&mut crate::RuntimeCall<'_>),
    ) {
        Self::with_actuals(vm, context, function_id, pc, registers, &mut [], body)
    }

    /// Keep the independent actual-argument window published throughout
    /// the call, including collections while deopt recipes materialize.
    pub(crate) fn with_actuals(
        vm: &mut Interpreter,
        context: &crate::ExecutionContext,
        function_id: u32,
        pc: u32,
        registers: &mut [Value],
        actuals: &mut [Value],
        body: impl FnOnce(&mut crate::RuntimeCall<'_>),
    ) {
        use crate::native_abi::{NativeFrameKind, VmFrameHeader};
        use std::ptr::NonNull;

        let mut chain = Self::new();
        let mut frame = Frame::new(
            VmFrameHeader {
                function_id,
                pc,
                register_count: u16::try_from(registers.len()).expect("fixture register count"),
                kind: NativeFrameKind::Optimizing,
                flags: Default::default(),
            },
            registers.as_mut_ptr() as u64,
            Value::function(function_id),
            Value::UNDEFINED,
        );
        if !actuals.is_empty() {
            frame.set_incoming_arguments(
                actuals.as_mut_ptr(),
                u32::try_from(actuals.len()).unwrap(),
            );
        }
        chain.push(frame);
        // A committed operation can re-enter JS. Publish the same services
        // as a native entry before exposing the frame to the runtime.
        let mut thread = vm.trampoline_thread();
        let mut error = None;
        thread.frame_cell = std::ptr::from_mut(&mut chain.context.native_frame) as u64;
        chain.context.error = &mut error;
        chain.context.thread = &mut thread;
        chain.context.alloc_window = vm.jit_allocation_window();
        chain.context.global_this_offset = vm.jit_global_this_offset_addr();
        chain.context.runtime_stats = vm.jit_runtime_stats_mut_ptr();
        chain.context.native_stack_limit =
            vm.jit_native_stack_limit(std::ptr::from_ref(&thread).addr());
        vm.with_runtime_turn(&mut chain, |turn| {
            let (vm, stack) = turn.into_parts();
            let frame = NonNull::from(&mut stack[0]);
            let mut activation = crate::VmRuntimeActivation::new(vm, stack, Some(context));
            thread.runtime_context = std::ptr::from_mut(&mut activation) as u64;
            // SAFETY: this turn owns the VM and the chain publishing the
            // boxed descriptor. The caller lends the entire initialized
            // window until the callback ends. The binding cannot escape.
            let mut call =
                unsafe { crate::RuntimeCall::bind(NonNull::from(&mut activation), frame) }
                    .expect("published runtime fixture");
            body(&mut call);
        });
    }

    pub(crate) fn push(&mut self, frame: impl Into<FrameFixture>) {
        let mut frame = frame.into();
        frame.caller = self.context.native_frame as u64;
        frame.depth.set(self.view.len() as u32 + 1);
        self.context.native_frame = &mut *frame.frame;
        self.view.clear_completion();
        self.frames.push(frame);
    }

    pub(crate) fn pop(&mut self) -> Option<FrameFixture> {
        let frame = self.frames.pop()?;
        self.context.native_frame = frame.caller_frame();
        self.view.clear_completion();
        Some(frame)
    }
}

impl std::ops::Deref for FrameChainFixture {
    type Target = ActivationStack;
    fn deref(&self) -> &ActivationStack {
        &self.view
    }
}
impl std::ops::DerefMut for FrameChainFixture {
    fn deref_mut(&mut self) -> &mut ActivationStack {
        &mut self.view
    }
}

impl std::fmt::Debug for FrameChainFixture {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("FrameChainFixture")
            .field("depth", &self.view.len())
            .finish()
    }
}
