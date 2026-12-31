//! Prepare every inlined continuation before committing a generated exit.
//!
//! # Contents
//! [publish] checks exact source positions and expands sparse recipes into
//! the physical window and the queued children's own register buffers.
//!
//! # Invariants
//! No guest allocation, feedback mutation or callback during construction.
//! All fallible recipe checks precede the first write to the physical frame.
//! Parent PCs stand on their calls until the corresponding child returns.
//! Omitted slots are undefined, including slots in a reused physical frame.
//!
//! # See also
//! [crate::prepared_call] for entry semantics and [super] for tier feedback.

#![forbid(unsafe_code)]

use crate::{
    ActivationStack, ExecutionContext, Frame, PreparedCall, Value, VmError, deopt::DeoptFrame,
    prepared_call::EntryBindings,
};
use smallvec::smallvec;
use std::cell::Cell;

fn write_slots(recipe: &DeoptFrame<Value>, window: &[Cell<Value>]) {
    for &(index, value) in &recipe.slots {
        window[usize::from(index)].set(value);
    }
}

pub(super) fn publish(
    context: &ExecutionContext,
    stack: &mut ActivationStack,
    native: &mut Frame,
    outer: &DeoptFrame<Value>,
    children: &[DeoptFrame<Value>],
) -> Result<(), VmError> {
    if native.header.function_id != outer.function_id
        || native.header.register_count != outer.register_count
        || outer.entry.is_some()
        || stack.has_pending_call()
    {
        return Err(VmError::InvalidOperand);
    }
    crate::active_frame::validate_windows(native).map_err(|_| VmError::InvalidOperand)?;
    let mut chain = stack.prepare_chain(children.len());
    let mut parent_width = 0;
    for (index, frame) in std::iter::once(outer).chain(children).enumerate() {
        let owner = context
            .for_function(frame.function_id)
            .map_err(|_| VmError::InvalidOperand)?;
        let function = owner
            .exec_function(frame.function_id)
            .ok_or(VmError::InvalidOperand)?;
        let waiting = index < children.len();
        if frame.register_count != function.register_count
            || function.instruction_byte_pc(frame.resume_pc as usize) != Some(frame.byte_pc)
            || (waiting && frame.resume_pc == 0)
            || frame
                .slots
                .iter()
                .any(|&(register, _)| register >= frame.register_count)
        {
            return Err(VmError::InvalidOperand);
        }
        if index > 0 {
            let entry = frame.entry.ok_or(VmError::InvalidOperand)?;
            if entry.return_register >= parent_width
                || (!entry.new_target.is_undefined()
                    && !function.is_arrow
                    && !function.is_derived_constructor
                    && entry.this.as_object().is_none())
            {
                return Err(VmError::InvalidOperand);
            }
            let mut registers = smallvec![Value::UNDEFINED; usize::from(frame.register_count)];
            let cells = Cell::from_mut(registers.as_mut_slice()).as_slice_of_cells();
            write_slots(frame, cells);
            let mut call = PreparedCall::continuation(
                function,
                entry.return_register,
                EntryBindings {
                    callee: entry.closure,
                    receiver: entry.this,
                    new_target: entry.new_target,
                },
                frame.resume_pc - u32::from(waiting),
                registers,
            );
            // Explicit actuals may differ from the current formal registers.
            // Recipes may elide them only if no observer requires the originals.
            let arguments = frame
                .arguments
                .as_deref()
                .unwrap_or_else(|| &call.initial_registers[..usize::from(function.param_count)]);
            call.arguments.extend_from_slice(arguments);
            if !entry.new_target.is_undefined() {
                if function.is_derived_constructor {
                    call.set_derived_constructor();
                } else if !function.is_arrow {
                    call.set_construct();
                }
            }
            chain.push_back(call);
        }
        parent_width = frame.register_count;
    }
    if !native.enter_interpreter() {
        return Err(VmError::InvalidOperand);
    }
    let registers = native.registers.cells();
    for slot in registers {
        slot.set(Value::UNDEFINED);
    }
    write_slots(outer, registers);
    native.header.pc = outer.resume_pc - u32::from(!children.is_empty());
    stack.publish_chain(chain);
    Ok(())
}
