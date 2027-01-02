//! Register operations on a published compiled activation.
//!
//! # Contents
//! - One physical frame check and source-PC policy for interpreter kernels.
//! - Module, private, super, delete, structural, construction and class operations.
//! - Loose equality through short register borrows across observable coercion.
//!
//! # Invariants
//! - The active source owns the constants and the physical frame owns its
//!   roots. No window reference spans allocation or JavaScript execution.
//! - Only callers advance the PC. Synchronous kernels keep the source PC
//!   published through nested calls and on exceptional completion.
//! - Errors keep their original disposition and the VM's throwing state.
//!
//! # See also
//! - [`super::RuntimeCall`] binds services once for each transition.
//! - [`super::iterators`] uses the same completion rule after a fast miss.

#![forbid(unsafe_code)]

use super::{CommittedValueError, RuntimeCall};
use crate::{
    ExecutionContext, Interpreter, Value, VmError, activation_stack::DispatchFrame,
    native_abi::RuntimeStubClass, read_register, write_register,
};
use otter_bytecode::Op;

use CommittedValueError::{Fatal, JavaScript};

impl RuntimeCall<'_> {
    /// Admit only the top physical frame. Keep calls into shared interpreter
    /// kernels scoped to this activation, including their completion PC.
    pub(super) fn with_instruction(
        &mut self,
        execute: impl FnOnce(
            &mut Interpreter,
            &ExecutionContext,
            &mut DispatchFrame<'_>,
        ) -> Result<(), CommittedValueError>,
    ) -> Result<(), CommittedValueError> {
        let pc = self.pc();
        let mut active = self.frame.published(self.stack.get_mut()).map_err(Fatal)?;
        let vm = self.vm.get_mut();
        vm.record_jit_runtime_stub_class(RuntimeStubClass::Reentrant);
        execute(vm, &self.source.context, &mut active)?;
        debug_assert_eq!(self.pc(), pc);
        Ok(())
    }

    /// Validate all three registers before coercion. The destination may be
    /// an input, and the conversion may run user code or throw.
    pub fn loose_equal(
        &mut self,
        dst: u16,
        lhs: u16,
        rhs: u16,
        negate: bool,
    ) -> Result<(), CommittedValueError> {
        let (left, right) = {
            let frame = self.frame.view().map_err(Fatal)?;
            if usize::from(dst) >= frame.register_count() {
                return Err(Fatal(VmError::InvalidOperand));
            }
            (
                frame.read(lhs).map_err(Fatal)?,
                frame.read(rhs).map_err(Fatal)?,
            )
        };
        let vm = self.vm.get_mut();
        vm.record_jit_runtime_stub_class(RuntimeStubClass::Reentrant);
        let equal =
            vm.loose_equal_with_context(self.stack.get_mut(), &self.source.context, &left, &right)?;
        self.write(dst, Value::boolean(equal ^ negate))
            .map_err(Fatal)
    }

    /// Complete a synchronous module operation.
    pub fn module_op(&mut self, op: Op, dst: u16, operand: u32) -> Result<(), CommittedValueError> {
        self.with_instruction(|vm, context, active| {
            let function = context
                .exec_function(active.frame().function_id)
                .ok_or(Fatal(VmError::InvalidOperand))?;
            vm.run_module_op(context, function, active, op, dst, operand)
        })
    }

    /// Complete a private access or brand check.
    pub fn private_op(&mut self, op: Op, words: [u32; 3]) -> Result<(), CommittedValueError> {
        self.with_instruction(|vm, context, active| vm.run_private_op(context, active, op, words))
    }

    /// Resolve a super access in the published function's own chunk.
    pub fn super_op(&mut self, op: Op, words: [u32; 3]) -> Result<(), CommittedValueError> {
        self.with_instruction(|vm, context, active| {
            let strict = context.function_is_strict(active.frame().function_id);
            vm.run_super_op(context, active, op, words, strict)
        })
    }

    /// Complete a delete against the published register window. No native
    /// frame view survives key conversion or a proxy trap.
    pub fn delete_op(
        &mut self,
        opcode: u8,
        arg0: u64,
        arg1: u64,
        arg2: u64,
    ) -> Result<(), CommittedValueError> {
        let op = match opcode {
            op if op == Op::DeleteProperty as u8 => Op::DeleteProperty,
            op if op == Op::DeleteElement as u8 => Op::DeleteElement,
            _ => return Err(Fatal(VmError::InvalidOperand)),
        };
        self.with_instruction(|vm, context, active| {
            let strict = context.function_is_strict(active.frame().function_id);
            let value =
                vm.delete_reference(active, context, op, arg1 as u16, arg2 as u32, strict)?;
            write_register(active.frame_mut(), arg0 as u16, value).map_err(Fatal)
        })
    }

    /// Enumerate keys or copy own properties, including proxy effects.
    pub fn structural_op(&mut self, op: Op, words: [u16; 3]) -> Result<(), CommittedValueError> {
        let [first, second, third] = words;
        self.with_instruction(|vm, context, active| {
            let source = read_register(active.frame(), second).map_err(Fatal)?;
            match op {
                Op::ForInKeys => {
                    let keys = vm.for_in_keys(active.stack(), context, source)?;
                    write_register(active.frame_mut(), first, keys).map_err(Fatal)
                }
                Op::CopyDataProperties => {
                    let target = read_register(active.frame(), first).map_err(Fatal)?;
                    let excluded = read_register(active.frame(), third).map_err(Fatal)?;
                    vm.copy_data_properties(context, active.stack(), target, source, excluded)
                }
                _ => Err(Fatal(VmError::InvalidOperand)),
            }
        })
    }

    /// Append to an array or collect actuals beyond the declared parameters.
    pub fn construct_op(
        &mut self,
        op: Op,
        first: u16,
        second: u16,
    ) -> Result<(), CommittedValueError> {
        match op {
            Op::ArrayPush => {
                // Both frame representations already publish their register
                // windows. The shared array kernel roots the queue on growth.
                let array = self
                    .read(first)
                    .map_err(Fatal)?
                    .as_array()
                    .ok_or(JavaScript(VmError::TypeMismatch))?;
                let value = self.read(second).map_err(Fatal)?;
                let vm = self.vm.get_mut();
                vm.record_jit_runtime_stub_class(RuntimeStubClass::Reentrant);
                vm.push_array_operands(array, value, || self.stack.get())
                    .map_err(JavaScript)
            }
            Op::CollectRest => {
                let mut frame = self.frame.view_mut().map_err(Fatal)?;
                let parameters = self
                    .source
                    .context
                    .exec_function(frame.function_id())
                    .ok_or(Fatal(VmError::InvalidOperand))?
                    .param_count;
                let vm = self.vm.get_mut();
                vm.record_jit_runtime_stub_class(RuntimeStubClass::Reentrant);
                let value = vm
                    .array_from_actuals(frame.as_ref().actuals_after(usize::from(parameters)))
                    .map_err(JavaScript)?;
                frame.write(first, value).map_err(Fatal)
            }
            _ => Err(JavaScript(VmError::InvalidOperand)),
        }
    }

    /// Decode the packed destination and source lanes once. The class
    /// constructor itself enters through the typed class operation.
    pub fn class_value_op(
        &mut self,
        op: Op,
        registers: u64,
        immediate: u32,
    ) -> Result<(), CommittedValueError> {
        let dst = registers as u16;
        let src = (registers >> 16) as u16;
        let third = (registers >> 32) as u16;
        self.with_instruction(|vm, context, active| match op {
            Op::Eval => {
                let result = vm
                    .direct_eval_value(
                        context,
                        active,
                        src,
                        third,
                        immediate as i32,
                        context
                            .exec_function(active.frame().function_id)
                            .ok_or(Fatal(VmError::InvalidOperand))?,
                    )
                    .map_err(JavaScript)?;
                write_register(active.frame_mut(), dst, result).map_err(Fatal)
            }
            Op::NewPrivateName | Op::GetTemplateObject => {
                let id = active.frame().function_id;
                let value = if op == Op::NewPrivateName {
                    vm.new_private_name_value(context, immediate)
                } else {
                    vm.get_template_object(context, id, immediate)
                        .map(Value::array)
                }
                .map_err(JavaScript)?;
                write_register(active.frame_mut(), dst, value).map_err(Fatal)
            }
            Op::IsEvalIntrinsic => {
                let value = read_register(active.frame(), src).map_err(Fatal)?;
                let result = Value::boolean(vm.is_eval_intrinsic(value));
                write_register(active.frame_mut(), dst, result).map_err(Fatal)
            }
            Op::DefineMember => {
                let definition = otter_bytecode::MemberDefinition::from_imm32(immediate as i32)
                    .ok_or(Fatal(VmError::InvalidOperand))?;
                let target = read_register(active.frame(), dst).map_err(Fatal)?;
                let key = read_register(active.frame(), src).map_err(Fatal)?;
                let value = read_register(active.frame(), third).map_err(Fatal)?;
                vm.define_member(context, active.stack(), target, key, value, definition)
            }
            Op::HasNamedProperty => {
                let frame = active.frame();
                let key = context
                    .property_atom(immediate)
                    .ok_or(Fatal(VmError::InvalidOperand))?;
                let slot = context.property_feedback_slot(
                    frame.function_id,
                    frame.pc,
                    crate::property_ic::PropertyIcKind::Load,
                );
                let receiver = read_register(frame, src).map_err(Fatal)?;
                let found = match slot
                    .and_then(|slot| slot.probe_named_presence(receiver, &vm.gc_heap))
                {
                    Some(found) => found,
                    None => {
                        vm.has_named_property_miss(context, active.stack(), receiver, key, slot)?
                    }
                };
                write_register(active.frame_mut(), dst, Value::boolean(found)).map_err(Fatal)
            }
            Op::ToNumber => {
                let input = read_register(active.frame(), src).map_err(Fatal)?;
                let number = vm.coerce_to_number(active.stack(), context, &input)?;
                write_register(active.frame_mut(), dst, Value::number(number)).map_err(Fatal)
            }
            _ => Err(Fatal(VmError::InvalidOperand)),
        })
    }
}
