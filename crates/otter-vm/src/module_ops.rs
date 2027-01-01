//! Module bytecodes and dynamic import jobs.
//!
//! # Contents
//! - Namespace creation, live imports and host star exports.
//! - Dynamic import resolution, scheduling and Promise settlement.
//! - `import.meta.resolve` relative URL resolution.
//!
//! # Invariants
//! - Constant indices belong to the executing function's chunk.
//! - Named import reads borrow the exporting URL and name from that chunk.
//! - The requesting context owns import resolution and the result promise.
//!   [evaluation] uses the target record for static edges and execution.
//! - Dynamic import returns a Promise for catchable failures. Structural/control
//!   failures and failed exception materialization return their original Result;
//!   async module reactions never invent an undefined rejection value.
//! - Linked imports keep the resolved URL through evaluation and always return
//!   the canonical namespace through Promise resolution.
//! - Dynamic requests use checked UTF-8 before cache lookup or host scheduling;
//!   lone surrogates never alias replacement characters. Options getters complete
//!   before host validation; their values remain rooted across subsequent getters.
//! - `import.meta.resolve` accepts only string specifiers.
//!
//! # See also
//! - [`crate::module_records`]
//! - [`crate::execution_context`]

#![forbid(unsafe_code)]

use crate::activation_stack::{ActivationStack, DispatchFrame};
use crate::dynamic_import::LinkedImport;
use crate::native_abi::CommittedValueError;
use crate::{
    ExecutionContext, Interpreter, JsString, Value, VmError, module_records::ModuleStatus,
    read_register, resolve_relative_url, write_register,
};
use otter_bytecode::{NamespaceMode, Op};
use smallvec::SmallVec;
use std::sync::Arc;

mod evaluation;
use evaluation::EvaluationMode;

impl Interpreter {
    /// Synchronous module instructions consume the executing chunk's constants.
    /// Only instructions that produce a value publish a destination, once.
    pub(crate) fn run_module_op(
        &mut self,
        context: &ExecutionContext,
        function: &crate::CodeBlock,
        active: &mut DispatchFrame<'_>,
        op: Op,
        [first, second, third]: [u32; 3],
    ) -> Result<(), CommittedValueError> {
        use CommittedValueError::{Fatal, JavaScript};
        let name = |index| {
            context
                .string_constant_str(index)
                .ok_or(Fatal(VmError::InvalidOperand))
        };
        let value = match op {
            Op::ImportNamespace => {
                let mode = NamespaceMode::from_imm32(third as i32)
                    .ok_or(Fatal(VmError::InvalidOperand))?;
                self.import_namespace(name(second)?, mode)
            }
            Op::LoadImportBinding => self.load_import_binding(name(second)?, name(third)?),
            Op::StarReexport => {
                let frame = active.frame();
                let src = read_register(frame, second as u16).map_err(Fatal)?;
                if src.is_undefined() {
                    return Ok(());
                }
                let target = read_register(frame, first as u16).map_err(Fatal)?;
                return self
                    .star_reexport(function.module_url(), target, src)
                    .map_err(JavaScript);
            }
            Op::MarkModuleEvaluated => {
                self.module_record_mut(name(first)?).map_err(Fatal)?.status =
                    ModuleStatus::Evaluated;
                return Ok(());
            }
            Op::ImportMetaResolve => {
                let specifier = read_register(active.frame(), second as u16).map_err(Fatal)?;
                self.import_meta_resolve(function.module_url(), specifier)
            }
            _ => return Err(Fatal(VmError::InvalidOperand)),
        }
        .map_err(JavaScript)?;
        write_register(active.frame_mut(), first as u16, value).map_err(Fatal)
    }

    /// The compiler resolved the request including its attributes. Only
    /// the result mode varies, and no mode evaluates the target body.
    fn import_namespace(&mut self, target: &str, mode: NamespaceMode) -> Result<Value, VmError> {
        let value = match mode {
            NamespaceMode::StarSource
                if self
                    .module_record(target)
                    .and_then(|record| record.exports.as_ref())
                    .is_some_and(|table| !table.has_host_star) =>
            {
                Value::undefined()
            }
            _ => {
                let namespace = Value::object(
                    self.namespace_for_phase(
                        target,
                        matches!(
                            mode,
                            NamespaceMode::Deferred | NamespaceMode::DeferredPromise
                        ),
                    )?
                    .ok_or_else(|| {
                        self.err_unknown_intrinsic(format!("import * as {target:?}").into())
                    })?,
                );
                if mode == NamespaceMode::DeferredPromise {
                    // The pending PromiseBody owns the namespace through allocation.
                    Value::promise(crate::JsPromiseHandle::fulfilled(
                        &mut self.gc_heap,
                        namespace,
                    )?)
                } else {
                    namespace
                }
            }
        };
        Ok(value)
    }

    /// A closed star never enters property enumeration. Open stars forward
    /// only host identities. No source values enter the importing environment.
    fn star_reexport(&mut self, owner: &str, target: Value, src: Value) -> Result<(), VmError> {
        let source = src.as_object().ok_or(VmError::InvalidOperand)?;
        let (url, false) = crate::object::module_namespace(source, &self.gc_heap)
            .ok_or(VmError::InvalidOperand)?
        else {
            return Err(VmError::InvalidOperand);
        };
        let target = target.as_object().ok_or(VmError::InvalidOperand)?;
        if self.module_env(owner) != Some(target) {
            return Err(VmError::InvalidOperand);
        }
        let names: Vec<_> = if let Some(table) = self
            .module_record(&url)
            .and_then(|record| record.exports.as_ref())
        {
            table
                .bindings
                .iter()
                .filter_map(|(name, binding)| match binding {
                    crate::ResolvedBinding::HostStar {
                        module: Some(provider),
                    } => Some((name.clone(), provider.clone())),
                    _ => None,
                })
                .collect()
        } else {
            let env = self.module_env(&url).ok_or(VmError::InvalidOperand)?;
            crate::object::module_namespace_string_keys(env, &self.gc_heap)
                .into_iter()
                .map(|name| (name, url.clone()))
                .collect()
        };
        let table = self
            .module_record_mut(owner)?
            .exports
            .as_mut()
            .ok_or(VmError::InvalidOperand)?;
        for (name, provider) in names {
            table.forward_host_name(name, provider);
        }
        Ok(())
    }

    /// `Op::LoadImportBinding` — read named import `name` from the
    /// source module `url` via its §16.2.1.6 ResolveExport table, so a
    /// re-exported / star-exported name reads the *defining* module's
    /// live binding. A slot still in its TDZ (the hole) raises a
    /// `ReferenceError` (§9.1.1.5 GetBindingValue); otherwise the
    /// current binding value is returned.
    fn load_import_binding(&mut self, url: &str, name: &str) -> Result<Value, VmError> {
        let value = self
            .resolve_module_binding(url, name)?
            .unwrap_or_else(Value::undefined);
        if value.is_hole() {
            return Err(self.err_this_uninit(
                (format!("Cannot access '{name}' before initialization")).into(),
            ));
        }
        Ok(value)
    }

    /// `Op::EvaluateModule` — evaluate the module named by the constant
    /// operand and its non-deferred dependency closure (idempotent).
    /// Return the evaluation gate for an async subtree or undefined for
    /// synchronous completion. The entry driver awaits this value.
    pub(crate) fn evaluate_module_constant(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        function_id: u32,
        url_idx: u32,
    ) -> Result<Value, VmError> {
        let url = context
            .string_constant_str_for_function(function_id, url_idx)
            .ok_or(VmError::InvalidOperand)?;
        let gate = self.evaluate_module(stack, url, EvaluationMode::AllowAsync)?;
        Ok(gate.map_or_else(Value::undefined, Value::promise))
    }

    /// §13.3.10 ContinueDynamicImport deferral — evaluate `target` in
    /// a host job (microtask) and settle `pending` with the module's
    /// namespace / thrown error. Used when `import()` fires while a
    /// top-level Evaluate DFS is active, so the dynamic target cannot
    /// preempt the deterministic evaluation order.
    fn defer_dynamic_import_evaluation(
        &mut self,
        context: &ExecutionContext,
        pending: crate::promise::JsPromiseHandle,
        target: Arc<str>,
    ) -> Result<(), VmError> {
        let pending_value = Value::promise(pending);
        let job = crate::native_function::native_value_with_captures(
            &mut self.gc_heap,
            "dynamicImportDeferredEvaluate",
            smallvec::smallvec![pending_value],
            move |ncx, _args, captures| {
                let job_context = ncx
                    .execution_context()
                    .cloned()
                    .ok_or(crate::NativeError::InvalidOperand)?;
                let pending_value = captures.first().ok_or(crate::NativeError::InvalidOperand)?;
                ncx.scope(|mut scope| {
                    let pending = scope.value(pending_value);
                    scope.with_turn_parts(|vm, stack| {
                        vm.evaluate_linked_import(
                            stack,
                            &job_context,
                            pending,
                            LinkedImport::direct(&target),
                        )
                        .map_err(|err| err.into_native(vm, "import()"))
                    })?;
                    let undefined = scope.undefined();
                    Ok(scope.finish(undefined))
                })
            },
        )
        .map_err(VmError::from)?;
        let job = self.stamp_native_creation_realm(job);
        let task = crate::microtask::Microtask {
            callee: job,
            this_value: Value::undefined(),
            args: smallvec::SmallVec::new(),
            context: Some(context.clone()),
            realm_id: self.active_realm_id,
            result_capability: None,
            kind: crate::microtask::MicrotaskKind::Call,
            async_context: self.async_context(),
        };
        self.microtasks_mut().enqueue(task);
        Ok(())
    }

    /// Evaluation may collect or start a top-level await. Keep the caller's
    /// promise live until resolution finishes or the gate owns its capability.
    pub(crate) fn evaluate_linked_import(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        pending: crate::Local<'_>,
        import: LinkedImport<'_>,
    ) -> Result<(), CommittedValueError> {
        let current = |vm: &Self| {
            vm.escape_scoped(pending)
                .as_promise()
                .expect("import promise stays rooted")
        };
        match self
            .evaluate_module(stack, import.entry, EvaluationMode::AllowAsync)
            .map_err(CommittedValueError::completed_call)
        {
            Ok(Some(gate)) => self
                .subscribe_import_namespace(context, pending, gate, import.target)
                .map_err(CommittedValueError::completed_call),
            Ok(None) => {
                let ns = self
                    .get_or_create_module_namespace(import.target)
                    .map_err(|err| CommittedValueError::JavaScript(err.into()))?
                    .ok_or(CommittedValueError::Fatal(VmError::InvalidOperand))?;
                crate::promise_dispatch::resolve_promise(
                    self,
                    stack,
                    current(self),
                    Value::object(ns),
                    Some(context),
                )
                .map_err(CommittedValueError::completed_call)
            }
            Err(err @ CommittedValueError::Fatal(_)) => Err(err),
            Err(CommittedValueError::JavaScript(err)) => {
                let reason = self
                    .vm_error_to_throwable_with_stack_roots(Some(context), stack, &err)
                    .map_err(CommittedValueError::Fatal)?;
                crate::promise_dispatch::reject_promise(self, current(self), reason, Some(context));
                Ok(())
            }
        }
    }

    /// Return the namespace from the fulfillment reaction. Promise jobs
    /// propagate rejection and assimilate a callable export named `then`.
    fn subscribe_import_namespace(
        &mut self,
        context: &ExecutionContext,
        pending: crate::Local<'_>,
        gate: crate::promise::JsPromiseHandle,
        target: &str,
    ) -> Result<(), VmError> {
        let target = self
            .module_entry(target)
            .ok_or(VmError::InvalidOperand)?
            .0
            .clone();
        self.with_handle_scope(|vm, scope| {
            let gate = vm.scoped_value(scope, Value::promise(gate));
            let fulfilled = crate::native_function::native_value_with_captures(
                &mut vm.gc_heap,
                "dynamicImportModuleFulfilled",
                SmallVec::new(),
                move |ncx, _, _| {
                    ncx.interp_mut()
                        .get_or_create_module_namespace(&target)
                        .map_err(crate::NativeError::from)?
                        .map(Value::object)
                        .ok_or(crate::NativeError::InvalidOperand)
                },
            )
            .map_err(VmError::from)?;
            let fulfilled = vm.stamp_native_creation_realm(fulfilled);
            let gate = vm
                .escape_scoped(gate)
                .as_promise()
                .ok_or(VmError::InvalidOperand)?;
            let pending = vm
                .escape_scoped(pending)
                .as_promise()
                .ok_or(VmError::InvalidOperand)?;
            vm.register_promise_reactions(
                gate,
                Some(fulfilled),
                None,
                crate::PromiseCapability::bare(pending),
                Some(context.clone()),
            )
        })
    }

    fn import_meta_resolve(&mut self, referrer: &str, spec_value: Value) -> Result<Value, VmError> {
        let specifier = spec_value
            .as_string(&self.gc_heap)
            .ok_or(VmError::TypeMismatch)?
            .to_lossy_string(&self.gc_heap);
        let resolved = resolve_relative_url(Some(referrer), &specifier);
        Ok(Value::string(JsString::from_str(
            &resolved,
            &mut self.gc_heap,
        )?))
    }

    /// Evaluate ImportCall options before validating the host request. All
    /// enumerable values are read (and rooted) before checking attribute types
    /// or host support, so a later getter's exception keeps its precedence.
    fn evaluate_import_call_options(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        options: &Value,
    ) -> Result<Option<String>, CommittedValueError> {
        if options.is_undefined() {
            return Ok(None);
        }
        if !options.is_object_type() {
            return Err(CommittedValueError::JavaScript(
                self.err_type("import options must be an object".into()),
            ));
        }
        self.with_handle_scope(|interp, scope| {
            let options = interp.scoped_value(scope, *options);
            let with_value =
                interp.get_property(stack, context, interp.escape_scoped(options), "with")?;
            if with_value.is_undefined() {
                return Ok(None);
            }
            if !with_value.is_object_type() {
                return Err(CommittedValueError::JavaScript(
                    interp.err_type("import attributes must be an object".into()),
                ));
            }
            // EnumerableOwnProperties(key+value): get all enumerable string
            // values in own-key order before validating any of them.
            let with_handle = interp.scoped_value(scope, with_value);
            let keys = interp.own_property_keys_value(stack, context, &with_value)?;
            let key_handles: Vec<_> = keys
                .into_iter()
                .map(|key| interp.scoped_value(scope, key))
                .collect();
            let mut entries = Vec::new();
            for key_handle in key_handles {
                let key_value = interp.escape_scoped(key_handle);
                let Some(key_string) = key_value.as_string(&interp.gc_heap) else {
                    continue;
                };
                let key = key_string.to_key_spelling(&interp.gc_heap);
                let descriptor = interp.ordinary_get_own_property_descriptor_value(
                    stack,
                    Some(context),
                    interp.escape_scoped(with_handle),
                    &crate::VmPropertyKey::String(&key),
                    0,
                )?;
                if !descriptor.is_some_and(|descriptor| descriptor.enumerable()) {
                    continue;
                }
                let value =
                    interp.get_property(stack, context, interp.escape_scoped(with_handle), &key)?;
                entries.push((key, interp.scoped_value(scope, value)));
            }
            for (key, value) in &entries {
                if interp
                    .escape_scoped(*value)
                    .as_string(&interp.gc_heap)
                    .is_none()
                {
                    return Err(CommittedValueError::JavaScript(interp.err_type(
                        format!("import attribute \"{key}\" value must be a string").into(),
                    )));
                }
            }
            let mut attr_type = None;
            for (key, value) in entries {
                if key != "type" {
                    return Err(CommittedValueError::JavaScript(interp.err_type(
                        format!("unsupported import attribute \"{key}\"").into(),
                    )));
                }
                let value = interp
                    .escape_scoped(value)
                    .as_string(&interp.gc_heap)
                    .ok_or(CommittedValueError::Fatal(VmError::InvalidOperand))?;
                attr_type = Some(
                    value
                        .with_utf16(&interp.gc_heap, String::from_utf16)
                        .map_err(|_| {
                            CommittedValueError::JavaScript(interp.err_type(
                                "module request text contains an unpaired surrogate".into(),
                            ))
                        })?,
                );
            }
            Ok(attr_type)
        })
    }

    pub(crate) fn dynamic_import_value(
        &mut self,
        context: &ExecutionContext,
        active: &mut DispatchFrame<'_>,
        spec_reg: u16,
        options_reg: u16,
    ) -> Result<Value, CommittedValueError> {
        let spec_value =
            read_register(active.frame(), spec_reg).map_err(CommittedValueError::Fatal)?;
        // §13.3.10 step 1 / GetActiveScriptOrModule — eval-compiled chunks
        // carry no module URL of their own, so walk the live activations
        // down to the nearest frame whose owning chunk supplies one.
        let referrer: String = active
            .stack()
            .frames_from_top()
            .find_map(|frame| {
                let function_id = frame.function_id;
                let owner = context.for_function(function_id).ok()?;
                // Per-function URL first (module fragments); the linker's
                // synthesized `<entry>` driver and script fragments carry
                // none, so fall back to the owning chunk's module
                // specifier — the script URL the host compiled it under.
                let function_url = owner
                    .exec_function(function_id)
                    .map(|f| f.module_url())
                    .filter(|url| !url.is_empty() && !url.starts_with('<'))
                    .map(str::to_string);
                function_url.or_else(|| {
                    Some(owner.module_name().to_string())
                        .filter(|name| !name.is_empty() && !name.starts_with('<'))
                })
            })
            .unwrap_or_default();
        // A lazily compiled body runs in a chunk of its own; the module's
        // import table and initializers live in the chunk that created it.
        let module_context = context.module_owner();
        let request = (|| {
            let specifier =
                crate::coerce::to_js_string_or_throw(self, active.stack(), context, &spec_value)?;
            // Own the conversion result before options getters can collect.
            // Delay host rejection until after their observable evaluation.
            let specifier = specifier.with_utf16(&self.gc_heap, String::from_utf16);
            let options =
                read_register(active.frame(), options_reg).map_err(CommittedValueError::Fatal)?;
            let attr_type = self.evaluate_import_call_options(active.stack(), context, &options)?;
            let specifier = specifier.map_err(|_| {
                CommittedValueError::JavaScript(
                    self.err_type("module request text contains an unpaired surrogate".into()),
                )
            })?;
            Ok((specifier, attr_type))
        })();
        let stack = active.stack();
        let promise = match request {
            Ok((specifier, attr_type)) => {
                if let Some(target) = module_context.module_resolution_target(
                    referrer.as_str(),
                    &specifier,
                    attr_type.as_deref(),
                ) {
                    self.with_handle_scope(|vm, scope| {
                        let promise = vm
                            .pending_promise_on_stack(stack)
                            .map_err(|err| CommittedValueError::JavaScript(err.into()))?;
                        let pending = vm.scoped_value(scope, Value::promise(promise));
                        // A fresh evaluation must not preempt the active DFS.
                        if vm.module_evaluation_depth > 0
                            && let Some((key, record)) = vm.module_entry(target)
                            && record.status == ModuleStatus::New
                        {
                            vm.defer_dynamic_import_evaluation(
                                &module_context,
                                promise,
                                key.clone(),
                            )
                            .map_err(CommittedValueError::completed_call)?;
                        } else {
                            vm.evaluate_linked_import(
                                stack,
                                &module_context,
                                pending,
                                LinkedImport::direct(target),
                            )?;
                        }
                        vm.escape_scoped(pending)
                            .as_promise()
                            .ok_or(CommittedValueError::Fatal(VmError::InvalidOperand))
                    })?
                } else if let Some(loader) = self.dynamic_import_loader.clone() {
                    match loader.admit() {
                        Err(error) => {
                            let reason = self
                                .make_type_error_with_stack_roots(
                                    stack,
                                    &format!("dynamic import: {error}"),
                                )
                                .map_err(CommittedValueError::Fatal)?;
                            self.rejected_promise_on_stack(stack, Some(context), reason)
                                .map_err(|error| CommittedValueError::JavaScript(error.into()))?
                        }
                        Ok(admission) => {
                            let pending = self
                                .pending_promise_on_stack(stack)
                                .map_err(|error| CommittedValueError::JavaScript(error.into()))?;
                            let realm_id = self.active_realm_id;
                            let token = self.dynamic_import_registry_mut().insert(
                                pending,
                                context.clone(),
                                realm_id,
                            );
                            match loader.schedule(
                                admission,
                                token,
                                specifier,
                                referrer.clone(),
                                attr_type,
                            ) {
                                Ok(()) => {
                                    self.work_budget_stats.record_host_op_enqueued();
                                    pending
                                }
                                Err(error) => {
                                    let reason = self
                                        .make_type_error_with_stack_roots(
                                            stack,
                                            &format!("dynamic import: {error}"),
                                        )
                                        .map_err(CommittedValueError::Fatal)?;
                                    let (pending, origin) =
                                        self.dynamic_import_registry_mut().take(token).ok_or(
                                            CommittedValueError::Fatal(VmError::InvalidOperand),
                                        )?;
                                    crate::promise_dispatch::reject_promise(
                                        self,
                                        pending,
                                        reason,
                                        Some(&origin),
                                    );
                                    pending
                                }
                            }
                        }
                    }
                } else {
                    let reason = self
                        .make_type_error_with_stack_roots(
                            stack,
                            &format!("dynamic import: module not resolvable: \"{specifier}\""),
                        )
                        .map_err(CommittedValueError::Fatal)?;
                    self.rejected_promise_on_stack(stack, Some(context), reason)
                        .map_err(|error| CommittedValueError::JavaScript(error.into()))?
                }
            }
            Err(error @ CommittedValueError::Fatal(_)) => return Err(error),
            Err(CommittedValueError::JavaScript(err)) => {
                let reason = self
                    .vm_error_to_throwable_with_stack_roots(Some(context), stack, &err)
                    .map_err(CommittedValueError::Fatal)?;
                self.rejected_promise_on_stack(stack, Some(context), reason)
                    .map_err(|error| CommittedValueError::JavaScript(error.into()))?
            }
        };
        Ok(Value::promise(promise))
    }
}

/// Fragment prefix a browser host appends to a document's base URL to give
/// each inline module script its own module-map key.
///
/// Every inline `<script type="module">` of a document has the document's
/// base URL as its URL, yet each is a separate module record. The host keys
/// them `<base>#otter-inline-module=<n>`; `import.meta.url` reports the base
/// URL without the marker.
pub const INLINE_MODULE_MARKER: &str = "otter-inline-module=";

/// `url` without a trailing inline-module marker fragment, if it has one.
#[must_use]
pub fn strip_inline_module_marker(url: &str) -> &str {
    match url.rfind(INLINE_MODULE_MARKER) {
        Some(at) if at > 0 && url.as_bytes()[at - 1] == b'#' => &url[..at - 1],
        _ => url,
    }
}
