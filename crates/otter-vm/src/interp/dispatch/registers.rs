//! Register and lexical operations in the activation's dispatch loop.
//!
//! # Contents
//! - Primitive conversion, literal cells and frame-local reads.
//! - Checked and unchecked context accesses and global store proofs.
//!
//! # Invariants
//! - Read all inputs before a potentially aliased destination write.
//! - Publish the instruction PC before any allocating fallback.
//! - A strict global assignment consults its pre-RHS existence snapshot.
//!
//! # See also
//! [super] owns the PC and [crate::context_ops] owns TDZ and write barriers.

#![forbid(unsafe_code)]

use super::{
    CodeBlockInstruction, CommittedValueError, Fatal, Interpreter, JavaScript, Op, OpRun, OpStep,
    Value, VmError,
};

impl Interpreter {
    pub(super) fn primitive_register(
        &mut self,
        run: &mut OpRun<'_, '_>,
        view: CodeBlockInstruction<'_>,
    ) -> Result<OpStep, CommittedValueError> {
        let (dst, src, hint) = view.triple();
        let input = run.activation.frame().registers.cells()[src as usize].get();
        if input.is_primitive() {
            return run.write_result(dst, input);
        }
        let hint = otter_bytecode::ToPrimitiveHint::from_index(hint)
            .ok_or(Fatal(VmError::InvalidOperand))?;
        self.op_to_primitive(run.publish(view.instruction_pc), dst, input, hint)
    }

    pub(super) fn convert_register(
        &mut self,
        run: &mut OpRun<'_, '_>,
        view: CodeBlockInstruction<'_>,
    ) -> Result<OpStep, CommittedValueError> {
        let input = run.activation.frame().registers.cells()[view.direct_word(1) as usize].get();
        let folded = match view.op {
            Op::ToNumber | Op::ToNumeric => {
                crate::arithmetic_dispatch::fold_numeric_conversion(view.op, input, &self.gc_heap)
            }
            Op::ToObject => input.is_object_type().then_some(input),
            Op::ToPropertyKey => {
                (input.is_string() || input.is_symbol() || input.is_number()).then_some(input)
            }
            Op::TypeOf => {
                let kind = input.typeof_kind_with_heap(&self.gc_heap);
                let value = self.cached_roots().typeof_strings[kind as usize].get();
                (!value.is_undefined()).then_some(value)
            }
            _ => unreachable!("scalar conversion"),
        };
        let value = match folded {
            Some(value) => value,
            None => {
                run.publish(view.instruction_pc);
                self.scalar_conversion(run.activation.stack(), run.context, view.op, input)?
            }
        };
        run.write_result(view.first_register(), value)
    }

    pub(super) fn read_literal(
        &mut self,
        run: &mut OpRun<'_, '_>,
        view: CodeBlockInstruction<'_>,
    ) -> Result<OpStep, CommittedValueError> {
        let idx = view.direct_word(1);
        let value = match self
            .cached_literal(run.context, idx, view.op)
            .map_err(JavaScript)?
        {
            Some(value) => value,
            None => {
                run.publish(view.instruction_pc);
                self.materialize_literal(run.context, idx, view.op)
                    .map_err(JavaScript)?
            }
        };
        run.write_result(view.first_register(), value)
    }

    pub(super) fn read_slot(
        &mut self,
        run: &mut OpRun<'_, '_>,
        view: CodeBlockInstruction<'_>,
    ) -> Result<OpStep, CommittedValueError> {
        let (dst, src, coord) = view.triple();
        let base = run.activation.frame().registers.cells()[src as usize].get();
        let value = self
            .load_context_slot_value(base, coord as i32, view.op == Op::LoadContextSlotChecked)
            .map_err(|fault| {
                run.publish(view.instruction_pc);
                JavaScript(fault.error(self, run.context))
            })?;
        run.write_result(dst, value)
    }

    pub(super) fn write_slot(
        &mut self,
        run: &mut OpRun<'_, '_>,
        view: CodeBlockInstruction<'_>,
    ) -> Result<OpStep, CommittedValueError> {
        use crate::context_ops::SlotWrite;
        let mode = match view.op {
            Op::BindThisContextSlot => SlotWrite::BindThis,
            Op::StoreContextSlotChecked => SlotWrite::Checked,
            _ => SlotWrite::Unchecked,
        };
        let (src, base, coord) = view.triple();
        let registers = run.activation.frame().registers.cells();
        self.write_context_slot(
            registers[base as usize].get(),
            coord as i32,
            registers[src as usize].get(),
            mode,
        )
        .map_err(|fault| {
            run.publish(view.instruction_pc);
            JavaScript(fault.error(self, run.context))
        })?;
        Ok(OpStep::Next)
    }

    pub(super) fn global_binding(
        &mut self,
        run: &mut OpRun<'_, '_>,
        view: CodeBlockInstruction<'_>,
    ) -> Result<OpStep, CommittedValueError> {
        if view.op == Op::GlobalBindingExists {
            if self.cached_global_exists(run.function_id, view.direct_word(1)) {
                return run.write_result(view.first_register(), Value::TRUE);
            }
        } else {
            let &[src, name, mode] = view.wide::<3>().ok_or(Fatal(VmError::InvalidOperand))?;
            let registers = run.activation.frame().registers.cells();
            let allowed = if view.op == Op::StoreGlobalChecked {
                registers[mode as usize].get().as_boolean() == Some(true)
            } else {
                mode <= 1
            };
            if allowed
                && self.try_store_global_lexical(
                    run.function_id,
                    name,
                    registers[src as usize].get(),
                )
            {
                return Ok(OpStep::Next);
            }
        }
        self.op_binding(run.publish(view.instruction_pc), view)
    }

    pub(super) fn load_value(
        &self,
        run: &mut OpRun<'_, '_>,
        view: CodeBlockInstruction<'_>,
    ) -> Result<OpStep, CommittedValueError> {
        let frame = run.activation.frame();
        let read = |reg: u32| frame.registers.cells()[reg as usize].get();
        let result = match view.op {
            Op::SymbolLoad => {
                let key = otter_bytecode::WellKnown::from_index(view.direct_word(1))
                    .ok_or(Fatal(VmError::InvalidOperand))?;
                Value::symbol(self.well_known_symbols().get(key))
            }
            Op::LogicalNot => Value::boolean(!read(view.direct_word(1)).to_boolean(&self.gc_heap)),
            Op::IsEvalIntrinsic => {
                Value::boolean(self.is_eval_intrinsic(read(view.direct_word(1))))
            }
            Op::LoadGlobalThis => match self.global_this_for_function(run.function_id) {
                Ok(global) => Value::object(global),
                Err(_) => return Err(Fatal(VmError::InvalidOperand)),
            },
            Op::TestTypeOf => {
                let (_, base, test) = view.triple();
                let test = otter_bytecode::TypeOfTest::decode(test as i32)
                    .ok_or(JavaScript(VmError::InvalidOperand))?;
                let kind = frame.registers.cells()[base as usize]
                    .get()
                    .typeof_kind_with_heap(&self.gc_heap);
                Value::boolean((kind == test.kind) != test.negate)
            }
            Op::LoadNumber => run
                .context
                .number_constant(view.direct_word(1))
                .ok_or(JavaScript(VmError::InvalidOperand))?,
            Op::LoadThis => self.frame_this_value(frame).map_err(JavaScript)?,
            Op::LoadNewTarget => frame.new_target(),
            Op::LoadSelf | Op::LoadClosureContext => {
                let callee = frame.self_value();
                if view.op == Op::LoadSelf {
                    callee
                } else {
                    crate::active_frame::closure_context_of(callee, &self.gc_heap)
                }
            }
            _ => unreachable!("register value opcode"),
        };
        run.write_result(view.first_register(), result)
    }
}
