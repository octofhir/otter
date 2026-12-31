//! Owned, high-level embedding surface.
//!
//! This module is the preferred import path for applications hosting Otter.
//! It collects the browser/server/game-safe orchestration API without exposing
//! interpreter internals, JavaScript values, objects, GC handles, or native
//! mutation contexts. Declarative extension authors may use the crate's
//! advanced binding surface separately.
//!
//! # Contents
//! - Direct thread-pinned and sendable isolate/runtime entry points.
//! - Opaque realm lifecycle and realm-targeted script/module execution types.
//! - Shared Tokio host, owned task delivery, capabilities, hooks, diagnostics,
//!   resource accounting, snapshots, and canonical in-memory module loading.
//!
//! # Invariants
//! - Every type crossing a runtime thread boundary is owned and `Send`.
//! - [`RuntimeRealmId`](crate::RuntimeRealmId) is opaque and isolate-bound.
//! - No VM/GC handle is re-exported from this module.
//! - Browser concepts such as DOM, navigation, origins, frames, storage, and
//!   broadcast registries remain embedder-owned extensions.
//!
//! # See also
//! - [Browser embedding](../../../docs/site/src/content/docs/extensions/browser-embedding.md)
//! - [`crate::surface`] for advanced declarative extension implementation.

pub use crate::module_loader::{
    ModuleLoadCancellation, RemoteModuleError, RemoteModuleFuture, RemoteModuleProvider,
    RemoteModuleRequest, RemoteModuleResponse,
};
pub use crate::{
    CallArgument, CapabilityRequest, CapabilitySet, CheckpointBindings, ConfigError, ConsoleLevel,
    ConsoleSink, ConsoleSinkHandle, Diagnostic, DiagnosticCategory, DiagnosticCode, DiagnosticKind,
    ExecutionAttempt, ExecutionResult, GcPauseCapture, GcPauseKind, GcPauseOutcome, GcPauseRecord,
    GcPauseTrigger, HostAtomInterner, InterruptHandle, IoErrorKind, Otter, OtterBuilder,
    OtterError, Permission, RealmError, ResourceAccount, ResourceClass, ResourceError,
    ResourceLease, ResourceLimits, ResourceLimitsBuilder, ResourceReservation, ResourceSnapshot,
    ResourceSnapshotEntry, Runtime, RuntimeActivityStats, RuntimeBuilder, RuntimeCapability,
    RuntimeCapabilityHook, RuntimeCompileHook, RuntimeContext, RuntimeDiagnosticHook,
    RuntimeFunction, RuntimeGlobalInstaller, RuntimeGlobalObject, RuntimeGlobalValue,
    RuntimeHandle, RuntimeHooks, RuntimeHostAtom, RuntimeHostAtomId, RuntimeJobHook,
    RuntimeLoadHook, RuntimeRealmContext, RuntimeRealmId, RuntimeResolveHook, RuntimeSnapshot,
    RuntimeSnapshotDiagnostics, RuntimeTask, RuntimeTaskSpawner, RuntimeTemplate,
    SnapshotRuntimeOptions, SourceInput, StackFrame, TokioRuntimeHost, WorkBudget,
    WorkBudgetExceededAction, WorkBudgetReport, WorkBudgetStats, WorkBudgetTelemetry,
    WorkSliceDecision,
};
