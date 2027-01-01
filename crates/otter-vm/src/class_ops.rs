//! Shared class-construction operations for interpreter and compiled activations.
//!
//! # Contents
//! - `MakeClass` constructs the wrapper and publishes the prototype backlink.
//! - Shared value kernel for `BindThisValue` over a
//!   derived constructor's frame-held `this`.
//! - Fresh private names with shared literal descriptions.
//! - Value-based class checks and function-name installation.
//!
//! # Invariants
//! - The published activation roots all source operands throughout construction.
//!   The wrapper owns the prototype even if the destination overlaps an input.
//! - Compiled `BindThisValue` uses the committed scalar-value boundary; the
//!   bind-only kernel never advances the caller-owned logical PC.
//! - A committed binding/name effect is never replayed by an exact side exit.
//!
//! # See also
//! - [`crate::abstract_ops::is_constructor`]

#![forbid(unsafe_code)]

use crate::heap_read::RootCurrent as _;
use crate::{
    ActiveFrameMut, ClassConstructor, ExecutionContext, Interpreter, Value, VmError, abstract_ops,
    activation_stack::ActivationStack, object,
};

impl Interpreter {
    /// §6.2.12. Only the description is a literal. Each class evaluation
    /// allocates a distinct symbol even if the spelling was already cached.
    pub(crate) fn new_private_name_value(
        &mut self,
        context: &ExecutionContext,
        index: u32,
    ) -> Result<Value, VmError> {
        use otter_bytecode::Op;
        let text = match self.cached_literal(context, index, Op::LoadString)? {
            Some(value) => value,
            None => self.materialize_literal(context, index, Op::LoadString)?,
        };
        let description = text
            .as_string(&self.gc_heap)
            .ok_or(VmError::InvalidOperand)?;
        let symbol = crate::symbol::JsSymbol::new_private(&mut self.gc_heap, Some(description))?;
        Ok(Value::symbol(symbol))
    }

    /// §15.7.14. Both entries run with the frame and input queue published.
    /// No guest call or detached stack participates in assembly.
    pub(crate) fn make_class(
        &mut self,
        mut frame: ActiveFrameMut<'_>,
        dst: u16,
        ctor_reg: u16,
        proto_reg: u16,
        statics_reg: u16,
        parent_reg: Option<u16>,
    ) -> Result<(), VmError> {
        let scope = otter_gc::HandleScope::new(self.gc_heap.handle_stack());
        let ctor = frame.read(ctor_reg)?;
        if !self.is_callable_runtime(&ctor) {
            return Err(VmError::NotCallable);
        }
        let prototype = frame
            .read(proto_reg)?
            .as_object()
            .ok_or(VmError::TypeMismatch)?;
        let statics = frame
            .read(statics_reg)?
            .as_object()
            .ok_or(VmError::TypeMismatch)?;
        // Base classes and extends null both inherit Function.prototype
        // on the constructor side. Only an actual parent overrides it.
        let parent = parent_reg
            .map(|reg| frame.read(reg))
            .transpose()?
            .filter(|value| !value.is_nullish())
            .unwrap_or(Value::UNDEFINED);
        let default_parent = parent.is_undefined();
        let class = ClassConstructor::new(&mut self.gc_heap, ctor, prototype, statics, parent)?;
        let root = scope.local(class.handle(), &self.gc_heap);
        // Allocation can move both operands. Read the rewritten fields
        // together, before any subsequent prototype transition.
        let (ctor, mut statics) = root.read(&self.gc_heap, |body| (body.ctor, body.statics));
        // Static members suppress virtual metadata even if later deleted.
        // Closure flags belong to this instance, not its shared function id.
        let closure = ctor.as_closure(&self.gc_heap);
        let function = ctor.as_function();
        if closure.is_some() || function.is_some() {
            for key in ["name", "length"] {
                if self
                    .own_property_slot(statics, self.atomized_key(key))
                    .is_some()
                {
                    if let Some(closure) = closure {
                        closure.set_metadata_deleted(&mut self.gc_heap, key, true);
                    } else if let Some(id) = function {
                        self.function_deleted_metadata.insert((id, key));
                    }
                }
            }
        }
        if default_parent
            && let Some(function_prototype) = self.realm_intrinsics().function_prototype()
            && !object::set_prototype(&mut statics, &mut self.gc_heap, Some(function_prototype))?
        {
            return Err(VmError::TypeError);
        }
        frame.write_local(dst, &self.gc_heap, &root)?;
        // Read from the wrapper so even an overlapping destination cannot
        // overwrite the prototype before its final use.
        let mut prototype = root.read(&self.gc_heap, |body| body.prototype);
        let key = self.atomized_key("constructor");
        let slot = self.own_property_slot(prototype, key);
        // A computed method or accessor may already occupy this slot.
        if slot.is_none_or(|slot| {
            !slot.is_accessor
                && object::data_value_at(prototype, &self.gc_heap, slot.offset).is_undefined()
        }) {
            let descriptor = object::PartialPropertyDescriptor {
                value: Some(frame.read(dst)?),
                writable: Some(true),
                enumerable: Some(false),
                configurable: Some(true),
                ..Default::default()
            };
            self.define_own_property_at(&mut prototype, key, slot, descriptor)?;
        }
        Ok(())
    }

    /// §9.1.1.3.1 BindThisValue — bind `super()`'s result as the running
    /// derived constructor's frame-held `this`, rejecting a double binding.
    /// The caller owns logical-PC advancement. `BindThisValue` runs only in
    /// the derived constructor whose `this` it binds: a `this` reached from
    /// an arrow or a direct eval lives in a context slot and binds through
    /// `BindThisContextSlot` instead.
    pub(crate) fn bind_this_value(
        &mut self,
        mut frame: ActiveFrameMut<'_>,
        value: Value,
    ) -> Result<(), VmError> {
        if !frame.is_derived_constructor() {
            return Err(self.err_this_uninit(
                ("super called outside a derived constructor".to_string()).into(),
            ));
        }
        if !frame.this_value().is_hole() {
            return Err(self.err_this_uninit(crate::context_ops::SUPER_CALLED_TWICE.into()));
        }
        frame.set_this_value(value);
        Ok(())
    }

    /// §15.7.14 class-definition validation: heritage IsConstructor (`kind == 0`)
    /// or a static computed key that must not be `"prototype"`.
    pub(crate) fn check_class_value(
        &mut self,
        context: &ExecutionContext,
        kind: u32,
        value: Value,
    ) -> Result<(), VmError> {
        match kind {
            0 => {
                if !value.is_null() && !abstract_ops::is_constructor(&value, context, &self.gc_heap)
                {
                    return Err(self.err_type(
                        ("Class extends value is not a constructor or null".to_string()).into(),
                    ));
                }
            }
            _ => {
                if value
                    .as_string(&self.gc_heap)
                    .is_some_and(|s| s.eq_str("prototype", &self.gc_heap))
                {
                    return Err(self.err_type(
                        ("Classes may not have a static property named 'prototype'".to_string())
                            .into(),
                    ));
                }
            }
        }
        Ok(())
    }

    /// §10.2.10 SetFunctionName steps 2-5 — the name `key` gives a function,
    /// after `prefix`, as a key spelling: a lone surrogate of the key or of
    /// a symbol's description stays exact through the join (see
    /// [`otter_bytecode::wtf16`]).
    fn function_name_spelling(&self, key: crate::Value, prefix: &str) -> String {
        let name = if let Some(symbol) = key.as_symbol(&self.gc_heap) {
            match symbol.description() {
                Some(description) => format!("[{}]", description.to_key_spelling(&self.gc_heap)),
                None => String::new(),
            }
        } else if let Some(string) = key.as_string(&self.gc_heap) {
            string.to_key_spelling(&self.gc_heap)
        } else {
            key.display_string(&self.gc_heap)
        };
        if prefix.is_empty() {
            name
        } else {
            format!("{prefix} {name}")
        }
    }

    /// §10.2.10 SetFunctionName — name an anonymous function from a run-time key.
    pub(crate) fn set_function_name(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        callee: Value,
        key_value: Value,
        prefix_idx: u32,
    ) -> Result<(), VmError> {
        let prefix = context
            .string_constant_str(prefix_idx)
            .ok_or(VmError::InvalidOperand)?;
        let name = self.function_name_spelling(key_value, prefix);
        let callee = match callee.as_class_constructor() {
            Some(c) => c.ctor(&self.gc_heap),
            None => callee,
        };
        if let Some(fid) = callee.as_function().or_else(|| {
            callee
                .as_closure(&self.gc_heap)
                .map(|c| c.cached_function_id)
        }) {
            self.with_handle_scope(|interp, scope| {
                let callee = interp.scoped_value(scope, callee);
                let name = interp.scoped_key_string(scope, &name)?;
                let callee = interp.escape_scoped(callee);
                let descriptor = object::PartialPropertyDescriptor {
                    value: Some(interp.escape_scoped(name)),
                    writable: Some(false),
                    enumerable: Some(false),
                    configurable: Some(true),
                    ..Default::default()
                };
                interp.ordinary_function_define_own_property(
                    stack,
                    context,
                    callee,
                    fid,
                    &crate::VmPropertyKey::String("name"),
                    descriptor,
                )?;
                Ok::<(), VmError>(())
            })?;
        }
        Ok(())
    }
}
