//! Borrowed argument windows for bytecode call sites.
//!
//! Call opcodes name argument registers in the operand stream. A checked
//! interval stays in the published caller through trampoline handoff. Scattered
//! inputs and tail replacements use an owned, collector-visible span.
//!
//! # Contents
//! - Wordcode provides the verified argument coordinates.
//! - [`BytecodeArgumentWindow`] for register-backed call arguments.
//! - Only a suspended, non-tail caller can lend a register span.
//!
//! # Invariants
//! - Windows never outlive the caller frame they borrow.
//! - The verifier checks arity and register width. Frozen words supply the
//!   contiguous-range proof. Binding checks the actual frame extent.
//! - Binding preserves the same clone/move semantics as the owned call path:
//!   parameters, rest arrays, and `arguments` snapshots each receive their own
//!   `Value` handle copy when required.
//!
//! # See also
//! - [`crate::call_ops`]
//! - [`crate::native_abi::Frame`]

#![forbid(unsafe_code)]

use smallvec::SmallVec;
use std::cell::Cell;

use crate::{Frame, Value, VmError};
use otter_bytecode::wordcode::ArgumentRegisters;

/// A register slice bound to the currently active caller.
pub(crate) struct BytecodeArgumentWindow<'frame, 'code> {
    cells: &'frame [std::cell::Cell<Value>],
    registers: ArgumentRegisters<'code>,
}

impl<'frame, 'code> BytecodeArgumentWindow<'frame, 'code> {
    #[inline]
    pub(crate) fn new(caller: &'frame Frame, registers: ArgumentRegisters<'code>) -> Self {
        Self {
            cells: caller.registers.cells(),
            registers,
        }
    }

    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.registers.len()
    }

    /// Missing JavaScript actuals are undefined. An invalid register in a
    /// supplied operand is still an execution error.
    #[inline]
    pub(crate) fn argument(&self, index: usize) -> Result<Value, VmError> {
        if index >= self.registers.len() {
            return Ok(Value::UNDEFINED);
        }
        self.value(index)
    }

    #[inline]
    pub(crate) fn value(&self, index: usize) -> Result<Value, VmError> {
        let reg = match self.registers {
            ArgumentRegisters::Consecutive(span) => {
                return self
                    .cells
                    .get(span.range())
                    .and_then(|cells| cells.get(index))
                    .map(Cell::get)
                    .ok_or(VmError::InvalidOperand);
            }
            ArgumentRegisters::Words(words) => {
                *words.get(index).ok_or(VmError::InvalidOperand)? as u16
            }
        };
        self.cells
            .get(reg as usize)
            .map(std::cell::Cell::get)
            .ok_or(VmError::InvalidOperand)
    }

    /// Only verified slices can reserve storage from the bytecode count.
    #[inline]
    pub(crate) fn copy_into(&self, out: &mut SmallVec<[Value; 8]>) -> Result<(), VmError> {
        match self.registers {
            ArgumentRegisters::Consecutive(span) => out.extend(
                self.cells
                    .get(span.range())
                    .ok_or(VmError::InvalidOperand)?
                    .iter()
                    .map(Cell::get),
            ),
            ArgumentRegisters::Words(words) => {
                out.reserve(words.len());
                for &reg in words {
                    out.push(
                        self.cells
                            .get(reg as usize)
                            .ok_or(VmError::InvalidOperand)?
                            .get(),
                    );
                }
            }
        }
        Ok(())
    }

    /// Fill the inline storage used by a native call. Padding is never exposed.
    pub(crate) fn inline<const N: usize>(&self) -> Result<[Value; N], VmError> {
        let mut args = [Value::UNDEFINED; N];
        for (index, slot) in args[..self.registers.len()].iter_mut().enumerate() {
            *slot = self.value(index)?;
        }
        Ok(args)
    }
}
