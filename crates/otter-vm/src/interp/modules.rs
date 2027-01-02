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
use crate::module_records::{ModuleBody, ModuleEnvironment};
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
        outcome: Result<&str, Value>,
    ) -> Result<bool, RunError> {
        let Some((promise, context)) = self.dynamic_import_registry_mut().take(token) else {
            return Ok(false);
        };
        match outcome {
            Err(reason) => promise_dispatch::reject_promise(self, promise, reason, Some(&context)),
            Ok(target) => self.with_handle_scope(|vm, scope| {
                let pending = vm.scoped_value(scope, Value::promise(promise));
                NativeCtx::with_host_context(
                    vm,
                    NativeCallInfo::default_call(),
                    Some(&context),
                    |ctx| {
                        ctx.with_turn_parts(|vm, stack| {
                            vm.evaluate_linked_import(stack, &context, pending, target)
                                .map_err(|err| err.into_run_error(vm))
                        })
                    },
                )
            })?,
        }
        Ok(true)
    }

    /// Whether this realm already owns the module at a canonical URL.
    #[must_use]
    pub fn has_module_record(&self, url: &str) -> bool {
        self.module_record(url).is_some()
    }

    /// Only installed host modules expose an object as their environment.
    pub(crate) fn host_module_env(&self, url: &str) -> Option<JsObject> {
        match &self.module_record(url)?.environment {
            ModuleEnvironment::Host(env) => Some(env.get()),
            ModuleEnvironment::Source(_) => None,
        }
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
        let ns = self.alloc_module_namespace_object(url.clone(), deferred)?;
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
    /// [`Op::LoadImportBinding`]. Host modules
    /// read their environment directly by name. Namespace creation failures
    /// propagate as local allocation errors rather than becoming absent exports.
    pub(crate) fn resolve_module_binding(
        &mut self,
        module_url: &str,
        name: &str,
    ) -> Result<Option<Value>, VmError> {
        let Some(record) = self.module_record(module_url) else {
            return Ok(None);
        };
        let source = match &record.environment {
            ModuleEnvironment::Host(env) => {
                return Ok(crate::object::get(env.get(), &self.gc_heap, name));
            }
            ModuleEnvironment::Source(source) => source,
        };
        match source.exports.bindings.get(name) {
            None => Ok(None),
            Some(crate::ResolvedBinding::Slot { module, slot }) => {
                let target = if module.as_ref() == module_url {
                    source
                } else {
                    self.module_record(module)
                        .and_then(|r| r.source())
                        .ok_or(VmError::InvalidOperand)?
                };
                let ModuleBody::Ready { closure, .. } = &target.body else {
                    return Err(VmError::InvalidOperand);
                };
                let context = crate::active_frame::closure_context_of(closure.get(), &self.gc_heap)
                    .as_context()
                    .ok_or(VmError::InvalidOperand)?;
                crate::context::read_slot(&self.gc_heap, context, *slot)
                    .map(Some)
                    .ok_or(VmError::InvalidOperand)
            }
            Some(crate::ResolvedBinding::Host { module, name }) => {
                let env = self
                    .host_module_env(module)
                    .ok_or(VmError::InvalidOperand)?;
                Ok(crate::object::get(env, &self.gc_heap, name))
            }
            Some(crate::ResolvedBinding::Namespace { module, deferred }) => {
                let target = module.clone();
                Ok(self
                    .namespace_for_phase(&target, *deferred)?
                    .map(Value::object))
            }
        }
    }

    /// Has and Delete only need membership, even in the TDZ. Never
    /// materialize a namespace binding or collect all keys for one name.
    pub(crate) fn module_namespace_has_export(&self, url: &str, name: &str) -> bool {
        let Some(record) = self.module_record(url) else {
            return false;
        };
        match &record.environment {
            ModuleEnvironment::Source(source) => source.exports.bindings.contains_key(name),
            ModuleEnvironment::Host(env) => {
                crate::object::get(env.get(), &self.gc_heap, name).is_some()
            }
        }
    }

    /// Deferred namespaces never expose an exported `then`, even after evaluation.
    pub(crate) fn module_namespace_export_names(&self, url: &str, deferred: bool) -> Vec<String> {
        let Some(record) = self.module_record(url) else {
            return Vec::new();
        };
        let mut names: Vec<_> = match &record.environment {
            ModuleEnvironment::Source(source) => source.exports.bindings.keys().cloned().collect(),
            ModuleEnvironment::Host(env) => {
                crate::object::module_namespace_string_keys(env.get(), &self.gc_heap)
            }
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
