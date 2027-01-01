//! Super property access shared by interpreted and compiled frames.
//!
//! # Contents
//! - Operand decoding for named and computed super loads and stores.
//!
//! # Invariants
//! - Loads take [destination, home, key]. Stores take [base, key, value].
//!   The compiler captures the store base before the RHS can change it.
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
        let load = matches!(op, Op::LoadSuperProperty | Op::LoadSuperElement);
        let frame = active.frame();
        let receiver = frame.this_value();
        if receiver.is_hole() {
            return Err(js(self.err_this_uninit(
                "must call super constructor in derived class before accessing 'this' or returning from derived constructor".into(),
            )));
        }
        let start = usize::from(load);
        let source = read_register(frame, words[start] as u16).map_err(fatal)?;
        let base = if load {
            self.get_prototype_for_op(&source).map_err(js)?
        } else {
            source
        };
        if base.is_null() || base.is_undefined() {
            return Err(js(self.err_type(
                "cannot access property of null or undefined super reference".into(),
            )));
        }
        self.with_handle_scope(|vm, scope| {
            let base = vm.scoped_value(scope, base);
            let owner = vm.scoped_value(scope, receiver);
            let operand = words[start + 1];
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
