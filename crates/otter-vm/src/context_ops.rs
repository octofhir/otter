//! Interpreter kernels over binding contexts.
//!
//! Every captured or eval-visible binding lives in a context slot
//! ([`crate::context`]). These kernels implement the context opcodes for
//! interpreter dispatch and for the compiled tiers' committed runtime calls,
//! over the representation-neutral [`ActiveFrameMut`] or over already-read
//! boxed values.
//!
//! # Contents
//! - Rooted allocation of `CreateContext`, `CopyContext`, and the module-init SELF
//!   closure.
//! - Noncollecting [slot] access with deferred diagnostics: `LoadContextSlot[Checked]`, `StoreContextSlot[Checked]`,
//!   `BindThisContextSlot`, with descriptor-named TDZ errors.
//! - Creation and initialization of eval variables in the selected var scope.
//! - [`Interpreter::eval_caller_chain`] — the descriptor chain a direct eval
//!   compiles against.
//!
//! # Invariants
//! - A context operand holds a context value or `undefined`; anything else is
//!   an invalid (unverified) operand.
//! - Running frames use the admitted scope table. Foreign descriptors come
//!   from the linked bytecode without creating executable bodies.
//! - Eval extension allocation keeps the selected owner in a traced handle.
//! - Every allocating kernel re-reads each context it still needs from a
//!   traced location after the allocation: a pending body field, a traced
//!   register, or a local registered with the allocation's roots.
//! - Kernels never advance the PC.
//!
//! # See also
//! - [`crate::context`] — the context body and its heap helpers.
//! - [`crate::binding_dispatch`] resolves eval references through [`crate::context::lookup`].
//! - [`crate::eval_ops`] — direct eval, which consumes the caller chain.

mod slot;
pub(crate) use slot::SlotWrite;

use otter_bytecode::{EvalCallerChain, ScopeDescriptor, ScopeTable};

use crate::context::{self, ContextHandle, ContextShape};
use crate::eval_env;
use crate::{ActiveFrameMut, ExecutionContext, Interpreter, Value, VmError};

/// `ReferenceError` message for reading a derived constructor's `this` before
/// `super()` bound it.
pub(crate) const DERIVED_THIS_UNINITIALIZED: &str = "must call super constructor in derived class before accessing 'this' or returning from derived constructor";

/// `ReferenceError` message for a second `super()` in one construction.
pub(crate) const SUPER_CALLED_TWICE: &str = "super constructor may only be called once";

/// Decode a context operand: a context, or `undefined` for "no context".
pub(crate) fn context_operand(value: Value) -> Result<Option<ContextHandle>, VmError> {
    if value.is_undefined() {
        return Ok(None);
    }
    value.as_context().map(Some).ok_or(VmError::InvalidOperand)
}

/// Decode a context operand that must name a context (a slot target exists).
fn required_context(value: Value) -> Result<ContextHandle, VmError> {
    value.as_context().ok_or(VmError::InvalidOperand)
}

impl Interpreter {
    /// Allocate a context of `function_id`'s scope `scope_index` under
    /// `parent` (a context or `undefined`).
    #[cfg(test)]
    pub(crate) fn create_context_value(
        &mut self,
        context: &ExecutionContext,
        function_id: u32,
        scope_index: u32,
        parent: Value,
    ) -> Result<Value, VmError> {
        self.create_context_cell(context, function_id, scope_index, parent)
            .map(|(handle, _)| Value::context(handle))
    }

    /// Resolve the scope exactly once. Both the running frame and the
    /// allocating native entry publish the receiver owner after placement.
    pub(crate) fn create_context_cell(
        &mut self,
        context: &ExecutionContext,
        function_id: u32,
        scope_index: u32,
        parent: Value,
    ) -> Result<(ContextHandle, bool), VmError> {
        let entry = self.entry_function(Some(context), function_id)?;
        self.alloc_scope_context(&entry.source().scopes, function_id, scope_index, parent)
    }

    fn alloc_scope_context(
        &mut self,
        scopes: &ScopeTable,
        function_id: u32,
        scope_index: u32,
        parent: Value,
    ) -> Result<(ContextHandle, bool), VmError> {
        let scope_index = u16::try_from(scope_index).map_err(|_| VmError::InvalidOperand)?;
        let descriptor = scopes
            .get(usize::from(scope_index))
            .ok_or(VmError::InvalidOperand)?;
        let shape = Self::context_shape(function_id, scope_index, descriptor, parent)?;
        let created = context::alloc_context_with_roots(
            &mut self.gc_heap,
            shape,
            parent,
            |index| descriptor.initial_hole(index),
            &mut |_| {},
        )
        .map_err(crate::oom_to_vm)?;
        Ok((created, descriptor.derived_this_slot().is_some()))
    }

    fn context_shape(
        function_id: u32,
        scope_index: u16,
        descriptor: &ScopeDescriptor,
        parent: Value,
    ) -> Result<ContextShape, VmError> {
        context_operand(parent)?;
        Ok(ContextShape {
            scope_function_id: function_id,
            scope_index,
            slot_count: u16::try_from(descriptor.slots.len())
                .map_err(|_| VmError::InvalidOperand)?,
            has_extension: descriptor.flags.has_extension,
        })
    }

    /// `CreateContext dst, parent, scope` over the running frame's own scope
    /// table.
    pub(crate) fn frame_create_context(
        &mut self,
        scopes: &ScopeTable,
        frame: &mut ActiveFrameMut<'_>,
        dst: u16,
        parent_reg: u16,
        scope_index: u32,
    ) -> Result<(), VmError> {
        let parent = frame.read(parent_reg)?;
        let function_id = frame.function_id();
        let (created, owns_this) =
            self.alloc_scope_context(scopes, function_id, scope_index, parent)?;
        frame.write(dst, Value::context(created))?;
        if owns_this {
            frame.publish_derived_this_context(function_id, created);
        }
        Ok(())
    }

    /// `CopyContext dst, src` (§14.7.4.4 CreatePerIterationEnvironment).
    ///
    /// The pending copy keeps the source live even when the destination
    /// overwrites the source register.
    pub(crate) fn frame_copy_context(
        &mut self,
        frame: &mut ActiveFrameMut<'_>,
        dst: u16,
        src_reg: u16,
    ) -> Result<(), VmError> {
        let copy = self.copy_context_value(frame.read(src_reg)?)?;
        frame.write(dst, copy)
    }

    /// Shared interpreter and compiled allocation path for a context copy.
    pub(crate) fn copy_context_value(&mut self, source: Value) -> Result<Value, VmError> {
        context::copy_context_with_roots(&mut self.gc_heap, required_context(source)?, &mut |_| {})
            .map(Value::context)
            .map_err(crate::oom_to_vm)
    }

    /// Instantiate the compiler's declarations without entering a JS frame.
    /// The root context can move during each nested closure allocation.
    pub(crate) fn instantiate_module_environment(
        &mut self,
        context: &ExecutionContext,
        function: &otter_bytecode::Function,
        meta: Option<Value>,
    ) -> Result<Value, VmError> {
        let plan = function
            .module_plan
            .as_deref()
            .ok_or(VmError::InvalidOperand)?;
        self.with_handle_scope(|vm, scope| {
            let meta = meta.map(|value| vm.scoped_value(scope, value));
            let environment = if function.scopes.is_empty() {
                Value::undefined()
            } else {
                let (handle, _) =
                    vm.alloc_scope_context(&function.scopes, function.id, 0, Value::undefined())?;
                Value::context(handle)
            };
            let root = vm.scoped_value(scope, environment);
            if let Some(slot) = plan.meta {
                let value = vm.escape_scoped(meta.ok_or(VmError::InvalidOperand)?);
                if !context::write_slot(
                    &mut vm.gc_heap,
                    required_context(environment)?,
                    slot,
                    value,
                ) {
                    return Err(VmError::InvalidOperand);
                }
            }
            for decl in &plan.functions {
                let value = if decl.capture {
                    vm.make_closure_value(
                        context,
                        decl.constant,
                        vm.escape_scoped(root),
                        Value::UNDEFINED,
                        Value::UNDEFINED,
                    )?
                } else {
                    vm.make_function_value(context, decl.constant)?
                };
                let handle = required_context(vm.escape_scoped(root))?;
                if !context::write_slot(&mut vm.gc_heap, handle, decl.slot, value) {
                    return Err(VmError::InvalidOperand);
                }
            }
            Ok(vm.escape_scoped(root))
        })
    }

    /// Declare or initialize a variable in the eval variable environment.
    /// The walk selects its owner before allocation. Only that owner and the
    /// initializer need to stay live, even when the original chain moves.
    pub(crate) fn bind_eval_var(
        &mut self,
        ctx: Value,
        name: &str,
        depth: u16,
        initial: Option<Value>,
    ) -> Result<(), VmError> {
        let owner = context::walk(&self.gc_heap, required_context(ctx)?, depth)
            .ok_or(VmError::InvalidOperand)?;
        let (extension, initial) = if let Some(existing) = context::extension(&self.gc_heap, owner)
        {
            (existing, initial)
        } else {
            self.with_handle_scope(|vm, scope| {
                let owner = vm.scoped_value(scope, Value::context(owner));
                let initial = initial.map(|value| vm.scoped_value(scope, value));
                let extension = eval_env::alloc_extension_with_roots(&mut vm.gc_heap, &mut |_| {})
                    .map_err(crate::oom_to_vm)?;
                let owner = required_context(vm.escape_scoped(owner))?;
                context::set_extension(&mut vm.gc_heap, owner, extension);
                Ok::<_, VmError>((extension, initial.map(|root| vm.escape_scoped(root))))
            })?
        };
        if let Some(value) = initial {
            eval_env::extension_set_or_insert(&mut self.gc_heap, extension, name, value);
        } else {
            eval_env::extension_insert_absent(&mut self.gc_heap, extension, name);
        }
        Ok(())
    }

    // ------------------------------------------------------------------
    // Direct eval
    // ------------------------------------------------------------------

    /// Collect only static descriptors for direct eval and lazy compilation.
    /// The compiler sees no context handles or live extension contents.
    pub(crate) fn eval_caller_chain(
        &self,
        context: &ExecutionContext,
        ctx: Value,
    ) -> Result<EvalCallerChain, VmError> {
        let mut chain = EvalCallerChain::default();
        let mut current = context_operand(ctx)?;
        while let Some(handle) = current {
            let (function_id, scope_index) = context::scope_identity(&self.gc_heap, handle);
            let entry = self.entry_function(Some(context), function_id)?;
            let descriptor = entry.scope(scope_index)?;
            chain.push(std::sync::Arc::clone(descriptor));
            current = context::parent(&self.gc_heap, handle);
        }
        Ok(chain)
    }
}

#[cfg(test)]
#[path = "context_ops/tests.rs"]
mod tests;
