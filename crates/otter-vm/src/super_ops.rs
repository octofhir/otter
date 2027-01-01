//! Super property access shared by interpreted and compiled frames.
//!
//! # Contents
//! - Operand decoding for named and computed super loads and stores.
//!
//! # Invariants
//! - Both forms read a verified base/receiver pair. Only the compiler
//!   resolves the lexical receiver and captures the live prototype.
//! - The base and original receiver survive observable key conversion.
//! - The caller owns instruction completion and the source PC.
//!
//! # See also
//! - [Interpreter::resolve_get] and [Interpreter::ordinary_set_data_value].

#![forbid(unsafe_code)]

use crate::{
    CommittedValueError, ExecutionContext, Interpreter, VmError, VmPropertyKey,
    activation_stack::DispatchFrame, read_register, write_register,
};
use otter_bytecode::Op;

impl Interpreter {
    pub(crate) fn run_super_op(
        &mut self,
        context: &ExecutionContext,
        active: &mut DispatchFrame<'_>,
        op: Op,
        words: [u32; 3],
        strict: bool,
    ) -> Result<(), CommittedValueError> {
        let fatal = CommittedValueError::Fatal;
        let js = CommittedValueError::JavaScript;
        let (pair, operand, load) = match op {
            Op::LoadSuperProperty | Op::LoadSuperElement => (words[1], words[2], true),
            Op::SetSuperProperty | Op::SetSuperElement => (words[0], words[1], false),
            _ => return Err(fatal(VmError::InvalidOperand)),
        };
        let pair = pair as u16;
        let frame = active.frame();
        let base = read_register(frame, pair).map_err(fatal)?;
        let receiver = read_register(
            frame,
            pair.checked_add(1).ok_or(fatal(VmError::InvalidOperand))?,
        )
        .map_err(fatal)?;
        if base.is_null() || base.is_undefined() {
            return Err(js(self.err_type(
                "cannot access property of null or undefined super reference".into(),
            )));
        }
        self.with_handle_scope(|vm, scope| {
            let base = vm.scoped_value(scope, base);
            let owner = vm.scoped_value(scope, receiver);
            let mut spelling = Default::default();
            let key = match op {
                Op::LoadSuperProperty | Op::SetSuperProperty => VmPropertyKey::atom(
                    context
                        .property_atom_for_function(active.frame().function_id, operand)
                        .ok_or(fatal(VmError::InvalidOperand))?,
                ),
                Op::LoadSuperElement | Op::SetSuperElement => {
                    let raw = read_register(active.frame(), operand as u16).map_err(fatal)?;
                    vm.scoped_property_key(active.stack(), context, scope, raw, &mut spelling)?
                }
                _ => return Err(fatal(VmError::InvalidOperand)),
            };
            if load {
                let outcome = vm.resolve_get(
                    active.stack(),
                    Some(context),
                    vm.escape_scoped(base),
                    0,
                    owner,
                    &key,
                )?;
                let value = vm.complete_get_sync(active.stack(), Some(context), owner, outcome)?;
                write_register(active.frame_mut(), words[0] as u16, value).map_err(fatal)
            } else {
                let value = read_register(active.frame(), words[2] as u16).map_err(fatal)?;
                let accepted = vm.ordinary_set_data_value(
                    active.stack(),
                    context,
                    vm.escape_scoped(base),
                    &key,
                    value,
                    vm.escape_scoped(owner),
                    0,
                )?;
                if !accepted {
                    vm.failed_set_result(strict, "Cannot assign to super property")
                        .map_err(js)?;
                }
                Ok(())
            }
        })
    }
}
