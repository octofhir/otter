//! Synchronous module operations for interpreted and compiled frames.
//!
//! # Contents
//! - Packed template-tier dispatch for static namespace and binding reads.
//! - Module-record marking, star re-export, and `import.meta.resolve`.
//!
//! # Invariants
//! - Both tiers decode the same operand words and share one operation dispatch.
//! - Constant indices resolve through the compiled frame's owning function.
//! - Promise-producing module evaluation and dynamic import are not owned here;
//!   they remain exact template side exits.
//!
//! # See also
//! - [`crate::module_ops`]
//! - [`crate::Interpreter::run_star_reexport_regs`]

use crate::native_abi::CommittedValueError;
use otter_bytecode::Op;

use crate::{ExecutionContext, Interpreter, VmError, activation_stack::ActivationStack};

impl Interpreter {
    /// Verified bytecode supplies up to three words with zero padding. Compiled callers
    /// pass three packed words. Both callers own PC advancement.
    pub(crate) fn run_module_op(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        frame_index: usize,
        op: Op,
        words: [u32; 3],
    ) -> Result<(), CommittedValueError> {
        let reg = |i: usize| words[i] as u16;
        match op {
            Op::ImportNamespace => self.run_import_namespace_reg(
                context,
                stack,
                frame_index,
                reg(0),
                words[1],
                otter_bytecode::NamespaceMode::from_imm32(words[2] as i32)
                    .ok_or(CommittedValueError::Fatal(VmError::InvalidOperand))?,
            ),
            Op::LoadImportBinding => self.run_load_import_binding_reg(
                context,
                stack,
                frame_index,
                reg(0),
                words[1],
                words[2],
            ),
            Op::StarReexport => {
                self.run_star_reexport_regs(context, stack, frame_index, reg(0), reg(1))
            }
            Op::MarkModuleEvaluated => {
                let url = context
                    .string_constant_str_for_function(stack[frame_index].function_id, words[0])
                    .ok_or(CommittedValueError::Fatal(VmError::InvalidOperand))?;
                self.module_record_mut(url)
                    .map_err(CommittedValueError::Fatal)?
                    .status = crate::module_records::ModuleStatus::Evaluated;
                Ok(())
            }
            Op::ImportMetaResolve => {
                self.run_import_meta_resolve_regs(context, stack, frame_index, reg(0), reg(1))
            }
            _ => return Err(CommittedValueError::Fatal(VmError::InvalidOperand)),
        }
        .map_err(CommittedValueError::JavaScript)
    }
}
