//! Source-ordered binding operations over verified fixed fields.
//!
//! # Contents
//! - [BindingSite] borrows the fields of one instruction and its owning source.
//! - [BindingName] resolves the constant once and retains its scalar cache key.
//! - Single reads consume a lookup hit immediately. Assignments retain the owner
//!   of a matching extension across the RHS and use ordinary stores on a miss.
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
use crate::context::{self, Lookup};
use crate::context_ops::{SlotWrite, context_operand};
use crate::eval_env::{Entry, extension_set_or_insert};
use crate::global_ops::GlobalWrite;
use crate::{ActivationStack, CodeBlockInstruction, ExecutionContext, Interpreter, Value, VmError};
use otter_bytecode::opcode_schema::{
    BindingDelete, BindingRead, BindingSemantics, BindingWrite, GlobalDeclarationKind,
    GlobalDeclarationSemantics,
};
use otter_bytecode::{ContextCoord, wordcode::FixedOperands};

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

    /// A saved owner is stable across guest effects, an entry index is not.
    /// Recheck membership in that owner only, even when the RHS introduced
    /// another binding closer to the current frame.
    fn extension_entry(
        self,
        vm: &Interpreter,
        base: Value,
    ) -> Result<Option<Entry>, CommittedValueError> {
        let owner = base.as_eval_extension().ok_or_else(invalid)?;
        Ok(Entry::find(&vm.gc_heap, owner, self.text))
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
            Read(BindingRead::ResolveExtension {
                name, skip, count, ..
            }) => {
                let start = context_operand(first)
                    .map_err(Fatal)?
                    .and_then(|base| context::walk(&vm.gc_heap, base, self.word(skip) as u16));
                return Ok(
                    match context::lookup(
                        &vm.gc_heap,
                        start,
                        self.word(count) as u16,
                        self.name(name)?.text,
                    ) {
                        Lookup::Extension(entry) => entry.reference(),
                        Lookup::Outer(_) => Value::UNDEFINED,
                    },
                );
            }
            Read(BindingRead::Extension { name, .. }) => {
                return self
                    .name(name)?
                    .extension_entry(vm, first)?
                    .map(|entry| entry.read(&vm.gc_heap))
                    .ok_or_else(invalid);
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
            Write(BindingWrite::Extension { name, strict, .. }) => {
                let name = self.name(name)?;
                if self.word(strict) != 0 {
                    let entry = name
                        .extension_entry(vm, second)?
                        .ok_or_else(|| JavaScript(vm.err_undefined_ident(name.text.into())))?;
                    entry.write(&mut vm.gc_heap, first);
                } else {
                    let owner = second.as_eval_extension().ok_or_else(invalid)?;
                    extension_set_or_insert(&mut vm.gc_heap, owner, name.text, first);
                }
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
            Delete(BindingDelete::Extension { name, .. }) => {
                if let Some(entry) = self.name(name)?.extension_entry(vm, first)? {
                    entry.delete(&mut vm.gc_heap);
                }
                return Ok(Value::TRUE);
            }
            Delete(BindingDelete::Global { name, .. }) => {
                let name = self.name(name)?;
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
