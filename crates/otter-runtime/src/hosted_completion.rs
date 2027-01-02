//! Project hosted module installation failures in the active realm.
//!
//! # Contents
//! - Static entry projection through the existing owned native completion owner.
//! - Dynamic rejection materialization through the existing scoped intrinsic owner.
//!
//! # Invariants
//! - Module-record allocation returns its original typed native failure. The
//!   consumer projects it before leaving the selected realm and while pending
//!   thrown identity, source frames and detail still belong to that completion.
//! - Completed terminal failures and escaping actual allocation refusals leave
//!   the turn through the canonical runtime mapper. They never become catchable
//!   dynamic-import diagnostics or execute a rejection materializer.
//! - Catchable errors use the one MarshalCx error materializer. User throws keep
//!   their pending rooted value; only native specification errors create an
//!   intrinsic error in the active realm. Materialization failure remains fatal.
//!
//! # See also
//! - `crate::module_records` owns installers and traced environment publication.
//! - `otter_vm::NativeCtx::take_native_error` owns exact completed diagnostics.
//! - `otter_vm::marshal::MarshalCx::error_value` owns throwable materialization.

use crate::{DynLoadError, OtterError};
use otter_vm::{Interpreter, NativeCallInfo, NativeCtx, NativeError};

/// A link failure stops execution. Only an installer can supply a JS throw.
pub(super) enum InstallError {
    Link(OtterError),
    Host(NativeError),
}

pub(super) fn into_runtime(interp: &mut Interpreter, error: InstallError) -> OtterError {
    let error = match error {
        InstallError::Link(error) => return error,
        InstallError::Host(error) => error,
    };
    let completion =
        NativeCtx::with_host_context(interp, NativeCallInfo::default_call(), None, |native| {
            native.take_native_error(error)
        });
    crate::enrich_runtime_diagnostic_with_cause(interp, crate::map_vm_error(completion))
}

pub(super) fn into_dynamic(interp: &mut Interpreter, error: InstallError) -> DynLoadError {
    let error = match error {
        InstallError::Link(error) => return DynLoadError::Fatal(error),
        InstallError::Host(error) => error,
    };
    NativeCtx::with_host_context(interp, NativeCallInfo::default_call(), None, |native| {
        // This host installation has completed. Source-level authored native
        // OOM catchability is unchanged; an OOM escaping installation stops it.
        if error.is_fatal() || matches!(error, NativeError::OutOfMemory { .. }) {
            return DynLoadError::Fatal(crate::map_vm_error(native.take_native_error(error)));
        }
        let value = native.scope(|scope| {
            let mut marshal = otter_vm::marshal::MarshalCx::new(scope);
            let reason = marshal.error_value(otter_vm::marshal::JsError::Native(error))?;
            Ok::<_, otter_vm::marshal::JsError>(marshal.escape(reason))
        });
        match value {
            Ok(value) => DynLoadError::Thrown(value),
            Err(error) => {
                let error = error.into_native("hosted module completion");
                DynLoadError::Fatal(crate::map_vm_error(native.take_native_error(error)))
            }
        }
    })
}
