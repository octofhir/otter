//! The interpreter's single machine entry and continuation mailbox.
//!
//! # Contents
//! [Delivery] names the event that starts this turn. [Transfer] describes
//! what assembly must do after interpreter borrows have ended.
//! Child completions are decoded here, including the side slot for overflow.
//! Only a new physical frame can claim an image from the restoration queue.
//! A restored parent enters its queued child before sourcing its own body.
//!
//! # Invariants
//! The physical record remains published until the trampoline returns,
//! even when logical completion has hidden it from the top of the stack.
//! No borrow of the context or its mailbox spans guest execution. The
//! interpreter sees only the guarded frame and an owned delivery.
//! Every successful bytecode child return has a register destination.
//! Host completions and returns to Rust use their own entry boundaries.
//!
//! # See also
//! [crate::interp::call_dispatch] implements the safe interpreter turn.
//! [crate::native_abi::call_trampoline] owns the machine stack and tags.

use super::DispatchFrame;
use crate::{
    Interpreter, Value, VmError,
    native_abi::{
        CallRequest, JitCtx, NEW_FRAME_DESTINATION, NativeFrameFlags, NativeResultDomain,
        NativeResultPair, NativeResultStatus, RESUME_FRAME_DESTINATION,
        TIER_COMPLETION_DESTINATION,
    },
    prepared_call::ResumeInput,
};
use std::ptr::NonNull;

pub(crate) enum Delivery {
    Invoke,
    Resume {
        waiting: bool,
    },
    SuspendedThrow(Value),
    Discarded,
    Returned {
        destination: u16,
        value: Value,
    },
    Thrown(Value),
    Fatal(NativeResultPair),
    Invalid,
    Overflow(VmError),
    Tier {
        generation: u32,
        result: NativeResultPair,
    },
}

pub(crate) enum Transfer {
    Complete(NativeResultPair),
    Call,
    LazyTail,
    Tier(usize),
    DepthLimit,
}

impl Delivery {
    fn child(tag: u32, result: NativeResultPair, overflow: impl FnOnce() -> VmError) -> Self {
        match result.validate(NativeResultDomain::Execution) {
            Some(NativeResultStatus::Success) if tag == u32::MAX => Self::Discarded,
            Some(NativeResultStatus::Success) => match u16::try_from(tag) {
                Ok(destination) => Self::Returned {
                    destination,
                    value: result.payload_value(),
                },
                Err(_) => Self::Invalid,
            },
            Some(NativeResultStatus::Throw) => Self::Thrown(result.payload_value()),
            Some(NativeResultStatus::Fatal) => Self::Fatal(result),
            Some(NativeResultStatus::StackOverflow) => Self::Overflow(overflow()),
            _ => Self::Invalid,
        }
    }
}

impl DispatchFrame<'_> {
    /// Claim only the current image. The machine has copied its register
    /// window and actuals. No collecting operation separates removal from
    /// publication of the cold record or delivery of a suspended throw.
    fn claim_image(&mut self, vm: &mut Interpreter) -> Delivery {
        let (cold, delivery) = self.stack.inputs.update(|inputs| {
            inputs.release_arguments();
            let Some(call) = inputs.pending.pop_front() else {
                return (None, Delivery::Invoke);
            };
            let delivery = match call.resume {
                ResumeInput::Restored => Delivery::Resume {
                    waiting: !inputs.pending.is_empty(),
                },
                ResumeInput::Call { .. } => Delivery::Invoke,
                ResumeInput::Throw(value) => Delivery::SuspendedThrow(value),
            };
            debug_assert!(inputs.pending.is_empty() || matches!(delivery, Delivery::Resume { .. }));
            (call.cold, delivery)
        });
        if let Some(cold) = cold {
            debug_assert!(self.frame().cold.is_none());
            self.frame_mut().cold = Some(vm.cold_frames_mut().attach(cold));
        }
        delivery
    }
}

/// Called by the machine trampoline with its current published activation.
pub(crate) extern "C" fn interpreter_entry(ptr: *mut JitCtx) -> NativeResultPair {
    // SAFETY: the context and entry services are stationary for this turn.
    // Release the context borrow before reborrowing either service.
    let Some(ctx) = (unsafe { ptr.as_mut() }) else {
        return NativeResultPair::fatal_internal();
    };
    let (Some(activation), Some(record)) = (
        ctx.checked_activation().copied(),
        NonNull::new(ctx.native_frame),
    ) else {
        return NativeResultPair::fatal_internal();
    };
    let tag = std::mem::replace(&mut ctx.completion_destination, u32::MAX);
    let result = std::mem::replace(
        &mut ctx.completion,
        NativeResultPair::success(Value::UNDEFINED),
    );
    let generation = std::mem::take(&mut ctx.completion_generation);
    let limit = ctx.generated_depth_limit;
    let error_slot = ctx.error;
    // SAFETY: the activation lends exclusive VM and stack access and an
    // independent immutable source context until this entry returns.
    let (Some(vm), Some(stack), admitted) = (unsafe {
        (
            activation.vm.as_mut(),
            activation.stack.as_mut(),
            activation.context.as_ref(),
        )
    }) else {
        return NativeResultPair::fatal_internal();
    };
    if stack.execution_context() != ptr {
        return NativeResultPair::fatal_internal();
    }
    let mut active = DispatchFrame { stack, record };
    let depth = active.depth();
    let outcome = if tag == NEW_FRAME_DESTINATION && depth as u64 > limit {
        active
            .stack
            .inputs
            .update(super::QueuedInputs::release_arguments);
        Ok(Transfer::DepthLimit)
    } else {
        let delivery = if tag == NEW_FRAME_DESTINATION {
            active.claim_image(vm)
        } else {
            let waiting = active.stack.inputs.update(|inputs| {
                inputs.release_arguments();
                tag == RESUME_FRAME_DESTINATION && !inputs.pending.is_empty()
            });
            match tag {
                RESUME_FRAME_DESTINATION => Delivery::Resume { waiting },
                TIER_COMPLETION_DESTINATION => Delivery::Tier { generation, result },
                _ => Delivery::child(tag, result, || {
                    // SAFETY: the trampoline retains the optional error slot until return.
                    unsafe { error_slot.as_mut() }
                        .and_then(Option::take)
                        .unwrap_or(VmError::InvalidOperand)
                }),
            }
        };
        crate::interp::call_dispatch::interpreter_turn(vm, &mut active, admitted, delivery, depth)
    };

    // Resolve the caller and arguments before taking mailbox access.
    let publish = |packet: Option<CallRequest>| {
        let Some(packet) = packet else {
            return NativeResultPair::fatal_internal();
        };
        // SAFETY: guest execution ended and no context borrow survives.
        unsafe { (*ptr).pending_call = packet };
        NativeResultPair::continue_execution()
    };
    let (error, result) = match outcome {
        Ok(Transfer::Complete(pair)) => return pair,
        Ok(Transfer::Call) => return publish(active.stack().take_call()),
        Ok(Transfer::LazyTail) => {
            let request = active.lazy_tail();
            vm.frame_release_cold(active.frame_mut());
            return publish(request.ok());
        }
        Ok(Transfer::Tier(address)) => {
            let mut request = CallRequest::EMPTY;
            request.entry = address as u64;
            request.header.flags = NativeFrameFlags::from_bits(NativeFrameFlags::TIER_ENTRY);
            return publish(Some(request));
        }
        Err(error) => (error, NativeResultPair::fatal_internal()),
        Ok(Transfer::DepthLimit) => (
            VmError::StackOverflow {
                limit: vm.max_stack_depth,
            },
            NativeResultPair::stack_overflow(),
        ),
    };
    let _ = vm.take_pending_uncaught_throw();
    active.stack().discard_prepared();
    vm.frame_release_cold(active.frame_mut());
    // SAFETY: this entry owns error delivery until it returns.
    if let Some(slot) = unsafe { (*ptr).error.as_mut() } {
        *slot = Some(error);
    }
    result
}
