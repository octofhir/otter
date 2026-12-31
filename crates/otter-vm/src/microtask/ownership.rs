//! Exact source and realm admission for isolate-owned jobs.
//!
//! # Contents
//! - Job context selection through the isolate’s function owners.
//! - No-allocation GetFunctionRealm selection for direct, bound and Proxy callbacks.
//! - Creation-realm stamping of completed native functions.
//!
//! # Invariants
//! These reads never allocate on the JS heap, invoke JavaScript or retain raw values across a
//! collecting boundary. A missing bytecode owner is structural failure. Native
//! jobs may have no source context. A reaction without a handler explicitly
//! chooses its registration realm; a revoked Proxy uses that same normative
//! reaction fallback. Neither choice depends on the future drain's ambient state.
//!
//! # See also
//! - [`super::Microtask`] owns the admitted realm and async-context roots.
//! - [`crate::execution_context::ExecutionContext`] owns chunk/source identity.
//! - <https://tc39.es/ecma262/#sec-getfunctionrealm>

use crate::heap_read::CurrentPayload as _;
use crate::{ExecutionContext, Interpreter, Value, VmError};

impl Interpreter {
    /// Admit the defining bytecode chunk when present. Native-only work keeps
    /// the caller's optional source and never invents a realm context.
    pub(crate) fn callable_context(
        &self,
        admitted: Option<&ExecutionContext>,
        mut callable: Value,
    ) -> Result<Option<ExecutionContext>, VmError> {
        loop {
            if let Some(bound) = callable.as_bound_function() {
                callable = self.gc_heap.read_payload(bound.inner, |body| body.target);
                continue;
            }
            if let Some(proxy) = callable.as_proxy() {
                if proxy.is_revoked(&self.gc_heap) {
                    return Ok(admitted.cloned());
                }
                callable = proxy.target(&self.gc_heap);
                continue;
            }
            if let Some(class) = callable.as_class_constructor() {
                callable = class.ctor(&self.gc_heap);
                continue;
            }
            let function_id = callable.as_function().or_else(|| {
                callable
                    .as_closure(&self.gc_heap)
                    .map(|closure| closure.cached_function_id)
            });
            return match function_id {
                Some(function_id) => self.function_context(admitted, function_id).map(Some),
                None => Ok(admitted.cloned()),
            };
        }
    }

    /// GetFunctionRealm for a callable reaction handler. The explicit fallback
    /// is used only for absent handlers or the spec's abrupt GetFunctionRealm
    /// case (revoked Proxy), never as a general source-context fallback.
    pub(crate) fn reaction_realm(
        &self,
        handler: Option<Value>,
        registration_realm: u32,
    ) -> Result<u32, VmError> {
        let Some(mut callable) = handler else {
            return Ok(registration_realm);
        };
        loop {
            if let Some(bound) = callable.as_bound_function() {
                callable = self.gc_heap.read_payload(bound.inner, |body| body.target);
                continue;
            }
            if let Some(proxy) = callable.as_proxy() {
                if proxy.is_revoked(&self.gc_heap) {
                    return Ok(registration_realm);
                }
                callable = proxy.target(&self.gc_heap);
                continue;
            }
            if let Some(class) = callable.as_class_constructor() {
                callable = class.ctor(&self.gc_heap);
                continue;
            }
            if let Some(function_id) = callable.as_function().or_else(|| {
                callable
                    .as_closure(&self.gc_heap)
                    .map(|closure| closure.cached_function_id)
            }) {
                self.function_context(None, function_id)?;
                return Ok(self.function_realm_id(function_id));
            }
            let native = callable
                .native_for_call(&self.gc_heap)
                .ok_or(VmError::InvalidOperand)?;
            let Some(global) = native.realm_global(&self.gc_heap) else {
                return Ok(0);
            };
            if global == self.global_this() {
                return Ok(self.active_realm_id);
            }
            return self
                .parked_realms()
                .iter()
                .find(|realm| realm.cached.global_this.get() == global)
                .map(|realm| realm.id)
                .ok_or(VmError::InvalidOperand);
        }
    }

    /// Stamp the fully initialized native using the current rooted realm
    /// global. The allocation has completed; this publication cannot collect.
    pub(crate) fn stamp_native_creation_realm(&mut self, value: Value) -> Value {
        if self.active_realm_is_extra {
            let native = value
                .as_native_function()
                .expect("native allocation returns native value");
            let global = self.global_this();
            native.set_realm_global(&mut self.gc_heap, Some(global));
        }
        value
    }

    /// Enqueue a settled reaction before returning to the registering caller.
    /// Admit both handlers before mutably borrowing the promise body. Missing
    /// handlers explicitly use registration realm; actual callable handlers
    /// use their own realm, including bound and Proxy targets.
    pub(crate) fn register_promise_reactions(
        &mut self,
        promise: crate::promise::JsPromiseHandle,
        on_fulfilled: Option<Value>,
        on_rejected: Option<Value>,
        capability: crate::promise::PromiseCapability,
        context: Option<ExecutionContext>,
    ) -> Result<(), VmError> {
        let registration_realm = self.active_realm_id;
        let fulfill_realm = self.reaction_realm(on_fulfilled, registration_realm)?;
        let reject_realm = self.reaction_realm(on_rejected, registration_realm)?;
        let async_context = self.async_context();
        if let Some(job) = promise.perform_then_with_context(
            &mut self.gc_heap,
            on_fulfilled,
            on_rejected,
            capability,
            context,
            async_context,
            fulfill_realm,
            reject_realm,
        ) {
            self.microtasks_mut().enqueue(job);
        }
        Ok(())
    }

    pub(crate) fn job_realm_is_live(&self, realm_id: u32) -> bool {
        self.is_live_realm_index(realm_id)
    }
}

#[cfg(test)]
mod tests;
