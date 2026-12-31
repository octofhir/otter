//! Shared semantics for source binding and global declaration instructions.
//!
//! # Contents
//! - [BindingSite] holds the executing function and its immutable operands.
//! - [BindingSite::execute] resolves reads, writes, deletions and eval references.
//! - [BindingSite::declare] performs one global declaration or initialization.
//!
//! # Invariants
//! - Both execution paths supply the same schema-ordered values. Register
//!   access, rooting, PC publication and completion belong to the caller.
//! - Each kernel runs exactly once. Invalid static operands are fatal, while
//!   language failures retain their JavaScript completion.
//! - The source function selects the realm, including for inlined native calls.
//!
//! # See also
//! - [crate::runtime_activation] for native input rooting.
//! - [crate::global_ops] and [crate::context_ops] for environment records.

#![forbid(unsafe_code)]

use crate::context_ops::{SlotFault, SlotWrite};
use crate::{ActivationStack, CommittedValueError, ExecutionContext, Interpreter, Value, VmError};
use otter_bytecode::opcode_schema::{
    BindingDelete, BindingRead, BindingSemantics, BindingWrite, GlobalDeclarationSemantics,
};

pub(crate) struct BindingSite<'a> {
    pub(crate) context: &'a ExecutionContext,
    pub(crate) function_id: u32,
    pub(crate) instruction: crate::CodeBlockInstruction<'a>,
}

fn flag(value: i32) -> Result<bool, CommittedValueError> {
    match value {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(CommittedValueError::Fatal(VmError::InvalidOperand)),
    }
}

impl BindingSite<'_> {
    #[inline]
    fn word(&self, operand: u8) -> Result<u32, CommittedValueError> {
        self.instruction
            .word(usize::from(operand))
            .ok_or(CommittedValueError::Fatal(VmError::InvalidOperand))
    }

    #[inline]
    fn immediate(&self, operand: u8) -> Result<i32, CommittedValueError> {
        self.word(operand).map(|word| word as i32)
    }

    pub(crate) fn execute(
        &self,
        vm: &mut Interpreter,
        stack: &mut ActivationStack,
        operation: BindingSemantics,
        value0: Value,
        value1: Value,
    ) -> Result<Value, CommittedValueError> {
        let (context, function_id) = (self.context, self.function_id);
        let failure = |fault: SlotFault, vm: &Interpreter| match fault {
            SlotFault::InvalidOperand => CommittedValueError::Fatal(VmError::InvalidOperand),
            _ => CommittedValueError::JavaScript(fault.error(vm, context)),
        };
        match operation {
            BindingSemantics::Read(BindingRead::GlobalThis { .. }) => vm
                .global_this_for_function(function_id)
                .map(Value::object)
                .map_err(CommittedValueError::Fatal),
            BindingSemantics::Read(BindingRead::Global { name, missing, .. }) => {
                vm.load_global_identifier(stack, context, function_id, self.word(name)?, missing)
            }
            BindingSemantics::Read(BindingRead::Exists { name, .. }) => {
                let name_idx = self.word(name)?;
                vm.global_binding_exists_value(stack, context, function_id, name_idx)
            }
            BindingSemantics::Read(BindingRead::ContextSlot { coord, .. }) => {
                let coord = self.immediate(coord)?;
                vm.load_context_slot_value(value0, coord, true)
                    .map_err(|fault| failure(fault, vm))
            }
            BindingSemantics::Read(BindingRead::LookupSlot { name, coord, .. }) => {
                let name_idx = self.word(name)?;
                let coord = self.immediate(coord)?;
                vm.load_lookup_slot_value(context, function_id, value0, name_idx, coord)
                    .map_err(CommittedValueError::JavaScript)
            }
            BindingSemantics::Read(BindingRead::LookupGlobal {
                name,
                depth,
                missing,
                ..
            }) => {
                let name_idx = self.word(name)?;
                let depth = self.immediate(depth)?;
                vm.load_lookup_global_value(
                    context,
                    stack,
                    function_id,
                    value0,
                    name_idx,
                    depth,
                    missing,
                )
            }
            BindingSemantics::Read(BindingRead::ResolveRef { name, target, .. }) => {
                let name_idx = self.word(name)?;
                let target = self.immediate(target)?;
                vm.resolve_lookup_ref_value(context, function_id, value0, name_idx, target)
                    .map_err(CommittedValueError::JavaScript)
            }
            BindingSemantics::Write(BindingWrite::Global { name, strict, .. }) => {
                let name_idx = self.word(name)?;
                let strict = flag(self.immediate(strict)?)?;
                vm.store_global_binding_value(context, stack, function_id, value0, name_idx, strict)
                    .map(|()| Value::undefined())
            }
            BindingSemantics::Write(BindingWrite::GlobalChecked { name, .. }) => {
                let name_idx = self.word(name)?;
                let existed = value1
                    .as_boolean()
                    .ok_or(CommittedValueError::Fatal(VmError::InvalidOperand))?;
                vm.store_global_checked_value(
                    context,
                    stack,
                    function_id,
                    value0,
                    name_idx,
                    existed,
                )
                .map(|()| Value::undefined())
            }
            BindingSemantics::Write(BindingWrite::ContextSlot { coord, .. }) => {
                let coord = self.immediate(coord)?;
                vm.write_context_slot(value1, coord, value0, SlotWrite::Checked)
                    .map_err(|fault| failure(fault, vm))
                    .map(|()| Value::undefined())
            }
            BindingSemantics::Write(BindingWrite::BindThis { coord, .. }) => {
                let coord = self.immediate(coord)?;
                vm.write_context_slot(value1, coord, value0, SlotWrite::BindThis)
                    .map_err(|fault| failure(fault, vm))
                    .map(|()| Value::undefined())
            }
            BindingSemantics::Write(BindingWrite::LookupSlot {
                name,
                coord,
                fallback,
                ..
            }) => {
                let name_idx = self.word(name)?;
                let coord = self.immediate(coord)?;
                let fallback = self.immediate(fallback)?;
                vm.store_lookup_slot_value(
                    context,
                    function_id,
                    value1,
                    name_idx,
                    coord,
                    fallback,
                    value0,
                )
                .map_err(CommittedValueError::JavaScript)
                .map(|()| Value::undefined())
            }
            BindingSemantics::Write(BindingWrite::LookupGlobal { name, mode, .. }) => {
                let name_idx = self.word(name)?;
                let mode = self.immediate(mode)?;
                vm.store_lookup_global_value(
                    context,
                    stack,
                    function_id,
                    value1,
                    name_idx,
                    mode,
                    value0,
                )
                .map(|()| Value::undefined())
            }
            BindingSemantics::Write(BindingWrite::StoreRef { name, mode, .. }) => {
                let name_idx = self.word(name)?;
                let mode = self.immediate(mode)?;
                vm.store_ref_value(context, stack, function_id, value1, name_idx, mode, value0)
                    .map(|()| Value::undefined())
            }
            BindingSemantics::Write(BindingWrite::DeclareEvalVar {
                name, var_depth, ..
            }) => {
                let name_idx = self.word(name)?;
                let var_depth = self.immediate(var_depth)?;
                vm.declare_eval_var_value(context, function_id, value0, name_idx, var_depth)
                    .map_err(CommittedValueError::JavaScript)
                    .map(|()| Value::undefined())
            }
            BindingSemantics::Write(BindingWrite::VarScope {
                name, var_depth, ..
            }) => {
                let name_idx = self.word(name)?;
                let var_depth = self.immediate(var_depth)?;
                vm.store_var_scope_value(context, function_id, value1, name_idx, var_depth, value0)
                    .map_err(CommittedValueError::JavaScript)
                    .map(|()| Value::undefined())
            }
            BindingSemantics::Delete(BindingDelete::LookupSlot { name, depth, .. }) => {
                let name_idx = self.word(name)?;
                let depth = self.immediate(depth)?;
                vm.delete_lookup_slot_value(context, function_id, value0, name_idx, depth)
                    .map_err(CommittedValueError::JavaScript)
            }
            BindingSemantics::Delete(BindingDelete::LookupGlobal { name, depth, .. }) => {
                let name_idx = self.word(name)?;
                let depth = self.immediate(depth)?;
                vm.delete_lookup_global_value(context, function_id, value0, name_idx, depth)
                    .map_err(CommittedValueError::JavaScript)
            }
        }
    }

    pub(crate) fn declare(
        &self,
        vm: &mut Interpreter,
        stack: &mut ActivationStack,
        operation: GlobalDeclarationSemantics,
        value0: Value,
    ) -> Result<(), CommittedValueError> {
        let (context, function_id) = (self.context, self.function_id);
        match operation {
            GlobalDeclarationSemantics::DeclareVar { name, configurable } => {
                let name_idx = self.word(name)?;
                let configurable = flag(self.immediate(configurable)?)?;
                vm.declare_global_var_value(context, function_id, name_idx, configurable)
                    .map_err(CommittedValueError::JavaScript)
            }
            GlobalDeclarationSemantics::DeclareLexical { name, is_const } => {
                let name_idx = self.word(name)?;
                let is_const = flag(self.immediate(is_const)?)?;
                vm.declare_global_lex_value(context, function_id, name_idx, is_const)
                    .map_err(CommittedValueError::JavaScript)
            }
            GlobalDeclarationSemantics::Validate {
                name,
                declaration_kind,
            } => {
                let name_idx = self.word(name)?;
                let kind = self.immediate(declaration_kind)?;
                if !(0..=2).contains(&kind) {
                    return Err(CommittedValueError::Fatal(VmError::InvalidOperand));
                }
                vm.validate_global_decl_value(context, function_id, name_idx, kind)
                    .map_err(CommittedValueError::JavaScript)
            }
            GlobalDeclarationSemantics::DefineVar { name, .. } => {
                let name_idx = self.word(name)?;
                vm.define_global_var_value(context, stack, function_id, name_idx, value0)
            }
            GlobalDeclarationSemantics::DefineFunction {
                name, deletable, ..
            } => {
                let name_idx = self.word(name)?;
                let deletable = flag(self.immediate(deletable)?)?;
                vm.define_global_function_value(context, function_id, name_idx, value0, deletable)
                    .map_err(CommittedValueError::JavaScript)
            }
            GlobalDeclarationSemantics::InitializeLexical { name, .. } => {
                let name_idx = self.word(name)?;
                vm.init_global_lex_value(context, function_id, name_idx, value0)
                    .map_err(CommittedValueError::JavaScript)
            }
        }
    }
}
