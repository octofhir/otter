//! Native activation register-window descriptor.
//!
//! # Contents
//! - [`RegisterWindow`] exposes the tagged register extent in one [`crate::Frame`].
//! - Field offsets shared by both generated backends.
//!
//! # Invariants
//! Registers are live cells. No access returns a reference to a tagged
//! value or an exclusive slice: argument spans can overlap the window,
//! and a collecting operation can update it. An empty prefix may have a
//! null base and never enters a raw slice constructor.
//! The common trampoline owns storage on the native stack. A descriptor never
//! owns, reallocates, or releases its slots. Generated entries may publish only their initialized formals.
//! Interpreter recovery initializes the remaining suffix before extending the
//! descriptor. The reserved storage stays at the same address.
//!
//! # See also
//! - [`crate::native_abi::call_trampoline`]
//! - [`crate::active_frame`]

use crate::Value;
use std::cell::Cell;

/// C-layout descriptor for one contiguous tagged register window.
#[repr(C, align(8))]
#[derive(Debug, PartialEq, Eq)]
pub struct RegisterWindow {
    base: *mut Value,
    len: u32,
    reserved: u32,
}

impl RegisterWindow {
    pub(crate) fn attached(base: *mut Value, len: usize) -> Self {
        Self {
            base,
            len: u32::try_from(len).expect("register window length exceeds u32"),
            reserved: 0,
        }
    }

    /// Base of initialized tagged slots.
    #[must_use]
    pub fn as_mut_ptr(&self) -> *mut Value {
        self.base
    }

    /// Number of initialized tagged slots.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.len as usize
    }

    /// Whether the window contains no tagged slots.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Borrow the initialized prefix without claiming exclusive ownership.
    #[inline(always)]
    pub(crate) fn cells(&self) -> &[Cell<Value>] {
        if self.is_empty() {
            return &[];
        }
        // SAFETY: the published window owns initialized Value words for
        // this borrow. Cell is transparent and all accesses are thread-local.
        unsafe { std::slice::from_raw_parts(self.base.cast::<Cell<Value>>(), self.len()) }
    }

    /// Read one register. Reload it after any operation that can collect.
    #[inline(always)]
    pub(crate) fn get(&self, index: usize) -> Option<Value> {
        self.cells().get(index).map(Cell::get)
    }

    /// Store one checked register without lending a mutable value reference.
    #[inline(always)]
    pub(crate) fn set(&mut self, index: usize, value: Value) -> Option<()> {
        self.cells().get(index)?.set(value);
        Some(())
    }

    pub(crate) fn values(&self) -> impl ExactSizeIterator<Item = Value> + '_ {
        self.cells().iter().map(Cell::get)
    }

    #[cfg(test)]
    pub(crate) fn copy_from_slice(&mut self, values: &[Value]) {
        assert_eq!(self.len(), values.len());
        for (slot, &value) in self.cells().iter().zip(values) {
            slot.set(value);
        }
    }
}

const _: [(); 16] = [(); std::mem::size_of::<RegisterWindow>()];
const _: [(); 8] = [(); std::mem::align_of::<RegisterWindow>()];
const _: [(); 0] = [(); std::mem::offset_of!(RegisterWindow, base)];
const _: [(); 8] = [(); std::mem::offset_of!(RegisterWindow, len)];
const _: [(); 12] = [(); std::mem::offset_of!(RegisterWindow, reserved)];
