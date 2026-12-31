//! Scoped timer invocation and uncaught reporting in its admitted realm.
//!
//! # Contents
//! - Invocation of a timer with scoped arguments from the VM.
//! - Pure fatal disposition before the existing process/domain reporter.
//!
//! # Invariants
//! The VM owns the realm, async context and handles through invocation
//! and reporting, even if the callback cancels its own timer. Structural/control
//! and escaping OOM never enter an uncaught JavaScript handler; authored native
//! OOM is catchable at ordinary calls and terminates only if it escapes here.
//! No timer, queue, source, exception or cancellation owner is duplicated.
//!
//! # See also
//! - otter_vm::Interpreter::with_timer_callback owns admission and removal.
//! - crate::Runtime::fire_timer owns checkpoint entry.
//! - crate::uncaught owns process/domain reporting.

#![forbid(unsafe_code)]

use otter_vm::{Local, NativeCtx, NativeError};

pub(crate) fn invoke(
    ctx: &mut NativeCtx<'_>,
    callback: Local<'_>,
    arguments: &[Local<'_>],
) -> Result<(), NativeError> {
    let called = ctx.scope(|mut child| {
        let receiver = child.undefined();
        child.call(callback, receiver, arguments).map(|_| ())
    });
    match called {
        Ok(()) => Ok(()),
        Err(error) if error.is_fatal() || matches!(error, NativeError::OutOfMemory { .. }) => {
            Err(error)
        }
        Err(error) => match crate::uncaught::dispatch(ctx) {
            Ok(true) => Ok(()),
            Ok(false) => Err(error),
            Err(handler) => Err(handler),
        },
    }
}
