//! Dynamic module loading and settlement in the requesting realm.
//!
//! # Contents
//! Resolution, linking and settlement in the default and additional realms.
//!
//! # Invariants
//! Resolution and graph preparation use the host loader once per request.
//! The token selects the realm for cache lookup, evaluation and settlement.
//! A cache hit skips loading only. The VM evaluates the record and resolves
//! the original promise, including when the entry is a hosted wrapper.
//! No VM value leaves that realm during delivery.
//!
//! # See also
//! - [`crate::Runtime`] owns the isolate session.

use crate::*;
use otter_vm::dynamic_import::LinkedImport;

impl Runtime {
    /// Cancel one pending dynamic import when its admitted host completion can
    /// no longer be delivered. This removes the registry's GC root without
    /// running JavaScript in an already-finalized process.
    pub(crate) fn cancel_dynamic_import(&mut self, token: u64) -> bool {
        self.interp.cancel_dynamic_import(token)
    }

    /// Install the host-side dynamic-import scheduler. Wired by
    /// the isolate runner so `Op::ImportNamespaceDynamic` can
    /// reach the loader through the runtime inbox.
    pub fn install_dynamic_import_loader(&mut self, loader: otter_vm::DynamicImportLoaderHandle) {
        self.interp.set_dynamic_import_loader(loader);
    }

    /// Begin loading a dynamic import on the isolate thread.
    ///
    /// File-backed modules are loaded, compiled, evaluated, and
    /// settled before this returns. HTTPS modules are only resolved
    /// and capability-checked here; network I/O is deferred to the
    /// host service and returns later as owned source text.
    pub(crate) fn begin_dynamic_import(
        &mut self,
        token: u64,
        specifier: &str,
        referrer: &str,
        attr_type: Option<&str>,
    ) -> Result<DynamicImportBegin, OtterError> {
        if self.interp.dynamic_import_realm_id(token).is_none() {
            return Ok(DynamicImportBegin::Settled);
        }
        match self.load_dynamic_module(token, specifier, referrer, attr_type) {
            Ok(result) => Ok(result),
            Err(DynLoadError::Fatal(err)) => Err(err),
            Err(err) => self
                .reject_dynamic_import(token, err)
                .map(|_| DynamicImportBegin::Settled),
        }
    }

    pub(super) fn reject_dynamic_import(
        &mut self,
        token: u64,
        error: DynLoadError,
    ) -> Result<bool, OtterError> {
        let exit = &mut self.pending_exit_code;
        self.interp
            .with_dynamic_import_realm(token, |interp| {
                Ok(settle_dynamic_import_on(interp, token, Err(error), exit))
            })
            .map_err(realm::map_realm_vm_error)?
            .unwrap_or(Ok(false))
    }

    /// Remote and local graphs share the same evaluation and delivery.
    pub(crate) fn complete_dynamic_import_prepared(
        &mut self,
        token: u64,
        target_url: &str,
        linked: Result<module_graph::LinkedProgram, module_graph::GraphError>,
    ) -> Result<bool, OtterError> {
        if self.interp.dynamic_import_realm_id(token).is_none() {
            return Ok(false);
        }
        match linked {
            Ok(linked) => self.evaluate_dynamic_linked_module(token, target_url, linked),
            Err(error) => self.reject_dynamic_import(
                token,
                DynLoadError::from_graph_error(&error, error.to_string()),
            ),
        }
    }

    fn load_dynamic_module(
        &mut self,
        token: u64,
        specifier: &str,
        referrer: &str,
        attr_type: Option<&str>,
    ) -> Result<DynamicImportBegin, DynLoadError> {
        let (entry_for_loader, referrer_opt) = dynamic_import_origin(referrer).map_err(|e| {
            DynLoadError::type_error(format!("dynamic import: cwd lookup failed: {e}"))
        })?;
        let loader = self.module_loader_for_entry(&entry_for_loader);
        let target_url = loader
            .resolve(specifier, referrer_opt)
            .map_err(|error| DynLoadError::unresolved(specifier, &error))?;
        // Attributed imports use a wrapper whose static edge carries the type.
        let synthetic = attr_type.map(|kind| format!("otter-attr-dynamic:{kind}:{target_url}"));
        let key = synthetic.as_deref().unwrap_or(&target_url);
        let exit = &mut self.pending_exit_code;
        let handled = self
            .interp
            .with_dynamic_import_realm(token, |interp| {
                if interp.module_env(key).is_none() {
                    return Ok(Ok(false));
                }
                Ok(settle_dynamic_import_on(
                    interp,
                    token,
                    Ok(LinkedImport::direct(key)),
                    exit,
                ))
            })
            .map_err(|err| DynLoadError::Fatal(realm::map_realm_vm_error(err)))?
            .unwrap_or(Ok(true))
            .map_err(DynLoadError::Fatal)?;
        if handled {
            return Ok(DynamicImportBegin::Settled);
        }

        let linked = if let Some(kind) = attr_type {
            let synthetic_url = key;
            let specifier_literal =
                serde_json::to_string(&target_url).unwrap_or_else(|_| "\"\"".to_string());
            let type_literal = serde_json::to_string(kind).unwrap_or_else(|_| "\"\"".to_string());
            let text = format!(
                "import __otterData from {specifier_literal} with {{ type: {type_literal} }};\n\
                 export default __otterData;\n"
            );
            let text = module_loader::admit_source(loader.resource_account(), synthetic_url, text)
                .map_err(module_graph::GraphError::Loader)
                .map_err(|e| DynLoadError::from_graph_error(&e, synthetic_url))?;
            let entry = module_loader::ResolvedSource {
                url: synthetic_url.to_owned(),
                kind: SourceKind::JavaScript,
                jsx: None,
                text,
            };
            module_graph::load_program_source(&loader, entry)
        } else if module_loader::is_http_url(&target_url)
            || (loader.web_modules().is_some() && !module_loader::is_data_url(&target_url))
        {
            return Ok(DynamicImportBegin::FetchHttps { target_url });
        } else if loader.is_hosted_url(&target_url) {
            hosted_completion::prepare_dynamic_graph(&loader, &target_url)
        } else if module_loader::is_data_url(&target_url) {
            let entry = loader.load_resolved(target_url.clone()).map_err(|e| {
                DynLoadError::from_graph_error(
                    &module_graph::GraphError::from(e),
                    format!("dynamic import: load failed for \"{target_url}\""),
                )
            })?;
            module_graph::load_program_source(&loader, entry)
        } else {
            let target_path = url_to_path(&target_url).ok_or_else(|| {
                DynLoadError::type_error(format!(
                    "dynamic import: target is not a file:// URL: \"{target_url}\""
                ))
            })?;
            module_graph::load_imported_module(&loader, &target_path)
        }
        .map_err(|e| {
            DynLoadError::from_graph_error(
                &e,
                format!("dynamic import: load failed for \"{target_url}\": {e:?}"),
            )
        })?;
        self.evaluate_dynamic_linked_module(token, key, linked)
            .map_err(DynLoadError::Fatal)?;
        Ok(DynamicImportBegin::Settled)
    }

    fn evaluate_dynamic_linked_module(
        &mut self,
        token: u64,
        target_url: &str,
        mut linked: module_graph::LinkedProgram,
    ) -> Result<bool, OtterError> {
        self.adopt_web_module_bodies(&mut linked);
        self.source_maps.record_linked(&linked);
        self.report_watch_imports(linked.module_sources.keys().map(String::as_str));
        let exit = &mut self.pending_exit_code;
        let commonjs = &self.commonjs;
        self.interp
            .with_dynamic_import_realm(token, |interp| {
                let entry = install_dynamic_module(interp, commonjs, linked);
                let outcome = match entry {
                    Ok(ref entry) => Ok(LinkedImport {
                        entry,
                        target: target_url,
                    }),
                    Err(error) => Err(error),
                };
                Ok(settle_dynamic_import_on(interp, token, outcome, exit))
            })
            .map_err(realm::map_realm_vm_error)?
            .unwrap_or(Ok(false))
    }
}

/// Where a dynamic `import()` resolves its specifier from: the file the
/// loader is built for, and the referrer a relative specifier is relative to.
///
/// A referrer naming a file — or a document fetched over HTTP — resolves
/// against itself. Anything else (`<eval>`, a hosted builtin, a synthesized
/// wrapper) has no file of its own, so a specifier written there resolves the
/// way Node resolves one written under `--eval`: as though it were written in
/// a file sitting in the working directory.
fn dynamic_import_origin(referrer: &str) -> std::io::Result<(std::path::PathBuf, Option<&str>)> {
    if !referrer.is_empty() {
        if module_loader::is_http_url(referrer) {
            return Ok((std::path::PathBuf::from("."), Some(referrer)));
        }
        if let Some(path) = url_to_path(referrer) {
            return Ok((path, Some(referrer)));
        }
    }
    std::env::current_dir().map(|cwd| (cwd.join("[eval]"), None))
}

/// Convert a `file://` URL back into a filesystem path. Returns
/// `None` for any other scheme (e.g. `https://`) — dynamic
/// imports targeting non-`file://` URLs use a separate fetch
/// path inside [`Runtime::load_dynamic_module`].
pub(crate) fn url_to_path(url: &str) -> Option<std::path::PathBuf> {
    if let Some(trimmed) = url.strip_prefix("file://") {
        return Some(std::path::PathBuf::from(trimmed));
    }
    // A CommonJS module's referrer is its filesystem path; dynamic `import()`
    // is legal there and resolves against that file exactly as a URL one.
    if std::path::Path::new(url).is_absolute() {
        return Some(std::path::PathBuf::from(url));
    }
    None
}

/// Publish each initializer once. Evaluation belongs to the VM, including
/// when an earlier graph linked the target without running its body.
fn install_dynamic_module(
    interp: &mut Interpreter,
    commonjs: &Arc<commonjs::CjsConfig>,
    linked: module_graph::LinkedProgram,
) -> Result<String, DynLoadError> {
    let sources = otter_vm::source_registry::SourceRegistry::new(
        linked.module_sources,
        &interp.resource_account(),
    )
    .map_err(|error| DynLoadError::Fatal(OtterError::from(error)))?;
    let context = interp
        .link_evictable_verified_module(linked.module, sources)
        .map_err(|error| DynLoadError::Fatal(OtterError::from(error)))?;
    crate::module_records::allocate_for_module_inits(
        interp,
        &context,
        commonjs,
        None,
        linked.resolved_exports,
    )
    .map_err(|error| hosted_completion::into_dynamic(interp, error))?;
    Ok(linked.entry_url)
}

/// Deliver exactly once inside the requesting realm.
fn settle_dynamic_import_on(
    interp: &mut Interpreter,
    token: u64,
    outcome: Result<LinkedImport<'_>, DynLoadError>,
    pending_exit: &mut Option<u8>,
) -> Result<bool, OtterError> {
    let outcome = match outcome {
        Ok(import) => Ok(import),
        Err(DynLoadError::Fatal(err)) => return Err(err),
        Err(DynLoadError::Thrown(value)) => Err(value),
        Err(DynLoadError::Diagnostic {
            kind,
            code,
            message,
        }) => Err(dynamic_import_error::allocate(
            interp, kind, code, &message,
        )?),
    };
    let delivered = interp
        .settle_dynamic_import(token, outcome)
        .map_err(map_vm_error)?;
    if delivered && let Err(err) = interp.drain_microtasks(|_, _| Ok(false)) {
        if let otter_vm::VmError::Exit { code } = err.error {
            *pending_exit = Some(code);
        } else {
            return Err(enrich_runtime_diagnostic_with_cause(
                interp,
                map_vm_error(err),
            ));
        }
    }
    Ok(delivered)
}

/// What `import()` of a specifier the loader could not resolve rejects with:
/// the error Node throws for it when the loader's reason has one — an unknown
/// builtin, a missing package — and the engine's own description otherwise.
fn unresolved_import(
    specifier: &str,
    error: &module_loader::LoaderError,
) -> (otter_vm::ErrorKind, Option<&'static str>, String) {
    match error.node_error() {
        Some((code, message)) => (otter_vm::ErrorKind::Error, Some(code), message),
        None => (
            otter_vm::ErrorKind::TypeError,
            None,
            format!("dynamic import: cannot resolve \"{specifier}\": {error}"),
        ),
    }
}

pub(super) enum DynLoadError {
    Diagnostic {
        kind: otter_vm::ErrorKind,
        /// Node's `code` for the failure, when Node gives it one.
        code: Option<&'static str>,
        message: String,
    },
    Thrown(otter_vm::Value),
    Fatal(OtterError),
}

impl DynLoadError {
    pub(super) fn diagnostic(kind: otter_vm::ErrorKind, message: impl Into<String>) -> Self {
        Self::Diagnostic {
            kind,
            code: None,
            message: message.into(),
        }
    }

    pub(super) fn type_error(message: impl Into<String>) -> Self {
        Self::diagnostic(otter_vm::ErrorKind::TypeError, message)
    }

    /// `import()` of a specifier the loader could not resolve.
    pub(super) fn unresolved(specifier: &str, error: &module_loader::LoaderError) -> Self {
        let (kind, code, message) = unresolved_import(specifier, error);
        Self::Diagnostic {
            kind,
            code,
            message,
        }
    }

    pub(super) fn from_graph_error(
        err: &module_graph::GraphError,
        message: impl Into<String>,
    ) -> Self {
        match err {
            module_graph::GraphError::Loader(module_loader::LoaderError::Resource { error }) => {
                return Self::Fatal(OtterError::Resource {
                    error: error.clone(),
                });
            }
            module_graph::GraphError::InvalidBytecode(_) => {
                return Self::Fatal(crate::map_graph_error(err.clone()));
            }
            module_graph::GraphError::Interrupted => return Self::Fatal(OtterError::Interrupted),
            module_graph::GraphError::Loader(error) => {
                if let Some((code, message)) = error.node_error() {
                    return Self::Diagnostic {
                        kind: otter_vm::ErrorKind::Error,
                        code: Some(code),
                        message,
                    };
                }
            }
            _ => {}
        }
        let kind = err.exception_kind();
        Self::diagnostic(kind, message)
    }
}
