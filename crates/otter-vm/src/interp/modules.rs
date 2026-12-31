//! Module environments, namespace objects and host import settlement.
//!
//! # Contents
//! - Resolve cross-module bindings and enumerate live namespace exports.
//! - Settle a pending host import on the requesting runtime turn.
//!
//! # Invariants
//! - A namespace allocation failure retains its allocator cause and never
//!   publishes a cache entry. Absence means an unknown environment.
//! - Host imports hand off their token once to Promise resolution or to
//!   the reaction on the evaluation gate in the requesting realm.
//! - Namespace reads and descriptor queries share one live binding and TDZ check.
//!
//! # See also
//! [crate::module_records] and [crate::module_ops].

#![forbid(unsafe_code)]
#![allow(unused_imports)]
use crate::*;

impl Interpreter {
    /// Take a host request once and evaluate it through the same path as
    /// an import resolved by bytecode. The requesting turn owns the promise
    /// across evaluation, including calls into a different linked graph.
    ///
    /// # Errors
    /// Propagates terminal failures with the original frames and detail.
    pub fn settle_dynamic_import(
        &mut self,
        token: u64,
        outcome: Result<crate::dynamic_import::LinkedImport<'_>, Value>,
    ) -> Result<bool, RunError> {
        let Some((promise, context)) = self.dynamic_import_registry_mut().take(token) else {
            return Ok(false);
        };
        match outcome {
            Err(reason) => promise_dispatch::reject_promise(self, promise, reason, Some(&context)),
            Ok(import) => self.with_handle_scope(|vm, scope| {
                let pending = vm.scoped_value(scope, Value::promise(promise));
                NativeCtx::with_host_context(
                    vm,
                    NativeCallInfo::default_call(),
                    Some(&context),
                    |ctx| {
                        ctx.with_turn_parts(|vm, stack| {
                            vm.evaluate_linked_import(stack, &context, pending, import)
                                .map_err(|err| err.into_run_error(vm))
                        })
                    },
                )
            })?,
        }
        Ok(true)
    }

    /// Look up the cached namespace object for a host-installed builtin
    /// module specifier (e.g. `otter:kv`). The cache survives
    /// [`Self::reset_module_state`], so every loader (ESM graph, CommonJS
    /// `require`) observes the identical namespace for the isolate's life.
    #[must_use]
    pub fn host_module_env_cached(&self, specifier: &str) -> Option<JsObject> {
        self.cached_roots()
            .realm
            .host_module_env_cache
            .get(specifier)
            .map(gc_trace::RootCell::get)
    }

    /// Record a freshly installed builtin-module namespace so later loads of
    /// `specifier` — from any loader, in any later program run — reuse it
    /// instead of re-running the installer.
    pub fn cache_host_module_env(&mut self, specifier: std::sync::Arc<str>, env: JsObject) {
        self.cached_roots_mut()
            .realm
            .host_module_env_cache
            .insert(specifier, gc_trace::RootCell::new(env));
    }

    /// Borrow a module's `module_env` JsObject by URL. Returns
    /// `None` when the URL is unknown — the runtime surfaces
    /// that as a catchable diagnostic upstream rather than
    /// silently filling with `undefined`.
    #[must_use]
    pub fn module_env(&self, url: &str) -> Option<JsObject> {
        Some(self.module_record(url)?.environment.get())
    }

    /// Drop the current realm's module records and their roots.
    ///
    /// Normal top-level module runs intentionally do not call this: a realm's
    /// canonical-URL module map survives across entry graphs, as required by
    /// browser embeddings. Realm disposal drops the complete realm state.
    pub fn reset_module_state(&mut self) {
        self.cached_roots_mut().realm.module_records.clear();
        self.next_module_async_order = 0;
    }

    /// Eager Module Namespace Exotic Object (§10.4.6) wrapping the
    /// environment of `target_url`, created on first use and cached so
    /// every `import * as ns` / re-export of the same module yields the
    /// identical object.
    /// An unknown module environment returns `Ok(None)`. Allocation failure
    /// retains the exact allocator cause and leaves the namespace cache empty.
    ///
    /// # Errors
    /// Returns the actual namespace object's allocation error.
    pub fn get_or_create_module_namespace(
        &mut self,
        target_url: &str,
    ) -> Result<Option<JsObject>, otter_gc::OutOfMemory> {
        self.namespace_for_phase(target_url, false)
    }

    pub(crate) fn namespace_for_phase(
        &mut self,
        target_url: &str,
        deferred: bool,
    ) -> Result<Option<JsObject>, otter_gc::OutOfMemory> {
        let Some((url, record)) = self.module_entry(target_url) else {
            return Ok(None);
        };
        let cached = if deferred {
            &record.deferred_namespace
        } else {
            &record.namespace
        };
        if let Some(ns) = cached {
            return Ok(Some(ns.get()));
        }
        let ns =
            self.alloc_module_namespace_object(record.environment.get(), url.clone(), deferred)?;
        let record = self
            .module_record_mut(target_url)
            .expect("allocation cannot remove a module");
        let slot = if deferred {
            &mut record.deferred_namespace
        } else {
            &mut record.namespace
        };
        *slot = Some(gc_trace::RootCell::new(ns));
        Ok(Some(ns))
    }

    /// Namespace Get and GetOwnProperty read the same live binding. Has
    /// only tests membership and must never throw for an uninitialized export.
    pub(crate) fn module_namespace_get_binding(
        &mut self,
        url: &str,
        name: &str,
    ) -> Result<Option<Value>, VmError> {
        match self.resolve_module_binding(url, name)? {
            Some(value) if value.is_hole() => Err(self
                .err_this_uninit(format!("Cannot access '{name}' before initialization").into())),
            value => Ok(value),
        }
    }

    /// §16.2.1.6 ResolveExport + §9.1.1.5 GetBindingValue for one
    /// `(module_url, exported name)` pair. Returns the defining module's
    /// live binding value (possibly the TDZ hole), the defining module's
    /// namespace object for a namespace re-export, or `Ok(None)` when
    /// the name is not exported. Backs both the namespace MOP forks and
    /// [`Op::LoadImportBinding`]. Unmodeled (host) modules with no table
    /// read their environment directly by name. Namespace creation failures
    /// propagate as local allocation errors rather than becoming absent exports.
    pub(crate) fn resolve_module_binding(
        &mut self,
        module_url: &str,
        name: &str,
    ) -> Result<Option<Value>, VmError> {
        if let Some(table) = self
            .module_record(module_url)
            .and_then(|r| r.exports.as_ref())
        {
            match table.bindings.get(name) {
                None | Some(crate::ResolvedBinding::HostStar { module: None }) => return Ok(None),
                Some(crate::ResolvedBinding::HostStar {
                    module: Some(provider),
                }) => {
                    return Ok(self
                        .module_env(provider)
                        .and_then(|env| crate::object::get(env, &self.gc_heap, name)));
                }
                Some(crate::ResolvedBinding::Slot { module, name }) => {
                    return Ok(self.module_env(module).map(|env| {
                        crate::object::get(env, &self.gc_heap, name).unwrap_or_else(Value::hole)
                    }));
                }
                Some(crate::ResolvedBinding::Namespace { module, deferred }) => {
                    let target = std::sync::Arc::clone(module);
                    return Ok(self
                        .namespace_for_phase(&target, *deferred)?
                        .map(Value::object));
                }
            };
        }
        let Some(env) = self.module_env(module_url) else {
            return Ok(None);
        };
        Ok(crate::object::get(env, &self.gc_heap, name))
    }

    /// Has and Delete only need membership, even in the TDZ. Never
    /// materialize a namespace binding or collect all keys for one name.
    pub(crate) fn module_namespace_has_export(&self, url: &str, name: &str) -> bool {
        if let Some(table) = self.module_record(url).and_then(|r| r.exports.as_ref()) {
            return table.binding(name).is_some();
        }
        self.module_env(url)
            .is_some_and(|env| crate::object::get(env, &self.gc_heap, name).is_some())
    }

    /// Deferred namespaces never expose an exported `then`, even after evaluation.
    pub(crate) fn module_namespace_export_names(&self, url: &str, deferred: bool) -> Vec<String> {
        let mut names: Vec<_> =
            if let Some(table) = self.module_record(url).and_then(|r| r.exports.as_ref()) {
                table
                    .bindings
                    .iter()
                    .filter(|(_, binding)| {
                        !matches!(binding, crate::ResolvedBinding::HostStar { module: None })
                    })
                    .map(|(name, _)| name.clone())
                    .collect()
            } else if let Some(env) = self.module_env(url) {
                crate::object::module_namespace_string_keys(env, &self.gc_heap)
            } else {
                return Vec::new();
            };
        // Export names are ordered by UTF-16 code units, including supplementary characters.
        names.sort_unstable_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
        if deferred {
            names.retain(|name| name != "then");
        }
        names
    }
}

#[cfg(test)]
#[path = "modules/namespace_tests.rs"]
mod namespace_tests;
