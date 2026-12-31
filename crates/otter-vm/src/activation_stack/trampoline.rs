//! The interpreter's single machine entry and continuation mailbox.
//!
//! # Contents
//! [Delivery] names the event that starts this turn. [Transfer] describes
//! what assembly must do after interpreter borrows have ended.
//! Child completions are decoded here, including the side slot for overflow.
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
    Value, VmError,
    native_abi::{
        CallRequest, JitCtx, NEW_FRAME_DESTINATION, NativeFrameFlags, NativeResultDomain,
        NativeResultPair, NativeResultStatus, RESUME_FRAME_DESTINATION,
        TIER_COMPLETION_DESTINATION,
    },
};
use std::ptr::NonNull;

pub(crate) enum Delivery {
    New,
    Resume,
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
    fn take(ctx: &mut JitCtx) -> Option<Self> {
        let tag = std::mem::replace(&mut ctx.completion_destination, u32::MAX);
        let result = std::mem::replace(
            &mut ctx.completion,
            NativeResultPair::success(Value::UNDEFINED),
        );
        let generation = std::mem::take(&mut ctx.completion_generation);
        Some(match tag {
            NEW_FRAME_DESTINATION => Self::New,
            RESUME_FRAME_DESTINATION => Self::Resume,
            TIER_COMPLETION_DESTINATION => Self::Tier { generation, result },
            _ => {
                match result.validate(NativeResultDomain::Execution) {
                    Some(NativeResultStatus::Success) => Self::Returned {
                        destination: u16::try_from(tag).ok()?,
                        value: result.payload_value(),
                    },
                    Some(NativeResultStatus::Throw) => Self::Thrown(result.payload_value()),
                    Some(NativeResultStatus::Fatal) => Self::Fatal(result),
                    Some(NativeResultStatus::StackOverflow) => {
                        // SAFETY: the trampoline retains the optional error slot until return.
                        Self::Overflow(
                            unsafe { ctx.error.as_mut() }
                                .and_then(Option::take)
                                .unwrap_or(VmError::InvalidOperand),
                        )
                    }
                    _ => Self::Invalid,
                }
            }
        })
    }
}

/// Called by the machine trampoline with its current published activation.
pub(crate) extern "C" fn interpreter_entry(ptr: *mut JitCtx) -> NativeResultPair {
    // SAFETY: the context and entry services are stationary for this turn.
    // Release the context borrow before reborrowing either service.
    let (activation, record, delivery, limit) = {
        let Some(ctx) = (unsafe { ptr.as_mut() }) else {
            return NativeResultPair::fatal_internal();
        };
        let (Some(activation), Some(record), Some(delivery)) = (
            ctx.checked_activation().copied(),
            NonNull::new(ctx.native_frame),
            Delivery::take(ctx),
        ) else {
            return NativeResultPair::fatal_internal();
        };
        (activation, record, delivery, ctx.generated_depth_limit)
    };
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
    let outcome =
        crate::interp::call_dispatch::interpreter_turn(vm, &mut active, admitted, delivery, limit);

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
    vm.release_prepared_inputs(active.stack());
    vm.frame_release_cold(active.frame_mut());
    // SAFETY: this entry owns error delivery until it returns.
    if let Some(slot) = unsafe { (*ptr).error.as_mut() } {
        *slot = Some(error);
    }
    result
}
