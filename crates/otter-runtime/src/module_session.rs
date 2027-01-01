//! Loader, source maps and diagnostic state owned by a runtime session.
//!
//! # Contents
//! - Entry-aware resolver configuration and source-map publication.
//!
//! # Invariants
//! - A runtime session owns the loader and source mappings used by its executions.
//! - Normal source-map publication shares ordered span bytes with bytecode.
//!
//! # See also
//! - [`crate::module_graph`] builds the linked modules.

use crate::*;

#[derive(Debug, Clone)]
pub(super) struct RuntimeModuleLoaderState {
    pub(super) configured: Option<module_loader::LoaderConfig>,
    /// `--expose-internals`, which decides the builtins an `import` reaches.
    expose_internals: bool,
}

impl RuntimeModuleLoaderState {
    pub(super) fn new(
        configured: Option<module_loader::LoaderConfig>,
        expose_internals: bool,
    ) -> Self {
        Self {
            configured,
            expose_internals,
        }
    }

    pub(super) fn for_entry(
        &self,
        entry_path: &Path,
        hosted_modules: &[HostedModule],
        capabilities: &CapabilitySet,
        hooks: &RuntimeHooks,
        resource_account: &ResourceAccount,
    ) -> module_loader::ModuleLoader {
        let base_dir = entry_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
        self.for_base_dir(
            base_dir,
            hosted_modules,
            capabilities,
            hooks,
            resource_account,
        )
    }

    /// A loader whose referrer-less requests resolve from `base_dir`, unless
    /// the embedder configured its own.
    pub(super) fn for_base_dir(
        &self,
        base_dir: PathBuf,
        hosted_modules: &[HostedModule],
        capabilities: &CapabilitySet,
        hooks: &RuntimeHooks,
        resource_account: &ResourceAccount,
    ) -> module_loader::ModuleLoader {
        let mut cfg = match &self.configured {
            Some(cfg) => cfg.clone(),
            None => module_loader::LoaderConfig::new(base_dir),
        };
        // An `import` is always user code: the builtins' internal ids name no
        // module for it, unless `--expose-internals` opened them.
        cfg.hosted_specifiers.extend(
            hosted_modules
                .iter()
                .copied()
                .filter(|module| {
                    module.supports_esm()
                        && commonjs::user_may_load(module.specifier(), self.expose_internals)
                })
                .map(|module| module.specifier().to_string()),
        );
        // Keep module resolution on the same capability boundary as every
        // other host API. Hooks receive complete URL + initiator data while
        // the default policy remains the configured host allowlist.
        cfg.capabilities = capabilities.clone();
        cfg.capability_hooks = hooks.clone();
        cfg.resource_account = resource_account.clone();
        module_loader::ModuleLoader::with_config(cfg)
    }
}

/// What decides the heap a bootstrap builds: this executable's build and
/// the API surface, not the run. A startup image restores only for a
/// configuration with the same fingerprint as the one that wrote it; an
/// executable with no linker build identity has none.
pub(super) fn surface_fingerprint(config: &RuntimeConfig) -> Option<u64> {
    let build = otter_vm::startup_image::build_identity()?;
    let mut surface = String::new();
    for byte in build {
        surface.push_str(&format!("{byte:02x}"));
    }
    surface.push('|');
    for extension in &config.extensions {
        surface.push_str(extension.name);
        surface.push(',');
    }
    surface.push_str(&format!(
        "|{} classes|{} realm installers|{} hosted|commonjs {}|process {}|worker {}|gc {}|{}",
        config.global_classes.len(),
        config.realm_installers.len(),
        config.hosted_modules.len(),
        config.commonjs_enabled,
        config.install_process_global,
        config.install_worker_global,
        config.expose_gc,
        env!("CARGO_PKG_VERSION"),
    ));
    Some(
        surface
            .bytes()
            .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
                (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
            }),
    )
}

/// The one CommonJS configuration every `require` of a runtime shares, so
/// they resolve through one loader and its file-system cache.
pub(super) fn commonjs_config(
    config: &RuntimeConfig,
    module_loader: &RuntimeModuleLoaderState,
    runtime_task_spawner: Option<RuntimeTaskSpawner>,
) -> Arc<commonjs::CjsConfig> {
    Arc::new(commonjs::CjsConfig {
        node_enabled: config.commonjs_enabled,
        capabilities: config.capabilities.clone(),
        hosted: config.hosted_modules.clone(),
        runtime_task_spawner,
        addon_loader: config.commonjs_addon_loader,
        report_watch_dependencies: commonjs::watch_reporting_requested(),
        expose_internals: config.expose_internals,
        resolver: module_loader.for_base_dir(
            config.process_cwd.clone(),
            &config.hosted_modules,
            &config.capabilities,
            &config.hooks,
            &config.resource_account,
        ),
    })
}

/// The latest compilation of each source publishes its entire local function
/// table at once. Live VM frames use their own bytecode after relocation.
#[derive(Debug, Default)]
pub(super) struct RuntimeSourceMapTable {
    pub(super) by_module_url: RefCell<BTreeMap<String, Arc<Vec<otter_bytecode::SpanTable>>>>,
}

impl RuntimeSourceMapTable {
    pub(super) fn record_linked(&self, linked: &module_graph::LinkedProgram) {
        for metadata in &linked.metadata {
            self.record_compiled_metadata(metadata);
        }
    }

    pub(super) fn record_compiled_metadata(&self, metadata: &CompiledModuleMetadata) {
        self.by_module_url.borrow_mut().insert(
            metadata.source_url.clone(),
            Arc::clone(&metadata.function_spans),
        );
    }

    pub(super) fn resolve_frame_span(
        &self,
        module_url: &str,
        function_id: u32,
        pc: u32,
    ) -> Option<(u32, u32)> {
        let sources = self.by_module_url.borrow();
        let spans = sources.get(module_url)?.get(function_id as usize)?;
        // Cache hits can publish before the lazy verifier visits this function.
        if !spans.verify_order() {
            return None;
        }
        spans.span_at(pc)
    }

    #[cfg(test)]
    pub(super) fn contains_module(&self, module_url: &str) -> bool {
        self.by_module_url.borrow().contains_key(module_url)
    }
}

#[derive(Debug, Default)]
pub(super) struct RuntimeDiagnosticsSink {
    emitted: RefCell<Vec<Diagnostic>>,
}

impl RuntimeDiagnosticsSink {
    pub(super) fn emit(&self, hooks: &RuntimeHooks, diagnostic: &Diagnostic) {
        self.emitted.borrow_mut().push(diagnostic.clone());
        if let Some(hook) = hooks.diagnostic_hook() {
            hook.emit_diagnostic(diagnostic);
        }
    }
}
