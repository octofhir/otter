//! Runtime configuration validation, bootstrap and image restoration.
//!
//! # Contents
//! Creation and restoration of the VM and its realm services.
//!
//! # Invariants
//! Configuration and admission precede heap creation. The direct queue,
//! compiler cache and loader are per-run services for both heap origins.
//! Only a fresh heap executes extension code. Both origins start user
//! execution with the configured budget and diagnostics.
//!
//! # See also
//! - [`crate::Runtime`] owns the isolate session.

use crate::*;

impl Runtime {
    pub(crate) fn validate_config(config: &RuntimeConfig) -> Result<(), OtterError> {
        if config.max_stack_depth == 0 {
            return Err(OtterError::Config {
                reason: ConfigError::InvalidStackDepth {
                    message: "max_stack_depth must be > 0".to_string(),
                },
            });
        }
        for (name, capacity) in [
            (
                "guaranteed completions",
                config.completion_capacities.guaranteed,
            ),
            (
                "host operations",
                config.completion_capacities.host_operations,
            ),
            ("timers", config.completion_capacities.timers),
        ] {
            if capacity > tokio::sync::Semaphore::MAX_PERMITS {
                return Err(OtterError::Config {
                    reason: ConfigError::InvalidCompletionCapacity {
                        message: format!(
                            "{name} capacity {capacity} exceeds the maximum {}",
                            tokio::sync::Semaphore::MAX_PERMITS
                        ),
                    },
                });
            }
        }
        // Hosted-module lookups take the first specifier match, so a
        // duplicate registration would silently shadow the later installer.
        // Surface the conflict at build time instead.
        let mut seen = std::collections::HashSet::new();
        for module in &config.hosted_modules {
            if !seen.insert(module.specifier()) {
                return Err(OtterError::HostedModule {
                    specifier: module.specifier().to_string(),
                    message: "registered more than once".to_string(),
                });
            }
        }
        Ok(())
    }

    pub(crate) fn from_config(config: RuntimeConfig) -> Result<Self, OtterError> {
        let admitted = Self::admit_config(config, RuntimeAdmissionKind::Direct)?;
        Self::from_config_with_task_spawner(admitted, None)
    }

    /// Validate `config`, then atomically reserve the complete role tuple
    /// before interpreter, event-loop, channel, or thread construction.
    pub(crate) fn admit_config(
        config: RuntimeConfig,
        kind: RuntimeAdmissionKind,
    ) -> Result<AdmittedRuntimeConfig, OtterError> {
        AdmittedRuntimeConfig::admit(config, kind)
    }

    /// Assemble a runtime around an isolate restored from `snapshot`,
    /// skipping the bootstrap and every surface installer: the image
    /// carries the fully-built realm, including the extension globals
    /// and the dynamic natives the installers would have created.
    ///
    /// In-process only — see
    /// [`otter_vm::Interpreter::from_isolate_snapshot`].
    ///
    /// # Errors
    /// Propagates config validation and image-restore failures.
    pub fn from_isolate_snapshot(snapshot: &RuntimeSnapshot) -> Result<Self, OtterError> {
        Self::from_isolate_snapshot_with(snapshot, SnapshotRuntimeOptions::default())
    }

    /// [`Self::from_isolate_snapshot`] with the per-isolate knobs a
    /// host actually varies per run. Everything else comes from the snapshot's
    /// donor configuration so captured native closures and runtime policy keep
    /// one authority. The snapshot donor account is mandatory.
    ///
    /// # Errors
    /// Propagates config validation and image-restore failures.
    pub fn from_isolate_snapshot_with(
        snapshot: &RuntimeSnapshot,
        options: SnapshotRuntimeOptions,
    ) -> Result<Self, OtterError> {
        let config = Self::snapshot_runtime_config(options, snapshot.donor_config.clone());
        let AdmittedRuntimeConfig {
            config,
            resource_leases,
            kind,
            ..
        } = Self::admit_config(config, RuntimeAdmissionKind::Direct)?;
        let runtime = Self::assemble(config, None, Some(&snapshot.isolate))?;
        Ok(runtime.with_admission(resource_leases, kind))
    }

    pub(super) fn snapshot_runtime_config(
        options: SnapshotRuntimeOptions,
        mut donor_config: RuntimeConfig,
    ) -> RuntimeConfig {
        donor_config.timeout = options.timeout;
        donor_config.max_heap_bytes = options.max_heap_bytes;
        donor_config.allow_blocking_atomics_wait = options.allow_blocking_atomics_wait;
        donor_config.jit_selection = options.jit_selection;
        donor_config
    }

    pub(crate) fn from_config_with_task_spawner(
        admitted: AdmittedRuntimeConfig,
        runtime_task_spawner: Option<RuntimeTaskSpawner>,
    ) -> Result<Self, OtterError> {
        let AdmittedRuntimeConfig {
            config,
            resource_leases,
            kind,
            template,
        } = admitted;
        let snapshot = match template {
            Some(template) => Some(template.for_restore()),
            None => config
                .startup_image
                .then(otter_vm::startup_image::StartupImage::of_this_executable)
                .flatten()
                .and_then(|image| {
                    image.snapshot(surface_fingerprint(&config)?, &config.resource_account)
                }),
        };
        let runtime = Self::assemble(config, runtime_task_spawner, snapshot.as_ref())?;
        Ok(runtime.with_admission(resource_leases, kind))
    }

    /// Build an isolate while its already-charged admission lease remains in
    /// the caller, so every bootstrap failure releases the slot exactly once.
    fn assemble(
        config: RuntimeConfig,
        runtime_task_spawner: Option<RuntimeTaskSpawner>,
        snapshot: Option<&otter_vm::snapshot::IsolateSnapshot>,
    ) -> Result<Self, OtterError> {
        let module_loader =
            RuntimeModuleLoaderState::new(config.loader.clone(), config.expose_internals);
        let completion_pool = completion_admission::CompletionAdmissionPool::new(
            config.resource_account.clone(),
            config.completion_capacities,
        );
        let commonjs = commonjs_config(&config, &module_loader, runtime_task_spawner.clone());
        let mut interp = if let Some(snapshot) = snapshot {
            Interpreter::from_isolate_snapshot_capped(
                snapshot,
                config.max_heap_bytes,
                &config.resource_account,
            )
            .map_err(|err| match err {
                otter_gc::ImageError::OutOfMemory(oom) => string_oom_to_error(oom),
                otter_gc::ImageError::Resource(error) => OtterError::Resource { error },
                other => OtterError::Internal {
                    code: DiagnosticCode::IsolateStart.as_str().to_string(),
                    message: format!("snapshot restore failed: {other}"),
                },
            })?
        } else {
            let mut interp = Interpreter::with_string_heap_cap(config.max_heap_bytes)?;
            // Fresh builtins live for the isolate's lifetime.
            interp.gc_heap_mut().set_tenure_all(true);
            interp
        };
        config.install_guest_inputs(&mut interp)?;
        interp.set_max_stack_depth(config.max_stack_depth);
        interp.insert_host_service(commonjs::CommonJsHost(Arc::clone(&commonjs)));
        interp.set_allow_blocking_atomics_wait(config.allow_blocking_atomics_wait);
        if snapshot.is_none() {
            interp.set_resource_account(config.resource_account.clone())?;
        } else {
            interp.set_work_budget(config.work_budget);
        }
        interp.set_console_sink(config.console_sink.clone());
        if let Some(hook) = config.promise_rejection_hook.clone() {
            interp.set_promise_rejection_hook(hook);
        }
        let layer_a_dynamic_imports = LayerADynamicImportQueue::default();
        let pending = snapshot
            .is_none()
            .then(|| realm::install_class_surfaces(&mut interp, &config))
            .transpose()?;
        // §19.4.1 / §20.2.1.1 — wire the compiler so `eval(src)` /
        // `new Function(...)` reach a real parse + compile path.
        let code_cache = lazy_body_cache::CodeCache::install(&mut interp, &config.hooks);
        interp.set_jit_debug_request(config.jit_debug);
        if let Some(factory) = &config.tracer_factory {
            interp.set_tracer(Some(factory.build()));
        }
        if let Some(interval) = config.cpu_profile_interval {
            interp.enable_cpu_profiler(interval);
        }
        interp.set_dynamic_import_loader(std::sync::Arc::new(LayerADynamicImportLoader {
            queue: layer_a_dynamic_imports.clone(),
            completion_pool,
        }));
        let enforce_direct_timeout = runtime_task_spawner.is_none();
        let mut runtime = Runtime {
            interp,
            code_cache,
            scripts_compiled: std::cell::Cell::new(0),
            config,
            enforce_direct_timeout,
            module_loader,
            source_maps: RuntimeSourceMapTable::default(),
            diagnostics: RuntimeDiagnosticsSink::default(),
            layer_a_dynamic_imports,
            web_dynamic_imports: Vec::new(),
            runtime_task_spawner,
            commonjs,
            pending_exit_code: None,
            worker_child_ready: false,
            restored_from_snapshot: snapshot.is_some(),
            admission_leases: None,
        };
        if runtime.restored_from_snapshot {
            runtime.configure_execution();
        }
        if runtime.config.install_process_global {
            process::install_global(&mut runtime)?;
        }
        if let Some(pending) = pending {
            if runtime.config.expose_gc {
                install_expose_gc_global(&mut runtime.interp)?;
            }
            if runtime.config.install_worker_global {
                worker::install_main_worker_globals(&mut runtime)?;
            }
            realm::install_realm_globals(
                &mut runtime.interp,
                &runtime.config,
                runtime.runtime_task_spawner.as_ref(),
            )?;
            runtime.run_realm_scripts(pending)?;
            runtime.configure_execution();
            runtime.interp.gc_heap_mut().set_tenure_all(false);
            runtime.interp.reset_work_budget_stats();
            runtime.interp.set_work_budget(runtime.config.work_budget);
        } else {
            if runtime.config.install_worker_global {
                worker::insert_main_worker_host(&mut runtime);
            }
            for installer in &runtime.config.realm_installers {
                installer.install_run_services(
                    &mut runtime.interp,
                    &runtime.config.capabilities,
                    &runtime.config.hooks,
                    runtime.runtime_task_spawner.clone(),
                )?;
            }
        }
        Ok(runtime)
    }

    fn configure_execution(&mut self) {
        // Fresh construction runs trusted installers before the user execution
        // tier policy is installed. Bootstrap therefore avoids compiler tier
        // decisions; calls made after the runtime is returned use the
        // configured compiler.
        self.interp
            .set_jit_compiler_threads(self.config.jit_compile_threads);
        if self.config.gc_trace {
            let _ = self
                .interp
                .gc_heap_mut()
                .start_gc_pause_capture(GC_TRACE_RECORDS);
        }
        match self.config.jit_selection {
            JitSelection::ProductionTiered => {
                self.interp.set_jit_compiler(Some(std::sync::Arc::new(
                    otter_jit::OtterJitCompiler::production_tiered(),
                )));
            }
            JitSelection::Template => {
                self.interp.set_jit_compiler(Some(std::sync::Arc::new(
                    otter_jit::OtterJitCompiler::template_only(),
                )));
            }
            JitSelection::InterpreterOnly => {}
        }
    }

    fn run_realm_scripts(&mut self, pending: realm::PendingRealmScripts) -> Result<(), OtterError> {
        // Extensions see every native global. Class glue sees the completed extensions.
        for (name, script) in pending.extension_js {
            let installed = self.run_bootstrap(name, static_bootstrap::Script::Bundle(script));
            installed.map_err(|err| OtterError::Internal {
                code: DiagnosticCode::GlobalClassBootstrap.as_str().to_string(),
                message: format!("extension `{name}` globals failed: {err}"),
            })?;
        }
        if pending.class_js.is_empty() {
            return Ok(());
        }
        let cache = self
            .config
            .hooks
            .compile_hook()
            .is_none()
            .then(compile_cache::CompileCache::user_default)
            .flatten();
        for (name, source) in pending.class_js {
            self.run_bootstrap(
                name,
                static_bootstrap::Script::Class {
                    source,
                    cache: cache.as_ref(),
                    metadata_budget: otter_compiler::MAX_COMPILED_METADATA_BYTES,
                },
            )
            .map_err(|err| OtterError::Internal {
                code: DiagnosticCode::GlobalClassBootstrap.as_str().to_string(),
                message: format!("class `{name}` attached JS glue failed: {err}"),
            })?;
        }
        Ok(())
    }

    pub(super) fn run_bootstrap(
        &mut self,
        name: &str,
        script: static_bootstrap::Script<'_>,
    ) -> Result<(), OtterError> {
        let url = format!("<bootstrap:{name}>");
        let context = static_bootstrap::prepare(
            &mut self.interp,
            &self.config.hooks,
            script,
            &url,
            Some((&self.source_maps, &self.scripts_compiled)),
        )?;
        let outcome = checkpoint::run_rooted(&mut self.interp, &context);
        match self.settle_direct_turn(outcome)? {
            Ok(root) => {
                self.interp.persistent_root_remove(root);
                Ok(())
            }
            Err(otter_vm::RunError {
                error: otter_vm::VmError::Exit { .. },
                ..
            }) => Ok(()),
            Err(error) => Err(enrich_runtime_diagnostic_with_cause(
                &mut self.interp,
                map_vm_error(error),
            )),
        }
    }

    pub(super) fn with_admission(
        mut self,
        resource_leases: otter_resource::ResourceLeaseSet,
        kind: RuntimeAdmissionKind,
    ) -> Self {
        debug_assert!(self.admission_leases.is_none());
        debug_assert_eq!(resource_leases.amount(ResourceClass::Isolates), 1);
        debug_assert_eq!(
            resource_leases.amount(ResourceClass::Workers),
            if kind == RuntimeAdmissionKind::WorkerThread {
                1
            } else {
                0
            }
        );
        debug_assert_eq!(
            resource_leases.amount(ResourceClass::WorkerStackBytes),
            if kind == RuntimeAdmissionKind::Direct {
                0
            } else {
                admission::RUNTIME_THREAD_STACK_BYTES as u64
            }
        );
        self.admission_leases = Some(resource_leases);
        self
    }
}
