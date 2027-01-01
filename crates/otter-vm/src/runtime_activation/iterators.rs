//! Iterator operations through a single published activation.
//!
//! # Contents
//! - Fast Array iterator records opened and stepped for generated callees.
//! - Spread acquisition through the full iterator protocol.
//! - Observable iteration continues through the full iterator protocol on a fast miss.
//!
//! # Invariants
//! - A fast record opens only while the realm proves the Array's GetIterator
//!   and `next` built-in, and steps only over plain dense elements.
//! - A fast miss has run no callback and written no iterator or result.
//! - A throw from next marks the current record done after any relocation.
//! - Every input remains rooted through the published runtime activation
//!   during collection.
//! - No materialized interpreter frame or raw register window escapes this
//!   typed boundary.
//!
//! # See also
//! - [`crate::Interpreter::iterator_next_full`]
//! - [`crate::array_prototype::ArrayMethodTag::Values`]

#![forbid(unsafe_code)]

use super::{CommittedValueError, RuntimeCall};
use crate::iterator_record::{RecordStep, write_iterator_result};
use crate::{Value, VmError, write_register};
use CommittedValueError::{Fatal, JavaScript};
use otter_bytecode::{IteratorCloseMode, Op};

impl RuntimeCall<'_> {
    /// Execute one iterator instruction. A fast miss continues in this
    /// binding, so a callback always sees the same source and physical frame.
    pub fn iterator_op(&mut self, op: Op, [a, b, c]: [u16; 3]) -> Result<(), CommittedValueError> {
        let slots = self.frame.view().map_err(Fatal)?.register_count();
        let fits = |reg: u16| usize::from(reg) < slots;
        let pair = |reg: u16| usize::from(reg) + 1 < slots;
        let mut active = self.frame.published(self.stack.get_mut()).map_err(Fatal)?;
        let context = &self.source.context;
        let vm = self.vm.get_mut();
        let id = active.frame().function_id;
        let primordial = || {
            context
                .exec_function(id)
                .is_some_and(|code| code.primordial_iteration)
        };
        use crate::native_abi::RuntimeStubClass::Reentrant;
        match op {
            Op::GetIterator if pair(a) && fits(b) => {
                let primordial = primordial();
                if vm
                    .open_array_record(active.active_mut().map_err(Fatal)?, a, b, primordial)
                    .map_err(JavaScript)?
                {
                    return Ok(());
                }
                vm.record_jit_runtime_stub_class(Reentrant);
                if let Some((method, receiver)) =
                    vm.prepare_iterator_record(context, &mut active, a, b, primordial)?
                {
                    let result = vm
                        .run_callable_sync_rooted(
                            active.stack(),
                            Some(context),
                            &method,
                            receiver,
                            smallvec::SmallVec::new(),
                        )
                        .map_err(CommittedValueError::completed_call)?;
                    let record = vm.wrap_iterator_method_result(
                        context,
                        active.stack(),
                        result,
                        primordial,
                    )?;
                    crate::Interpreter::write_iterator_record(active.frame_mut(), a, record)
                        .map_err(Fatal)?;
                }
                Ok(())
            }
            Op::IteratorClose if pair(a) => {
                let mode = IteratorCloseMode::from_imm32(i32::from(b))
                    .ok_or(Fatal(VmError::InvalidOperand))?;
                let primordial = primordial();
                let Some(iterator) = vm
                    .iterator_close_target(active.active_mut().map_err(Fatal)?, a, primordial)
                    .map_err(JavaScript)?
                else {
                    return Ok(());
                };
                vm.record_jit_runtime_stub_class(Reentrant);
                vm.iterator_close_op(
                    context,
                    active.stack(),
                    primordial,
                    iterator,
                    mode == IteratorCloseMode::Throw,
                )
            }
            Op::IteratorNext if fits(a) && fits(b) && pair(c) => {
                let (value, done) = match vm.probe_iterator_record(active.frame(), c, None)? {
                    RecordStep::Ready(value, done) => (value, done),
                    RecordStep::Get(index) => {
                        vm.record_jit_runtime_stub_class(Reentrant);
                        vm.step_observable_array_record(context, &mut active, c, index)?
                    }
                    RecordStep::Iterator(handle, step) => {
                        vm.record_jit_runtime_stub_class(Reentrant);
                        vm.execute_iterator_step(context, active.stack(), &handle, step)
                            .and_then(|step| {
                                vm.complete_iterator_step(
                                    context,
                                    active.stack(),
                                    handle,
                                    step,
                                    a != b,
                                )
                            })
                            .inspect_err(|_| vm.iterator_mark_done(Value::iterator(handle)))?
                    }
                };
                write_iterator_result(active.frame_mut(), a, b, value, done)
            }
            Op::SpreadAppend if fits(a) && fits(b) => {
                vm.record_jit_runtime_stub_class(Reentrant);
                vm.spread_append(context, &mut active, primordial(), a, b)
            }
            Op::GetAsyncIterator if fits(a) && fits(b) => {
                let source = crate::read_register(active.frame(), b).map_err(Fatal)?;
                vm.record_jit_runtime_stub_class(Reentrant);
                let value = vm.get_async_iterator(context, active.stack(), source)?;
                write_register(active.frame_mut(), a, value).map_err(Fatal)
            }
            _ => Err(Fatal(VmError::InvalidOperand)),
        }
    }
}
