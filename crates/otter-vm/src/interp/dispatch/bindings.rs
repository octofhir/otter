//! Bind verified source fields to the interpreter register window.
//!
//! # Contents
//! - Noncollecting global probes and their published continuations.
//! - Binding and declaration execution over schema-ordered register inputs.
//!
//! # Invariants
//! A failed probe forwards its original name index, value and assignment
//! policy. Each operand comes from the current frame before reentry. Only
//! scalar destination coordinates survive execution.
//!
//! # See also
//! [crate::binding_dispatch] owns the environment semantics.

#![forbid(unsafe_code)]

use super::{
    CodeBlockInstruction, CommittedValueError, Fatal, Interpreter, Op, OpRun, OpStep, Value,
    VmError,
};
use crate::{
    binding_dispatch::{BindingName, BindingSite},
    global_ops::GlobalWrite,
    read_register,
};
use otter_bytecode::opcode_schema::{BindingMissing, opcode_schema};

impl Interpreter {
    pub(super) fn read_global(
        &mut self,
        run: &mut OpRun<'_, '_>,
        instr: CodeBlockInstruction<'_>,
        missing: BindingMissing,
    ) -> Result<OpStep, CommittedValueError> {
        let value = match self.probe_global_identifier(run.function_id, instr.direct_word(1)) {
            Ok(value) => value,
            Err(miss) => {
                run.publish(instr.instruction_pc);
                miss.resolve(self, run.context, run.activation.stack(), missing)?
            }
        };
        run.write_result(instr.first_register(), value)
    }

    pub(super) fn global_binding(
        &mut self,
        run: &mut OpRun<'_, '_>,
        view: CodeBlockInstruction<'_>,
    ) -> Result<OpStep, CommittedValueError> {
        let fid = run.function_id;
        if view.op == Op::GlobalBindingExists {
            let index = view.direct_word(1);
            let value = if self.cached_global_exists(fid, index) {
                Value::TRUE
            } else {
                run.publish(view.instruction_pc);
                BindingName::new(run.context, fid, index)?.exists(self, run.activation.stack())?
            };
            return run.write_result(view.first_register(), value);
        }
        let &[src, index, mode] = view.wide::<3>().ok_or(Fatal(VmError::InvalidOperand))?;
        let registers = run.activation.frame().registers.cells();
        let value = registers[src as usize].get();
        let policy = if view.op == Op::StoreGlobalChecked {
            GlobalWrite::checked(registers[mode as usize].get())?
        } else {
            GlobalWrite::assignment(mode != 0)
        };
        if policy != GlobalWrite::Unresolvable && self.try_store_global_lexical(fid, index, value) {
            return Ok(OpStep::Next);
        }
        run.publish(view.instruction_pc);
        BindingName::new(run.context, fid, index)?.store(
            self,
            run.activation.stack(),
            value,
            policy,
        )?;
        Ok(OpStep::Next)
    }

    /// The caller has already published this instruction. Release the
    /// register window before any operation which may call into JavaScript.
    pub(super) fn op_binding(
        &mut self,
        run: &mut OpRun<'_, '_>,
        instr: CodeBlockInstruction<'_>,
    ) -> Result<OpStep, CommittedValueError> {
        let schema = opcode_schema(instr.op);
        let site = BindingSite::new(run.context, run.function_id, instr);
        let input = |operand: Option<u8>| match operand {
            Some(i) => read_register(run.activation.frame(), site.word(i) as u16).map_err(Fatal),
            None => Ok(Value::UNDEFINED),
        };
        if let Some(operation) = schema.binding {
            let [first, second] = operation.value_operands();
            let values = (input(first)?, input(second)?);
            let result =
                site.execute(self, run.activation.stack(), operation, values.0, values.1)?;
            if let Some(index) = operation.result_operand() {
                return run.write_result(site.word(index) as u16, result);
            }
        } else {
            let declaration = schema
                .global_declaration
                .expect("global declaration opcode");
            let value = input(declaration.value_operands()[0])?;
            site.declare(self, run.activation.stack(), declaration, value)?;
        }
        Ok(OpStep::Next)
    }
}
