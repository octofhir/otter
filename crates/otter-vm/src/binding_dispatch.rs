//! Source-ordered binding operations over verified fixed fields.
//!
//! # Contents
//! - [BindingSite] borrows the fields of one instruction and its owning source.
//! - [BindingName] resolves the constant once and retains its scalar cache key.
//! - Extension hits, slot fallbacks and pre-RHS references share one chain walk.
//!
//! # Invariants
//! - The caller publishes the PC and supplies boxed inputs in schema order.
//! - Lookup stops before the declaring context. An extension index dies before
//!   allocation or guest execution. A saved reference contains only its owner.
//! - Global operations run in the linked function's realm. No managed value
//!   or lexical cell is retained by a name or instruction view.
//!
//! # See also
//! [crate::context_ops] manages context creation, slots and eval declarations.
//! [crate::global_ops] owns global record semantics and cache validity.

#![forbid(unsafe_code)]

use crate::CommittedValueError::{self, Fatal, JavaScript};
use crate::context::{self, ContextHandle, Lookup};
use crate::context_ops::{SlotFault, SlotWrite, context_operand};
use crate::global_ops::GlobalWrite;
use crate::{ActivationStack, CodeBlockInstruction, ExecutionContext, Interpreter, Value, VmError};
use otter_bytecode::opcode_schema::{
    BindingDelete, BindingRead, BindingSemantics, BindingWrite, GlobalDeclarationKind,
    GlobalDeclarationSemantics,
};
use otter_bytecode::{
    BindingStoreFallback, ContextCoord, LookupGlobalMode, LookupRefTarget, StoreRefMode,
    wordcode::FixedOperands,
};

fn invalid() -> CommittedValueError {
    Fatal(VmError::InvalidOperand)
}

/// Source-owned name. The text is immutable and independent of the moving heap.
#[derive(Clone, Copy)]
pub(crate) struct BindingName<'a> {
    pub(crate) context: &'a ExecutionContext,
    pub(crate) site: (u32, u32),
    pub(crate) text: &'a str,
}

impl<'a> BindingName<'a> {
    pub(crate) fn new(
        context: &'a ExecutionContext,
        function_id: u32,
        index: u32,
    ) -> Result<Self, CommittedValueError> {
        let text = context
            .string_constant_str_for_function(function_id, index)
            .ok_or_else(invalid)?;
        Ok(Self {
            context,
            site: (function_id, index),
            text,
        })
    }

    fn in_realm<T>(
        self,
        vm: &mut Interpreter,
        execute: impl FnOnce(&mut Interpreter) -> Result<T, CommittedValueError>,
    ) -> Result<T, CommittedValueError> {
        if let Some(realm) = vm.foreign_function_realm(self.site.0) {
            vm.with_host_realm_id(realm, |vm| Ok(execute(vm)))
                .map_err(Fatal)?
        } else {
            execute(vm)
        }
    }

    pub(crate) fn store(
        self,
        vm: &mut Interpreter,
        stack: &mut ActivationStack,
        value: Value,
        policy: GlobalWrite,
    ) -> Result<(), CommittedValueError> {
        self.in_realm(vm, |vm| vm.store_global_binding(stack, self, value, policy))
    }

    pub(crate) fn exists(
        self,
        vm: &mut Interpreter,
        stack: &mut ActivationStack,
    ) -> Result<Value, CommittedValueError> {
        self.in_realm(vm, |vm| {
            vm.global_binding_exists(stack, self.context, self.text)
        })
    }

    fn lookup(
        self,
        vm: &Interpreter,
        base: Value,
        depth: u16,
    ) -> Result<Lookup, CommittedValueError> {
        let start = context_operand(base).map_err(Fatal)?;
        Ok(context::lookup(&vm.gc_heap, start, depth, self.text))
    }

    fn assign_slot(
        self,
        vm: &mut Interpreter,
        target: ContextHandle,
        slot: u16,
        fallback: BindingStoreFallback,
        value: Value,
    ) -> Result<(), CommittedValueError> {
        match fallback {
            BindingStoreFallback::Mutable => vm
                .write_resolved_slot(target, slot, value, SlotWrite::Checked)
                .map_err(|fault| fault.committed(vm, self.context)),
            BindingStoreFallback::ImmutableIgnore => Ok(()),
            BindingStoreFallback::ImmutableThrow => {
                let old = context::read_slot(&vm.gc_heap, target, slot).ok_or_else(invalid)?;
                if old.is_hole() {
                    return Err(
                        SlotFault::uninitialized(vm, target, slot).committed(vm, self.context)
                    );
                }
                Err(JavaScript(vm.err_type(
                    format!("Assignment to constant variable '{}'.", self.text).into(),
                )))
            }
        }
    }

    /// PutValue must recheck the name against the selected extension. The
    /// RHS can delete the binding or compact the vector, but cannot redirect
    /// the already resolved reference into a different environment.
    fn store_ref(
        self,
        vm: &mut Interpreter,
        stack: &mut ActivationStack,
        reference: Value,
        mode: StoreRefMode,
        value: Value,
    ) -> Result<(), CommittedValueError> {
        if let Some(owner) = reference.as_eval_extension() {
            if mode.strict {
                let entry = crate::eval_env::Entry::find(&vm.gc_heap, owner, self.text)
                    .ok_or_else(|| JavaScript(vm.err_undefined_ident(self.text.into())))?;
                entry.write(&mut vm.gc_heap, value);
            } else {
                crate::eval_env::extension_set_or_insert(&mut vm.gc_heap, owner, self.text, value);
            }
            Ok(())
        } else if let Some(target) = reference.as_context() {
            self.assign_slot(
                vm,
                target,
                mode.slot.ok_or_else(invalid)?,
                mode.fallback,
                value,
            )
        } else if reference.is_undefined() {
            self.store(vm, stack, value, GlobalWrite::assignment(mode.strict))
        } else {
            Err(invalid())
        }
    }
}

pub(crate) struct BindingSite<'a> {
    context: &'a ExecutionContext,
    function_id: u32,
    fields: FixedOperands<'a>,
}

impl<'a> BindingSite<'a> {
    pub(crate) fn new(
        context: &'a ExecutionContext,
        function_id: u32,
        instruction: CodeBlockInstruction<'a>,
    ) -> Self {
        Self {
            context,
            function_id,
            fields: instruction.fixed(),
        }
    }

    pub(crate) fn word(&self, position: u8) -> u32 {
        self.fields.word(usize::from(position))
    }

    fn name(&self, position: u8) -> Result<BindingName<'a>, CommittedValueError> {
        BindingName::new(self.context, self.function_id, self.word(position))
    }

    pub(crate) fn execute(
        &self,
        vm: &mut Interpreter,
        stack: &mut ActivationStack,
        operation: BindingSemantics,
        first: Value,
        second: Value,
    ) -> Result<Value, CommittedValueError> {
        use BindingSemantics::{Delete, Read, Write};
        let imm = |field| self.word(field) as i32;
        let coordinate = |field| ContextCoord::from_imm32(imm(field)).ok_or_else(invalid);
        match operation {
            Read(BindingRead::GlobalThis { .. }) => {
                return vm
                    .global_this_for_function(self.function_id)
                    .map(Value::object)
                    .map_err(Fatal);
            }
            Read(BindingRead::Global { name, missing, .. }) => {
                return vm.load_global_identifier(
                    stack,
                    self.context,
                    self.function_id,
                    self.word(name),
                    missing,
                );
            }
            Read(BindingRead::Exists { name, .. }) => return self.name(name)?.exists(vm, stack),
            Read(BindingRead::ContextSlot { coord, .. }) => {
                return vm
                    .load_context_slot_value(first, coordinate(coord)?, true)
                    .map_err(|fault| fault.committed(vm, self.context));
            }
            Read(BindingRead::LookupSlot { name, coord, .. }) => {
                let coord = coordinate(coord)?;
                return match self.name(name)?.lookup(vm, first, coord.depth)? {
                    Lookup::Extension(entry) => Ok(entry.read(&vm.gc_heap)),
                    Lookup::Outer(Some(target)) => vm
                        .load_context_slot_value(
                            Value::context(target),
                            ContextCoord { depth: 0, ..coord },
                            true,
                        )
                        .map_err(|fault| fault.committed(vm, self.context)),
                    Lookup::Outer(None) => Err(invalid()),
                };
            }
            Read(BindingRead::LookupGlobal {
                name,
                depth,
                missing,
                ..
            }) => {
                let name = self.name(name)?;
                if let Lookup::Extension(entry) = name.lookup(vm, first, self.word(depth) as u16)? {
                    return Ok(entry.read(&vm.gc_heap));
                }
                return match vm.probe_global_identifier(self.function_id, name.site.1) {
                    Ok(value) => Ok(value),
                    Err(miss) => miss.resolve_name(vm, stack, name, missing),
                };
            }
            Read(BindingRead::ResolveRef { name, target, .. }) => {
                let target = LookupRefTarget::from_imm32(imm(target));
                return match self.name(name)?.lookup(vm, first, target.depth())? {
                    Lookup::Extension(entry) => Ok(entry.reference()),
                    Lookup::Outer(_) if matches!(target, LookupRefTarget::Global { .. }) => {
                        Ok(Value::UNDEFINED)
                    }
                    Lookup::Outer(base) => base.map(Value::context).ok_or_else(invalid),
                };
            }
            Write(BindingWrite::Global { name, strict, .. }) => {
                self.name(name)?.store(
                    vm,
                    stack,
                    first,
                    GlobalWrite::assignment(self.word(strict) != 0),
                )?;
            }
            Write(BindingWrite::GlobalChecked { name, .. }) => {
                self.name(name)?
                    .store(vm, stack, first, GlobalWrite::checked(second)?)?;
            }
            Write(
                BindingWrite::ContextSlot { coord, .. } | BindingWrite::BindThis { coord, .. },
            ) => {
                let mode = if matches!(operation, Write(BindingWrite::BindThis { .. })) {
                    SlotWrite::BindThis
                } else {
                    SlotWrite::Checked
                };
                vm.write_context_slot(second, coordinate(coord)?, first, mode)
                    .map_err(|fault| fault.committed(vm, self.context))?;
            }
            Write(BindingWrite::LookupSlot {
                name,
                coord,
                fallback,
                ..
            }) => {
                let name = self.name(name)?;
                let coord = coordinate(coord)?;
                let fallback =
                    BindingStoreFallback::from_imm32(imm(fallback)).ok_or_else(invalid)?;
                match name.lookup(vm, second, coord.depth)? {
                    Lookup::Extension(entry) => entry.write(&mut vm.gc_heap, first),
                    Lookup::Outer(Some(target)) => {
                        name.assign_slot(vm, target, coord.slot, fallback, first)?
                    }
                    Lookup::Outer(None) => return Err(invalid()),
                }
            }
            Write(BindingWrite::LookupGlobal { name, mode, .. }) => {
                let name = self.name(name)?;
                let mode = LookupGlobalMode::from_imm32(imm(mode)).ok_or_else(invalid)?;
                match name.lookup(vm, second, mode.depth)? {
                    Lookup::Extension(entry) => entry.write(&mut vm.gc_heap, first),
                    Lookup::Outer(_) => {
                        name.store(vm, stack, first, GlobalWrite::assignment(mode.strict))?
                    }
                }
            }
            Write(BindingWrite::StoreRef { name, mode, .. }) => {
                let mode = StoreRefMode::from_imm32(imm(mode)).ok_or_else(invalid)?;
                self.name(name)?.store_ref(vm, stack, second, mode, first)?;
            }
            Write(BindingWrite::DeclareEvalVar {
                name, var_depth, ..
            }) => {
                vm.bind_eval_var(
                    first,
                    self.name(name)?.text,
                    self.word(var_depth) as u16,
                    None,
                )
                .map_err(JavaScript)?;
            }
            Write(BindingWrite::VarScope {
                name, var_depth, ..
            }) => {
                vm.bind_eval_var(
                    second,
                    self.name(name)?.text,
                    self.word(var_depth) as u16,
                    Some(first),
                )
                .map_err(JavaScript)?;
            }
            Delete(
                BindingDelete::LookupSlot { name, depth, .. }
                | BindingDelete::LookupGlobal { name, depth, .. },
            ) => {
                let name = self.name(name)?;
                if let Lookup::Extension(entry) = name.lookup(vm, first, self.word(depth) as u16)? {
                    entry.delete(&mut vm.gc_heap);
                    return Ok(Value::TRUE);
                }
                if matches!(operation, Delete(BindingDelete::LookupSlot { .. })) {
                    return Ok(Value::FALSE);
                }
                return name.in_realm(vm, |vm| {
                    if vm.global_lexicals().contains_key(name.text) {
                        return Ok(Value::FALSE);
                    }
                    crate::object::delete(&mut vm.global_this(), &mut vm.gc_heap, name.text)
                        .map(Value::boolean)
                        .map_err(|e| JavaScript(e.into()))
                });
            }
        }
        Ok(Value::UNDEFINED)
    }

    pub(crate) fn declare(
        &self,
        vm: &mut Interpreter,
        stack: &mut ActivationStack,
        operation: GlobalDeclarationSemantics,
        value: Value,
    ) -> Result<(), CommittedValueError> {
        use GlobalDeclarationSemantics::*;
        let name = match operation {
            DeclareVar { name, .. }
            | DeclareLexical { name, .. }
            | Validate { name, .. }
            | DefineVar { name, .. }
            | DefineFunction { name, .. }
            | InitializeLexical { name, .. } => self.name(name)?,
        };
        name.in_realm(vm, |vm| {
            let text = name.text;
            match operation {
                DeclareVar { configurable, .. } => {
                    vm.declare_global_var_value(text, self.word(configurable) != 0)
                }
                DeclareLexical { is_const, .. } => {
                    vm.declare_global_lex_value(text, self.word(is_const) != 0)
                }
                Validate {
                    declaration_kind, ..
                } => {
                    let kind =
                        GlobalDeclarationKind::from_imm32(self.word(declaration_kind) as i32)
                            .ok_or_else(invalid)?;
                    vm.validate_global_decl_value(text, kind)
                }
                DefineVar { .. } => {
                    return vm.define_global_var_value(self.context, stack, text, value);
                }
                DefineFunction { deletable, .. } => {
                    vm.define_global_function_value(text, value, self.word(deletable) != 0)
                }
                InitializeLexical { .. } => vm.init_global_lex_value(text, value),
            }
            .map_err(JavaScript)
        })
    }
}
