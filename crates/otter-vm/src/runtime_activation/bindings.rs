//! Site-decoded committed binding and global-declaration calls.
//!
//! # Contents
//! - [`RuntimeCall::binding_values`] completes the schema-owned binding family.
//! - [`RuntimeCall::global_declaration_values`] completes the separate global
//!   declaration/initialization family.
//!
//! # Invariants
//! - The physical or inline source function/PC and `OpcodeSchema` are the sole
//!   semantic authority;
//!   the native ABI carries only two boxed SSA values, in
//!   `BindingSemantics::value_operands` order: the stored value first, then
//!   the context or reference register (or the pre-RHS existence Boolean).
//! - `Lookup*` operations decode one schema-owned static hop bound; an
//!   extension probe cannot cross the declaring context.
//! - Structural site, constant, immediate, and context failures are fatal.
//!   Entered JavaScript semantics return only success or a catchable error.
//! - Inputs stay live through the selected kernel. Each arm transfers its
//!   operands once and returns the completion without a further safepoint.
//! - The source and immutable instruction are bound before exclusive VM access.
//!   GlobalThis and global binding operations use that source FID's linked
//!   realm even when the published caller currently runs in another realm.
//! - No operation advances the PC or writes a destination register.
//!
//! # See also
//! - [crate::binding_dispatch::BindingSite] for shared execution semantics.
//! - `otter_bytecode::opcode_schema::BindingSemantics`
//! - [`super::CommittedValueError`]

#![forbid(unsafe_code)]

use super::{CommittedValueError, RuntimeCall};
use crate::{ActivationStack, Interpreter, Value, VmError, binding_dispatch::BindingSite};
use otter_bytecode::opcode_schema::{OpcodeSchema, opcode_schema};

impl RuntimeCall<'_> {
    /// Resolve the source and validate the operation family before entering
    /// the VM. A physical or inlined source lends the same immutable words.
    fn with_binding_site<O>(
        &mut self,
        select: impl FnOnce(&OpcodeSchema) -> Option<O>,
        execute: impl FnOnce(
            &mut Interpreter,
            &mut ActivationStack,
            BindingSite<'_>,
            O,
        ) -> Result<Value, CommittedValueError>,
    ) -> Result<Value, CommittedValueError> {
        let (function_id, instruction_pc) =
            self.semantic_source().map_err(CommittedValueError::Fatal)?;
        let entry = self
            .source
            .context
            .resolve_function(function_id)
            .map_err(|_| CommittedValueError::Fatal(VmError::InvalidOperand))?;
        let context = &*entry.owner;
        let function = entry
            .body()
            .map_err(|_| CommittedValueError::Fatal(VmError::InvalidOperand))?
            .ok_or(CommittedValueError::Fatal(VmError::InvalidOperand))?;
        let instruction = function
            .instr_at_index(instruction_pc as usize)
            .filter(|instruction| instruction.instruction_pc == instruction_pc)
            .ok_or(CommittedValueError::Fatal(VmError::InvalidOperand))?;
        let operation = select(opcode_schema(instruction.op))
            .ok_or(CommittedValueError::Fatal(VmError::InvalidOperand))?;
        let site = BindingSite::new(context, function_id, instruction);
        let vm = self.vm.get_mut();
        vm.record_jit_runtime_stub_class(crate::native_abi::RuntimeStubClass::Reentrant);
        execute(vm, self.stack.get_mut(), site, operation)
    }

    /// Complete the exact schema-typed binding site from boxed SSA inputs.
    pub fn binding_values(
        &mut self,
        value0: Value,
        value1: Value,
    ) -> Result<Value, CommittedValueError> {
        self.with_binding_site(
            |schema| schema.binding,
            |vm, stack, site, operation| {
                vm.with_handle_scope(|vm, scope| {
                    let _inputs = [
                        vm.scoped_value(scope, value0),
                        vm.scoped_value(scope, value1),
                    ];
                    site.execute(vm, stack, operation, value0, value1)
                })
            },
        )
    }

    /// Complete the exact schema-typed global declaration site.
    pub fn global_declaration_values(
        &mut self,
        value0: Value,
    ) -> Result<Value, CommittedValueError> {
        self.with_binding_site(
            |schema| schema.global_declaration,
            |vm, stack, site, operation| {
                vm.with_handle_scope(|vm, scope| {
                    let _input = vm.scoped_value(scope, value0);
                    site.declare(vm, stack, operation, value0)?;
                    Ok(Value::undefined())
                })
            },
        )
    }
}
