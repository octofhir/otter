//! Host preparation of ECMAScript module environments.
//!
//! # Contents
//! - [Origin] selects the lifetime and entry metadata of each admitted graph.
//! - Allocation and installation for ordinary, hosted and CommonJS modules.
//! - Per-module import metadata and final resolution of contested host names.
//!
//! # Invariants
//! - Each realm has one record per URL. Hosts publish completed environments
//!   before any source in the graph, including members of import cycles.
//! - Successful installations are published immediately. A later failed
//!   installer never publishes its own record or rolls back earlier ones.
//! - Native errors are projected by the caller in the active realm.
//!
//! # See also
//! - [crate::hosted_completion] and [crate::module_execution].

use otter_vm::{
    ExecutionContext, Interpreter, NativeCallInfo, NativeCtx, NativeError, Value, ValueWindow,
};

use crate::hosted_completion::InstallError;
use crate::module_graph::{LinkedProgram, ModulePhaseTimings};

/// Static entries stay pinned. An import may be reclaimed after its last
/// live reference disappears. Only the main entry sets Node's import.meta.main.
pub(super) enum Origin {
    Main,
    Realm,
    Import,
}

impl LinkedProgram {
    /// Bind one verified graph to its active realm and publish its records.
    /// Entry execution and promise settlement both use these same records.
    pub(super) fn instantiate(
        self,
        interp: &mut Interpreter,
        commonjs: &std::sync::Arc<crate::commonjs::CjsConfig>,
        origin: Origin,
        timings: Option<&mut ModulePhaseTimings>,
    ) -> Result<(ExecutionContext, String), InstallError> {
        let sources = otter_vm::source_registry::SourceRegistry::new(
            self.module_sources,
            &interp.resource_account(),
        )
        .map_err(|error| InstallError::Link(error.into()))?;
        let start = timings.is_some().then(std::time::Instant::now);
        let context = match origin {
            Origin::Main | Origin::Realm => interp.link_verified_module(self.module, sources),
            Origin::Import => interp.link_evictable_verified_module(self.module, sources),
        }
        .map_err(|error| InstallError::Link(error.into()))?;
        if let (Some(timings), Some(start)) = (timings, start) {
            timings.compile_time_ns = timings
                .compile_time_ns
                .saturating_add(crate::module_graph::duration_ns(start.elapsed()));
        }
        let main = matches!(origin, Origin::Main).then_some(self.entry_url.as_str());
        allocate_for_module_inits(
            interp,
            &context,
            commonjs,
            main,
            self.hosts,
            self.resolved_exports,
        )
        .map_err(InstallError::Host)?;
        Ok((context, self.entry_url))
    }
}

/// One metadata object for the module's entire lifetime, including hoisted
/// closures. The local loader keys files by their native canonical path
/// prefixed with `file://`. Serialize that path as a URL for Node while
/// keeping filename and dirname in native path form.
fn import_meta<'s>(
    scope: &mut otter_vm::NativeScope<'s, '_>,
    key: &str,
    node_main: Option<bool>,
) -> Result<otter_vm::Local<'s>, NativeError> {
    let meta = scope.bare_object()?;
    let url = crate::web_modules::strip_inline_marker(key);
    let file = node_main
        .and_then(|_| url.strip_prefix("file://"))
        .map(std::path::Path::new)
        .filter(|path| path.is_absolute());
    let href = file.and_then(|path| url::Url::from_file_path(path).ok());
    let value = scope.string(href.as_ref().map_or(url, url::Url::as_str))?;
    scope.set(meta, "url", value)?;
    // Capture the loader key, not the mutable public URL or the caller's frame.
    let key = if href.is_some() {
        scope.string(url)?
    } else {
        value
    };
    let resolve = scope.native_with_captures("resolve", 1, &[key], resolve_meta)?;
    scope.set(meta, "resolve", resolve)?;
    if let Some(main) = node_main {
        let value = scope.boolean(main);
        scope.set(meta, "main", value)?;
    }
    if let Some(path) = file {
        let filename = scope.string(&path.to_string_lossy())?;
        scope.set(meta, "filename", filename)?;
        let dirname = scope.string(&path.parent().unwrap_or(path).to_string_lossy())?;
        scope.set(meta, "dirname", dirname)?;
    }
    Ok(meta)
}

/// The ECMAScript call machinery supplies evaluated arguments. Coercion
/// can re-enter JS and throw, so retain only owned text across that call.
fn resolve_meta(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
    captures: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    const NAME: &str = "import.meta.resolve";
    let referrer = crate::runtime_arg_to_string(captures, 0, ctx.heap());
    let crate::commonjs::CommonJsHost(host) =
        ctx.host_service().ok_or(NativeError::InvalidOperand)?;
    ctx.scope(|scope| {
        let mut cx = otter_vm::marshal::MarshalCx::new(scope);
        let value = cx.park(args.first().unwrap_or(Value::UNDEFINED));
        let units = cx
            .to_string_units(value)
            .map_err(|err| err.into_native(NAME))?;
        let specifier = String::from_utf16(&units).map_err(|_| {
            crate::runtime_type_error(NAME, "unpaired surrogate in module specifier")
        })?;
        let url = host
            .resolver
            .resolve_meta(&specifier, &referrer)
            .map_err(|err| crate::runtime_type_error(NAME, err.to_string()))?;
        let result = cx.string(&url).map_err(|err| err.into_native(NAME))?;
        Ok(cx.escape(result))
    })
}

/// Instantiate only new canonical URLs in the requesting realm.
fn allocate_for_module_inits(
    interp: &mut Interpreter,
    context: &ExecutionContext,
    commonjs: &std::sync::Arc<crate::commonjs::CjsConfig>,
    entry: Option<&str>,
    hosts: Vec<String>,
    mut exports: std::collections::BTreeMap<String, crate::module_graph::LinkedExports>,
) -> Result<(), NativeError> {
    // The importing graph's context: a CommonJS-only builtin's namespace
    // is synthesized by running its loader and enumerating its exports.
    NativeCtx::with_host_context(
        interp,
        NativeCallInfo::default_call(),
        Some(context),
        |ctx| {
            ctx.scope(|mut scope| {
                for url in hosts {
                    if scope.has_module_env(&url) {
                        continue;
                    }
                    let hosted = commonjs
                        .hosted
                        .iter()
                        .copied()
                        .find(|host| host.specifier() == url)
                        .ok_or(NativeError::InvalidOperand)?;
                    let env = if hosted.commonjs_value_install().is_some() {
                        synthesize_commonjs_namespace(&mut scope, &url, commonjs)?
                    } else {
                        install_namespace(&mut scope, hosted, commonjs)?
                    };
                    scope.register_host_module(&url, env)?;
                }
                let mut host_names = std::collections::BTreeMap::new();
                for init in context.module_inits() {
                    let installed = scope.has_module_env(&init.url);
                    // Validate even a new import of an already installed URL.
                    let table = exports
                        .remove(&init.url)
                        .ok_or(NativeError::InvalidOperand)?
                        .instantiate(&mut scope, &init.url, installed, &mut host_names)?;
                    if installed {
                        continue;
                    }
                    let env = scope.bare_object()?;
                    let main = commonjs
                        .node_enabled
                        .then_some(entry == Some(init.url.as_str()));
                    scope.register_module_env(init, env, table, |scope| {
                        import_meta(scope, &init.url, main)
                    })?;
                }
                Ok(())
            })
        },
    )
}

/// A namespace-only host supplies its own default whether require or import
/// reaches it first. Callers publish only after their installation succeeds.
pub(super) fn install_namespace<'s>(
    scope: &mut otter_vm::NativeScope<'s, '_>,
    hosted: crate::HostedModule,
    config: &crate::commonjs::CjsConfig,
) -> Result<otter_vm::Local<'s>, NativeError> {
    let install = hosted
        .namespace_install()
        .ok_or(NativeError::InvalidOperand)?;
    let namespace = install(
        scope,
        &config.capabilities,
        config.runtime_task_spawner.clone(),
    )?;
    scope.set(namespace, "default", namespace)?;
    Ok(namespace)
}

/// Build the ESM namespace for a builtin that publishes only a CommonJS value.
///
/// The value is produced by the CommonJS loader itself, so the builtin's own
/// `require` graph runs exactly as it does for `require()`. `default` is that
/// value and every own enumerable string key becomes a named export, which is
/// how Node presents a CommonJS-backed builtin to an `import`. An `import` is
/// user code, so it reaches the builtins a user `require` reaches.
fn synthesize_commonjs_namespace<'scope>(
    scope: &mut otter_vm::NativeScope<'scope, '_>,
    specifier: &str,
    commonjs: &std::sync::Arc<crate::commonjs::CjsConfig>,
) -> Result<otter_vm::Local<'scope>, NativeError> {
    let exports =
        crate::commonjs::cjs_load_user_builtin(scope, commonjs, specifier)?.ok_or_else(|| {
            crate::runtime_type_error("import", format!("no builtin module named '{specifier}'"))
        })?;
    let namespace = scope.bare_object()?;
    scope.set(namespace, "default", exports)?;
    for key in scope.enumerable_own_string_keys(exports)? {
        if key == "default" {
            continue;
        }
        let value = scope.get(exports, &key)?;
        scope.set(namespace, &key, value)?;
    }
    Ok(namespace)
}

#[cfg(test)]
mod completion_tests;
