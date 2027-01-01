//! Public error model for the new engine.
//!
//! [`OtterError`] is the **only** error type the public API
//! surfaces. It is `#[non_exhaustive]`, derives
//! [`thiserror::Error`] + [`serde::Serialize`], and serializes to the
//! current JSON wire format. Its diagnostic frames may retain admitted source
//! handles, so decoding requires the source-accounting boundary rather than
//! an unaccounted Deserialize implementation.
//!
//! # Contents
//! - [`OtterError`] — top-level error enum.
//! - [`ConfigError`] — companion enum for `OtterError::Config`.
//! - [`RealmError`] — invalid or stale opaque realm identity.
//! - [`IoErrorKind`] — small mapped subset of [`std::io::ErrorKind`].
//! - [`otter_resource::ResourceError`] — typed shared-resource rejection.
//! - [`OtterError::to_json`] — convenience for CLI `--json` output.
//!
//! # Invariants
//! - Format changes update every producer, consumer, fixture, and document in
//!   the same patch.
//! - Bootstrap allocation errors preserve the actual requested bytes and heap
//!   cap through the same public out-of-memory variant as execution.

use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::{Diagnostic, DiagnosticCode};

/// Public error enum.
#[derive(Debug, Clone, Error, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum OtterError {
    /// `RuntimeBuilder::build` failed.
    #[error("invalid runtime configuration: {reason}")]
    Config {
        /// Specific configuration problem.
        reason: ConfigError,
    },
    /// The command, or the project it ran in, asked for something that does not
    /// hold — a missing file, an empty selection, two switches that contradict
    /// each other. It says what is wrong and nothing else: none of the prefixes
    /// the runtime's own failures carry apply to it.
    #[error("{message}")]
    Usage {
        /// What is wrong, phrased for whoever typed the command.
        message: String,
    },
    /// An opaque realm id does not belong to this runtime or is no longer live.
    #[error("invalid runtime realm: {reason}")]
    Realm {
        /// Stable reason suitable for programmatic handling.
        reason: RealmError,
    },
    /// A hosted builtin module's registration is invalid.
    #[error("invalid hosted module '{specifier}': {message}")]
    HostedModule {
        /// Module specifier, for example `otter:kv`.
        specifier: String,
        /// Registration failure detail.
        message: String,
    },
    /// Filesystem / module loader error.
    #[error("io error reading {}: {message}", .path.display())]
    Io {
        /// Path that triggered the error.
        path: PathBuf,
        /// Mapped subset of [`std::io::ErrorKind`].
        #[serde(rename = "io_kind")]
        kind: IoErrorKind,
        /// Underlying message.
        message: String,
    },
    /// File extension is not one of the foundation extensions.
    #[error("unsupported source kind for {}: extension {extension:?}", .path.display())]
    SourceKind {
        /// The file path.
        path: PathBuf,
        /// The unsupported extension (lowercase, no leading dot).
        extension: String,
    },
    /// Compile-time diagnostics (parse / TS erasure / lower).
    #[error("compile failed with {} diagnostic(s)", .diagnostics.len())]
    Compile {
        /// Non-empty list of diagnostics.
        diagnostics: Vec<Diagnostic>,
    },
    /// A catchable JS error escaped the script.
    #[error("runtime error: {}", .diagnostic.message)]
    Runtime {
        /// Structured diagnostic payload. Boxed to keep [`OtterError`] small
        /// (the diagnostic is the enum's largest variant).
        diagnostic: Box<Diagnostic>,
    },
    /// Configured timeout fired.
    #[error("timeout after {} ms", .elapsed_ms)]
    Timeout {
        /// Wall-clock elapsed at the moment of timeout, in
        /// milliseconds (JSON-friendly).
        elapsed_ms: u64,
    },
    /// Heap cap was hit.
    #[error("out of memory: {requested_bytes} requested, limit {heap_limit_bytes}")]
    OutOfMemory {
        /// Bytes requested by the rejected allocation.
        requested_bytes: u64,
        /// Configured heap limit (`0` = disabled).
        heap_limit_bytes: u64,
    },
    /// A shared runtime resource limit rejected admission before its effect.
    #[error("{error}")]
    Resource {
        /// Typed class, request, current usage, and configured limit.
        #[from]
        error: otter_resource::ResourceError,
    },
    /// A guarded operation was denied.
    #[error("capability denied: {capability}")]
    Capability {
        /// Name of the capability (`fs_read`, `net`, …).
        capability: String,
        /// Optional human-readable detail.
        detail: Option<String>,
    },
    /// Cooperative cancellation observed.
    #[error("interrupted")]
    Interrupted,
    /// Internal bug. CI hard-fail.
    #[error("internal error ({code}): {message}")]
    Internal {
        /// Stable error code (e.g., `VM_BYTECODE_INVARIANT`).
        code: String,
        /// Human-readable detail.
        message: String,
    },
}

impl OtterError {
    /// Whether this error is the isolate inbox's transient backpressure
    /// rejection. A producer that must not drop or reorder its events
    /// retries on this and treats every other error as terminal.
    #[must_use]
    pub fn is_backpressure(&self) -> bool {
        matches!(
            self,
            Self::Internal { code, .. }
                if code == crate::diagnostics::DiagnosticCode::RuntimeBackpressure.as_str()
        )
    }

    /// Convenience: build the public timeout variant from a
    /// [`Duration`].
    #[must_use]
    pub fn timeout_after(elapsed: Duration) -> Self {
        Self::Timeout {
            elapsed_ms: u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
        }
    }

    /// Map an [`otter_gc::OutOfMemory`] onto the public
    /// [`OtterError::OutOfMemory`] variant. Cage exhaustion and
    /// per-heap cap rejections both surface here.
    #[must_use]
    pub fn from_gc_oom(err: otter_gc::OutOfMemory) -> Self {
        Self::OutOfMemory {
            requested_bytes: err.requested_bytes(),
            heap_limit_bytes: err.heap_limit_bytes(),
        }
    }

    /// Serialize to stable JSON wire format.
    ///
    /// # Errors
    /// Returns [`serde_json::Error`] if serialization fails (none of
    /// the variants can fail under normal conditions; the result is
    /// `Result` so callers can propagate cleanly).
    pub fn to_json(&self) -> Result<String, serde_json::Error> {
        let envelope = ErrorEnvelope { error: self };
        serde_json::to_string(&envelope)
    }

    /// Pretty-printed variant of [`Self::to_json`].
    ///
    /// # Errors
    /// See [`Self::to_json`].
    pub fn to_json_pretty(&self) -> Result<String, serde_json::Error> {
        let envelope = ErrorEnvelope { error: self };
        let mut s = serde_json::to_string_pretty(&envelope)?;
        s.push('\n');
        Ok(s)
    }

    /// Recommended CLI exit code.
    #[must_use]
    pub fn exit_code(&self) -> i32 {
        match self {
            OtterError::Compile { .. } | OtterError::Runtime { .. } => 1,
            OtterError::Config { .. }
            | OtterError::Usage { .. }
            | OtterError::Realm { .. }
            | OtterError::HostedModule { .. }
            | OtterError::SourceKind { .. }
            | OtterError::Io { .. } => 2,
            OtterError::Capability { .. } => 3,
            OtterError::Timeout { .. } => 4,
            OtterError::OutOfMemory { .. } | OtterError::Resource { .. } => 5,
            OtterError::Interrupted => 130,
            // Node's "internal fatal exception handler failure".
            OtterError::Internal { code, .. } if code == "FATAL_HANDLER_INVALID" => 6,
            // Node's "internal fatal exception handler run-time failure".
            OtterError::Internal { code, .. } if code == "UNCAUGHT_HANDLER_THREW" => 7,
            OtterError::Internal { .. } => 64,
        }
    }
}

/// Reason an opaque realm identity cannot be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum RealmError {
    /// The id was created by another runtime isolate.
    #[error("the realm belongs to another runtime")]
    WrongRuntime,
    /// The realm was disposed or never existed in this runtime.
    #[error("the realm is unknown or disposed")]
    UnknownOrDisposed,
}

impl From<otter_gc::OutOfMemory> for OtterError {
    fn from(err: otter_gc::OutOfMemory) -> Self {
        Self::from_gc_oom(err)
    }
}

impl From<otter_vm::JsSurfaceError> for OtterError {
    fn from(error: otter_vm::JsSurfaceError) -> Self {
        match error {
            otter_vm::JsSurfaceError::OutOfMemory(error) => Self::from_gc_oom(error),
            error => Self::Internal {
                code: DiagnosticCode::GlobalClassBootstrap.as_str().to_string(),
                message: error.to_string(),
            },
        }
    }
}

impl From<otter_bytecode::BytecodeVerifyError> for OtterError {
    fn from(error: otter_bytecode::BytecodeVerifyError) -> Self {
        otter_vm::BytecodeLinkError::from(error).into()
    }
}

impl From<otter_vm::BytecodeLinkError> for OtterError {
    fn from(error: otter_vm::BytecodeLinkError) -> Self {
        match error {
            otter_vm::BytecodeLinkError::RetainedBytes(error) => Self::Resource { error },
            error => Self::Internal {
                code: "VM_BYTECODE_INVALID".to_string(),
                message: error.to_string(),
            },
        }
    }
}

#[derive(Debug, Serialize)]
struct ErrorEnvelope<'a> {
    error: &'a OtterError,
}

/// Companion enum for [`OtterError::Config`].
#[derive(Debug, Clone, Error, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum ConfigError {
    /// Initialization stopped before the script completed.
    #[error("runtime template initialization exited with status {code}")]
    TemplateExited {
        /// Status requested by the script.
        code: u8,
    },
    /// The initialization script left work that cannot move to a new isolate.
    #[error("runtime template initialization left pending work")]
    PendingTemplateWork,
    /// Host-controlled slices require an enabled, renewable yield limit.
    #[error("host-controlled slices require Yield with a per-slice limit")]
    MissingYieldLimit,
    /// `max_heap_bytes` could not be honored.
    #[error("invalid heap limit: {message}")]
    InvalidHeapLimit {
        /// Detail.
        message: String,
    },
    /// `timeout` could not be honored.
    #[error("invalid timeout: {message}")]
    InvalidTimeout {
        /// Detail.
        message: String,
    },
    /// `max_stack_depth` could not be honored.
    #[error("invalid stack depth limit: {message}")]
    InvalidStackDepth {
        /// Detail.
        message: String,
    },
    /// A physical completion-admission capacity exceeds Tokio's semaphore
    /// representation and therefore cannot be constructed without panicking.
    #[error("invalid completion capacity: {message}")]
    InvalidCompletionCapacity {
        /// Detail.
        message: String,
    },
    /// Capability set is internally inconsistent.
    #[error("conflicting capabilities: {message}")]
    ConflictingCapabilities {
        /// Detail.
        message: String,
    },
}

/// Mapped subset of [`std::io::ErrorKind`] used by
/// [`OtterError::Io`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum IoErrorKind {
    /// File not found.
    NotFound,
    /// Permission denied.
    PermissionDenied,
    /// Anything else.
    Other,
}

impl IoErrorKind {
    /// Map from [`std::io::ErrorKind`].
    #[must_use]
    pub fn from_std(kind: std::io::ErrorKind) -> Self {
        use std::io::ErrorKind::*;
        match kind {
            NotFound => Self::NotFound,
            PermissionDenied => Self::PermissionDenied,
            _ => Self::Other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeout_serializes_with_ms() {
        let err = OtterError::Timeout { elapsed_ms: 1234 };
        let json = err.to_json().unwrap();
        assert!(json.contains("\"kind\":\"timeout\""));
        assert!(json.contains("\"elapsed_ms\":1234"));
    }

    #[test]
    fn realm_error_serializes_with_exact_reason() {
        let err = OtterError::Realm {
            reason: RealmError::WrongRuntime,
        };
        let json = err.to_json().unwrap();
        assert!(json.contains("\"kind\":\"realm\""));
        assert!(json.contains("\"reason\":\"wrong_runtime\""));
        let decoded: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded["error"]["kind"], "realm");
        assert_eq!(decoded["error"]["reason"], "wrong_runtime");
    }

    #[test]
    fn config_invalid_stack_depth_serializes_with_exact_fields() {
        let err = OtterError::Config {
            reason: ConfigError::InvalidStackDepth {
                message: "must be > 0".to_string(),
            },
        };
        let json = err.to_json().unwrap();
        let decoded: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded["error"]["kind"], "config");
        assert_eq!(decoded["error"]["reason"]["kind"], "invalid_stack_depth");
        assert_eq!(decoded["error"]["reason"]["message"], "must be > 0");
    }

    #[test]
    fn resource_error_serializes_with_exact_typed_fields() {
        let err = OtterError::from(otter_resource::ResourceError::Exhausted {
            class: otter_resource::ResourceClass::Isolates,
            requested: 1,
            in_use: 2,
            limit: 2,
        });
        let json = err.to_json().unwrap();
        assert!(json.contains("\"kind\":\"resource\""));
        assert!(json.contains("\"reason\":\"exhausted\""));
        assert!(json.contains("\"class\":\"isolates\""));
        let decoded: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded["error"]["kind"], "resource");
        assert_eq!(decoded["error"]["error"]["reason"], "exhausted");
        assert_eq!(decoded["error"]["error"]["class"], "isolates");
        assert_eq!(decoded["error"]["error"]["requested"], 1);
        assert_eq!(decoded["error"]["error"]["in_use"], 2);
        assert_eq!(decoded["error"]["error"]["limit"], 2);
    }

    #[test]
    fn bytecode_link_failures_use_stable_internal_code() {
        let err = OtterError::from(otter_vm::BytecodeLinkError::FunctionIdCapacity {
            base: u32::MAX,
            function_count: 2,
        });
        assert!(matches!(
            err,
            OtterError::Internal { ref code, .. } if code == "VM_BYTECODE_INVALID"
        ));
    }

    #[test]
    fn exit_codes_match_adr() {
        assert_eq!(
            OtterError::Compile {
                diagnostics: vec![Diagnostic::syntax("x")]
            }
            .exit_code(),
            1
        );
        assert_eq!(
            OtterError::Capability {
                capability: "fs_read".to_string(),
                detail: None,
            }
            .exit_code(),
            3
        );
        assert_eq!(OtterError::Timeout { elapsed_ms: 0 }.exit_code(), 4);
        assert_eq!(
            OtterError::OutOfMemory {
                requested_bytes: 0,
                heap_limit_bytes: 0
            }
            .exit_code(),
            5
        );
    }
}
