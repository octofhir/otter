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
pub(crate) use slot::{SlotFault, SlotWrite};

use otter_bytecode::{EvalCallerChain, EvalCallerScope, ScopeDescriptor, SharedScope};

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

/// Run `f` over the descriptor of `(function_id, scope_index)`, resolving the
/// owning chunk through `context`'s code space.
pub(crate) fn with_scope<R>(
    context: &ExecutionContext,
    function_id: u32,
    scope_index: u16,
    f: impl FnOnce(&SharedScope) -> R,
) -> Result<R, VmError> {
    let owner = context
        .for_function(function_id)
        .map_err(|_| VmError::InvalidOperand)?;
    let function = owner
        .exec_function(function_id)
        .ok_or(VmError::InvalidOperand)?;
    let scope = function
        .scopes
        .get(scope_index as usize)
        .ok_or(VmError::InvalidOperand)?;
    Ok(f(scope))
}

/// The shared descriptor of scope `scope_index` of `function_id`.
fn shared_scope(
    vm: &Interpreter,
    owner: &ExecutionContext,
    function_id: u32,
    scope_index: u16,
) -> Result<std::sync::Arc<otter_bytecode::SharedScope>, VmError> {
    owner
        .try_exec_function(function_id)
        .map_err(|error| vm.err_resource(error))?
        .and_then(|function| function.scopes.get(scope_index as usize))
        .cloned()
        .ok_or(VmError::InvalidOperand)
}

impl Interpreter {
    /// Allocate a context of `function_id`'s scope `scope_index` under
    /// `parent` (a context or `undefined`).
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
        let scope_index = u16::try_from(scope_index).map_err(|_| VmError::InvalidOperand)?;
        with_scope(context, function_id, scope_index, |descriptor| {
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
        })?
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
        context: &ExecutionContext,
        frame: &mut ActiveFrameMut<'_>,
        dst: u16,
        parent_reg: u16,
        scope_index: u32,
    ) -> Result<(), VmError> {
        let parent = frame.read(parent_reg)?;
        let function_id = frame.function_id();
        let (created, owns_this) =
            self.create_context_cell(context, function_id, scope_index, parent)?;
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

    /// The SELF closure a module's `<module-init>` runs as: a closure over a
    /// fresh module-scope context of the init function's scope 0, or over no
    /// context when the module scope owns no slot.
    pub(crate) fn alloc_module_init_closure(
        &mut self,
        context: &ExecutionContext,
        function: &crate::CodeBlock,
    ) -> Result<Value, VmError> {
        let module_context = if function.scopes.is_empty() {
            Value::undefined()
        } else {
            self.create_context_value(context, function.id, 0, Value::undefined())?
        };
        // The context rides in the pending closure body.
        let closure = crate::closure::alloc_closure(
            &mut self.gc_heap,
            function.id,
            module_context,
            None,
            None,
        )
        .map_err(crate::oom_to_vm)?;
        self.note_closure_context(context, closure);
        Ok(Value::closure(closure))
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

    /// The context chain a direct eval at `ctx` compiles against: every live
    /// context from `ctx` outward with its descriptor and current extension
    /// names, and the hop count of the first VariableEnvironment context
    /// (`None`: the global environment).
    pub(crate) fn eval_caller_chain(
        &self,
        context: &ExecutionContext,
        ctx: Value,
    ) -> Result<EvalCallerChain, VmError> {
        let mut chain = EvalCallerChain::default();
        let mut current = context_operand(ctx)?;
        while let Some(handle) = current {
            let (function_id, scope_index) = context::scope_identity(&self.gc_heap, handle);
            let owner = self.function_context(Some(context), function_id)?;
            let descriptor = shared_scope(self, &owner, function_id, scope_index)?;
            if chain.var_depth.is_none() && descriptor.flags.var_scope {
                chain.var_depth =
                    Some(u32::try_from(chain.scopes.len()).map_err(|_| VmError::InvalidOperand)?);
            }
            let extension_names = context::extension(&self.gc_heap, handle)
                .map(|extension| eval_env::extension_names(&self.gc_heap, extension))
                .unwrap_or_default();
            chain.scopes.push(EvalCallerScope {
                descriptor,
                extension_names,
            });
            current = context::parent(&self.gc_heap, handle);
        }
        Ok(chain)
    }
}

#[cfg(test)]
#[path = "context_ops/tests.rs"]
mod tests;
