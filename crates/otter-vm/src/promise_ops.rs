//! Fulfilled promises for module operations.
//!
//! # Contents
//! - Wrap a register value in an already-fulfilled promise.
//!
//! # Invariants
//! - The published stack roots the input and the promise retains its source context.
//!
//! # See also
//! - [`crate::promise_dispatch`]

use crate::activation_stack::ActivationStack;
use crate::{
    ExecutionContext, Interpreter, Value, VmError, promise_dispatch, read_register, write_register,
};

impl Interpreter {
    pub(crate) fn run_promise_fulfilled_of_regs(
        &mut self,
        context: &ExecutionContext,
        stack: &mut ActivationStack,
        top_idx: usize,
        dst: u16,
        src: u16,
    ) -> Result<(), VmError> {
        let value = read_register(&stack[top_idx], src)?;
        let promise = promise_dispatch::PromiseBuilder::with_context(Some(context.clone()))
            .fulfilled_stack_rooted(self, stack, value)?;
        write_register(&mut stack[top_idx], dst, Value::promise(promise))?;
        stack[top_idx].advance_pc()?;
        Ok(())
    }
}
