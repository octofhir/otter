//! Runtime-owned snapshot DTOs and resource-ledger provenance.
//!
//! # Contents
//! - [`RuntimeSnapshot`] pairs an in-process VM image with its donor runtime
//!   configuration.
//! - [`RuntimeTemplate`] shares a prepared script image across isolate threads.
//! - [`RuntimeSnapshotDiagnostics`] copies deterministic structural metadata.
//! - [`SnapshotRuntimeOptions`] carries per-isolate restore configuration.
//!
//! # Invariants
//! - Every in-process runtime restore joins the snapshot donor's
//!   [`ResourceAccount`]; restore options cannot substitute another ledger.
//! - Capabilities, hooks, loaders, hosted modules, console policy, and child
//!   isolate inheritance remain those of the donor; the heap and host policy
//!   can never describe different authorities.
//! - The account is runtime metadata and is never encoded into the VM image.
//! - The VM image is opaque and process-local; this module exposes owned
//!   diagnostics, not raw heap pages or a serialization boundary.
//!
//! # See also
//! - [`crate::Runtime::capture_isolate_snapshot`] creates an in-process image.
//! - [`crate::Runtime::from_isolate_snapshot`] restores one.

use std::sync::Arc;
use std::time::Duration;

use crate::admission::{AdmittedRuntimeConfig, RuntimeAdmissionKind};
use crate::{
    ConfigError, DiagnosticCode, JitSelection, OtterError, ResourceAccount, Runtime,
    RuntimeBuilder, RuntimeConfig, RuntimeHandle, SourceInput,
};

/// A runtime-owned in-process isolate image and its donor configuration.
///
/// The VM image may retain shared code and dynamic-native closures from its
/// donor. Keeping the complete donor configuration beside that image makes
/// every restore retain the same capability policy, loaders, hooks, and child
/// resource account instead of combining captured closures with unrelated host
/// authority.
pub struct RuntimeSnapshot {
    pub(crate) isolate: otter_vm::snapshot::IsolateSnapshot,
    pub(crate) donor_config: RuntimeConfig,
}

impl RuntimeSnapshot {
    /// Clone the donor resource account shared by in-process restores.
    #[must_use]
    pub fn resource_account(&self) -> ResourceAccount {
        self.donor_config.resource_account.clone()
    }

    /// Copy deterministic, VM-independent structural diagnostics.
    ///
    /// The returned DTO contains no heap handles or raw snapshot carrier, so
    /// inspecting a snapshot cannot bypass runtime admission on restore.
    #[must_use]
    pub fn diagnostics(&self) -> RuntimeSnapshotDiagnostics {
        RuntimeSnapshotDiagnostics {
            atom_names: self.isolate.atom_names().to_vec(),
            fixed_root_count: self.isolate.fixed_root_count(),
            global_lexical_names: self
                .isolate
                .global_lexical_names()
                .map(Box::<str>::from)
                .collect(),
            object_count: self.isolate.object_count(),
        }
    }
}

/// Owned structural diagnostics copied from a [`RuntimeSnapshot`].
///
/// This DTO is deterministic for equivalent runtime surfaces and contains no
/// VM values, GC handles, or restoration capability.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeSnapshotDiagnostics {
    atom_names: Vec<std::sync::Arc<str>>,
    fixed_root_count: usize,
    global_lexical_names: Vec<Box<str>>,
    object_count: u64,
}

impl RuntimeSnapshotDiagnostics {
    /// Borrow captured atom names in atom-id order.
    #[must_use]
    pub fn atom_names(&self) -> &[std::sync::Arc<str>] {
        &self.atom_names
    }

    /// Return the number of captured fixed roots.
    #[must_use]
    pub const fn fixed_root_count(&self) -> usize {
        self.fixed_root_count
    }

    /// Borrow global lexical names in deterministic name order.
    #[must_use]
    pub fn global_lexical_names(&self) -> &[Box<str>] {
        &self.global_lexical_names
    }

    /// Return the number of heap bodies in the captured image.
    #[must_use]
    pub const fn object_count(&self) -> u64 {
        self.object_count
    }
}

/// Per-isolate knobs used while restoring a runtime snapshot.
///
/// In-process [`RuntimeSnapshot`] restores always use the snapshot donor's
/// resource account; restore options cannot redirect shared ownership to a
/// different ledger.
#[derive(Debug, Clone, Default)]
pub struct SnapshotRuntimeOptions {
    /// Per-run wall-clock timeout; `Duration::ZERO` disables it.
    pub timeout: Duration,
    /// Heap cap in bytes; `0` disables the cap.
    pub max_heap_bytes: u64,
    /// Whether `Atomics.wait` may block this isolate's thread.
    pub allow_blocking_atomics_wait: bool,
    /// JIT tier selection.
    pub jit_selection: JitSelection,
}

/// A reusable, process-local initialization of the default realm.
///
/// Each build restores a new isolate with independent JavaScript objects,
/// closure cells, JIT feedback and work counters. The resource ledger, host
/// hooks and any state captured by shared Rust callbacks stay shared.
/// Cloning the template does not copy heap pages or reserve an isolate.
#[derive(Clone)]
pub struct RuntimeTemplate {
    image: Arc<otter_vm::snapshot::SharedIsolateSnapshot>,
    config: Arc<RuntimeConfig>,
}

impl Runtime {
    /// Pending effects that an idle image cannot carry into another isolate.
    pub(crate) fn has_pending_snapshot_work(&self) -> bool {
        self.microtask_stats().pending || self.has_pending_external_snapshot_work()
    }

    pub(crate) fn has_pending_external_snapshot_work(&self) -> bool {
        self.interp.has_unportable_checkpoint_effects()
            || self.has_pending_timer_callbacks()
            || self.has_pending_web_imports()
            || !self.interp.dynamic_import_registry().is_empty()
            || self.interp.has_pending_atomic_waits()
    }
}

impl RuntimeBuilder {
    /// Run a trusted, synchronous initialization script once and retain its
    /// default realm for independent restores. The temporary donor is dropped
    /// before this returns. Use ordinary globals or closures for request state.
    /// The default classic-script compiler emits direct function bodies
    /// during setup so first requests share their bytecode. Nested functions
    /// remain eligible for lazy compilation. Custom hooks keep their policy.
    ///
    /// # Errors
    /// Propagates setup, script, GC and capture errors. Pending callbacks,
    /// unsupported foreign payloads and thread-local native functions prevent
    /// template creation. Host I/O and module loader state are not captured.
    pub fn build_template(
        self,
        source: SourceInput,
        specifier: &str,
    ) -> Result<RuntimeTemplate, OtterError> {
        let mut donor = self.build()?;
        // Like bootstrap, template initialization creates the long-lived
        // graph of the image. A normal collection can leave young survivors.
        // The donor is private and dropped on every exit from this method.
        donor.interp.gc_heap_mut().set_tenure_all(true);
        let result = donor.run_script_with_policy(
            source,
            specifier,
            otter_compiler::CompileOptions::LazyNested,
        )?;
        if result.explicit_exit() {
            return Err(OtterError::Config {
                reason: ConfigError::TemplateExited {
                    code: result.exit_code(),
                },
            });
        }
        drop(result);
        donor.force_gc()?;
        if donor.has_pending_snapshot_work() {
            return Err(OtterError::Config {
                reason: ConfigError::PendingTemplateWork,
            });
        }
        let image = donor
            .interp
            .capture_isolate_snapshot()
            .and_then(otter_vm::snapshot::IsolateSnapshot::into_shared)
            .map_err(|error| match error {
                otter_gc::ImageError::Resource(error) => OtterError::Resource { error },
                otter_gc::ImageError::OutOfMemory(error) => crate::string_oom_to_error(error),
                other => OtterError::Internal {
                    code: DiagnosticCode::IsolateStart.as_str().to_owned(),
                    message: format!("runtime template capture failed: {other}"),
                },
            })?;
        Ok(RuntimeTemplate {
            image: Arc::new(image),
            config: Arc::new(donor.capture_config()),
        })
    }
}

impl RuntimeTemplate {
    /// Heap pages, hook and repair offsets and shared shape edges, charged once to the donor.
    /// Excludes code and VM side tables. Each restore owns its own live heap.
    #[must_use]
    pub fn heap_image_bytes(&self) -> u64 {
        self.image.heap_image_bytes()
    }

    fn admit(&self, kind: RuntimeAdmissionKind) -> Result<AdmittedRuntimeConfig, OtterError> {
        let mut admitted = Runtime::admit_config((*self.config).clone(), kind)?;
        admitted.template = Some(Arc::clone(&self.image));
        Ok(admitted)
    }

    /// Restore a fresh, thread-pinned runtime on the calling thread.
    pub fn build(&self) -> Result<Runtime, OtterError> {
        Runtime::from_config_with_task_spawner(self.admit(RuntimeAdmissionKind::Direct)?, None)
    }

    /// Restore selected data and rebind pending named microtasks to this
    /// template's own global functions in FIFO order. Authorize zero-argument
    /// calls in `callbacks` and all ready and downstream handlers in `reactions`.
    /// Call
    /// [`Runtime::run_microtasks`] before the next guest entry.
    ///
    /// # Errors
    /// Rejects unknown callback names, missing functions, data collisions,
    /// malformed snapshots and exhausted restore or execution budgets.
    pub fn build_from_checkpoint(
        &self,
        names: &[&str],
        callbacks: &[&str],
        reactions: &[&str],
        bytes: &[u8],
    ) -> Result<Runtime, OtterError> {
        self.build_from_async_checkpoint(names, callbacks, reactions, &[], bytes)
    }

    /// Like [`Self::build_from_checkpoint`], also authorizing entry after
    /// any supported await in each explicitly named async function.
    /// Pending frames subscribe to their restored producer in registration order.
    /// Only restore checkpoints from a trusted source: entry skips the prefix.
    ///
    /// # Errors
    /// Also rejects missing or incompatible target function bodies.
    pub fn build_from_async_checkpoint(
        &self,
        names: &[&str],
        callbacks: &[&str],
        reactions: &[&str],
        resumes: &[&str],
        bytes: &[u8],
    ) -> Result<Runtime, OtterError> {
        self.build_from_checkpoint_with_bindings(
            names,
            crate::CheckpointBindings {
                callbacks,
                reactions,
                resumes,
                ..Default::default()
            },
            bytes,
        )
    }

    /// Restore generators using the template's named `generator_functions`
    /// and their prototypes. Installation replaces captured binding values
    /// and skips the code preceding each yield. Only accept trusted checkpoints.
    ///
    /// # Errors
    /// Rejects missing or mismatched functions, invalid suspension sites
    /// and ordinary restore errors.
    pub fn build_from_generator_checkpoint(
        &self,
        names: &[&str],
        generator_functions: &[&str],
        bytes: &[u8],
    ) -> Result<Runtime, OtterError> {
        self.build_from_checkpoint_with_bindings(
            names,
            crate::CheckpointBindings {
                generators: generator_functions,
                ..Default::default()
            },
            bytes,
        )
    }

    /// Restore a trusted graph using this template's functions. Suspended
    /// frames skip their prefixes and replace shared captured bindings.
    /// Run [`Runtime::run_microtasks`] before entering new guest code.
    ///
    /// # Errors
    /// Rejects unauthorized roles, incompatible frames, malformed graphs,
    /// global collisions and exhausted budgets before returning the isolate.
    pub fn build_from_checkpoint_with_bindings(
        &self,
        names: &[&str],
        bindings: crate::CheckpointBindings<'_>,
        bytes: &[u8],
    ) -> Result<Runtime, OtterError> {
        crate::runtime_context::restore_globals(
            &self.config.resource_account,
            self.config.work_budget,
            names,
            bindings,
            bytes,
            || self.build(),
        )
    }

    /// Restore a fresh isolate, call a global handler and drop the isolate
    /// before returning its owned completion. Arguments are data, never JS
    /// source. This synchronous turn drains microtasks and does not wait for
    /// timers or promise settlement. Use [`Self::build`] to retain state.
    ///
    /// # Errors
    /// Propagates admission and restore errors from [`Self::build`] and
    /// lookup or execution errors from [`Runtime::call_global`].
    pub fn call(
        &self,
        name: &str,
        arguments: &[crate::CallArgument<'_>],
    ) -> Result<crate::ExecutionResult, OtterError> {
        self.build()?.call_global(name, arguments)
    }

    /// Restore a fresh managed isolate and wait for its runner to start.
    pub fn build_handle(&self) -> Result<RuntimeHandle, OtterError> {
        RuntimeHandle::spawn_admitted(self.admit(RuntimeAdmissionKind::HandleThread)?)
    }

    /// Restore a fresh managed isolate off the async caller's thread.
    pub async fn build_handle_async(&self) -> Result<RuntimeHandle, OtterError> {
        RuntimeHandle::spawn_admitted_async(self.admit(RuntimeAdmissionKind::HandleThread)?).await
    }
}
