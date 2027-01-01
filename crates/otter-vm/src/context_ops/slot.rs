//! Noncollecting reads and writes of captured bindings.
//!
//! # Contents
//! - Captured reads follow traced parents under one pin and exclude eval extensions.
//! - [SlotWrite] selects assignment, initialization or derived receiver binding.
//! - [SlotFault] defers diagnostics until the caller has published the source.
//!
//! # Invariants
//! A failure carries only scalar descriptor coordinates and leaves the slot
//! untouched. A successful store runs the barrier and watch invalidation once.
//! Neither a read nor a write resolves descriptors or reenters the VM.
//!
//! # See also
//! [crate::context] for storage and [crate::binding_dispatch] for committed calls.

#![forbid(unsafe_code)]

use super::{DERIVED_THIS_UNINITIALIZED, SUPER_CALLED_TWICE};
use crate::context::{self, ContextHandle};
use crate::{ExecutionContext, Interpreter, Value, VmError};
use otter_bytecode::{ContextCoord, SlotKind};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SlotWrite {
    Unchecked,
    Checked,
    BindThis,
}

#[derive(Debug)]
pub(crate) enum SlotFault {
    InvalidOperand,
    Uninitialized {
        function_id: u32,
        scope_index: u16,
        slot: u16,
    },
    AlreadyBound,
}

impl SlotFault {
    #[cold]
    pub(crate) fn uninitialized(vm: &Interpreter, target: ContextHandle, slot: u16) -> Self {
        let (function_id, scope_index) = context::scope_identity(&vm.gc_heap, target);
        Self::Uninitialized {
            function_id,
            scope_index,
            slot,
        }
    }

    #[cold]
    pub(crate) fn committed(
        self,
        vm: &Interpreter,
        context: &ExecutionContext,
    ) -> crate::CommittedValueError {
        match self {
            Self::InvalidOperand => crate::CommittedValueError::Fatal(VmError::InvalidOperand),
            _ => crate::CommittedValueError::JavaScript(self.error(vm, context)),
        }
    }

    #[cold]
    pub(crate) fn error(self, vm: &Interpreter, context: &ExecutionContext) -> VmError {
        let (function_id, scope_index, slot) = match self {
            Self::InvalidOperand => return VmError::InvalidOperand,
            Self::AlreadyBound => return vm.err_this_uninit(SUPER_CALLED_TWICE.into()),
            Self::Uninitialized {
                function_id,
                scope_index,
                slot,
            } => (function_id, scope_index, slot),
        };
        let entry = vm.entry_function(Some(context), function_id).ok();
        let described = entry
            .as_ref()
            .and_then(|entry| entry.scope(scope_index).ok())
            .and_then(|scope| scope.slots.get(usize::from(slot)));
        match described {
            Some(slot) if slot.kind == SlotKind::DerivedThis => {
                vm.err_this_uninit(DERIVED_THIS_UNINITIALIZED.into())
            }
            Some(slot) => vm.err_this_uninit(
                format!("Cannot access '{}' before initialization", slot.name).into(),
            ),
            _ => VmError::TemporalDeadZone {
                local_index: u32::from(slot),
            },
        }
    }
}

impl Interpreter {
    #[inline]
    fn context_target(&self, ctx: Value, coord: ContextCoord) -> Result<ContextHandle, SlotFault> {
        let base = ctx.as_context().ok_or(SlotFault::InvalidOperand)?;
        if coord.depth == 0 {
            return Ok(base);
        }
        context::walk(&self.gc_heap, base, coord.depth).ok_or(SlotFault::InvalidOperand)
    }

    #[inline]
    pub(crate) fn load_context_slot_value(
        &self,
        ctx: Value,
        coord: ContextCoord,
        checked: bool,
    ) -> Result<Value, SlotFault> {
        let base = ctx.as_context().ok_or(SlotFault::InvalidOperand)?;
        crate::heap_read::inspect(&self.gc_heap, base, |mut pin| {
            for _ in 0..coord.depth {
                let ((), [parent]) = crate::heap_read::children(pin, (), |body, ()| {
                    (
                        (),
                        [body.parent_handle().unwrap_or_else(ContextHandle::null)],
                    )
                });
                pin = parent.ok_or(SlotFault::InvalidOperand)?;
            }
            pin.read_words(|body, words| {
                if coord.slot >= body.slot_count {
                    return Err(SlotFault::InvalidOperand);
                }
                let value = Value::from_abi_bits(words[usize::from(coord.slot)]);
                if checked && value.is_hole() {
                    return Err(SlotFault::Uninitialized {
                        function_id: body.scope_function_id,
                        scope_index: body.scope_index(),
                        slot: coord.slot,
                    });
                }
                Ok(value)
            })
        })
    }

    /// Raw value of the `DerivedThis` slot a `ReturnDerived` completion named;
    /// the hole while `super()` has not run.
    pub(crate) fn derived_this_slot_value(
        &self,
        ctx: Value,
        coord: otter_bytecode::ContextCoord,
    ) -> Result<Value, VmError> {
        let target = self
            .context_target(ctx, coord)
            .map_err(|_| VmError::InvalidOperand)?;
        context::read_slot(&self.gc_heap, target, coord.slot).ok_or(VmError::InvalidOperand)
    }

    #[inline]
    pub(crate) fn write_context_slot(
        &mut self,
        ctx: Value,
        coord: ContextCoord,
        value: Value,
        mode: SlotWrite,
    ) -> Result<(), SlotFault> {
        let target = self.context_target(ctx, coord)?;
        self.write_resolved_slot(target, coord.slot, value, mode)
    }

    /// An eval lookup already reached its declaring environment.
    pub(crate) fn write_resolved_slot(
        &mut self,
        target: ContextHandle,
        slot: u16,
        value: Value,
        mode: SlotWrite,
    ) -> Result<(), SlotFault> {
        if mode != SlotWrite::Unchecked {
            let current =
                context::read_slot(&self.gc_heap, target, slot).ok_or(SlotFault::InvalidOperand)?;
            match (mode, current.is_hole()) {
                (SlotWrite::Checked, true) => {
                    return Err(SlotFault::uninitialized(self, target, slot));
                }
                (SlotWrite::BindThis, false) => return Err(SlotFault::AlreadyBound),
                _ => {}
            }
        }
        context::write_slot(&mut self.gc_heap, target, slot, value)
            .then_some(())
            .ok_or(SlotFault::InvalidOperand)
    }
}
