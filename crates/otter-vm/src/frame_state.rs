//! Call-frame and pending-dispatch state for the VM interpreter.
//!
//! This module owns the data carried between dispatch-loop ticks: register
//! windows and resumable dispatch state. Async/generator ownership and
//! protocol ladders live in the lazily attached cold record.
//!
//! # Contents
//! - Active register windows and suspension owners.
//! - One continuation for iterator and primitive calls.
//! - Frame GC slot tracing.
//!
//! # Invariants
//! - Frame construction sizes registers from verified CodeBlock metadata.
//! - Frame PCs are dense CodeBlock instruction indexes.
//! - Every active frame owns one attached [`RegisterWindow`].
//! - Parked states own copied register snapshots and no active frame pointers.
//!   Completion belongs to the popped physical record, never the saved state.
//! - The detached image and its cold state live in [`crate::PreparedCall`].
//! - Every frame is constructed with its exact SELF: the closure (or bare
//!   function value) being executed. There is no default; context-reading
//!   bytecode (`LoadClosureContext`, `LoadSelf`) reads it directly.
//! - Frames hold no binding storage: captured and eval-visible bindings live
//!   in contexts. A nullable own DerivedThis identity root proves terminal
//!   ownership without copying or caching a binding value.
//!
//! # Frame execution layout
//!
//! The optimizing tier bakes constant displacements against a frame's register
//! window and references the frame header by field. VM and JIT consume the same
//! current layout; there is no compatibility/versioned frame representation.
//!
//! - **Register window.** A frame's registers are a contiguous run of [`Value`]
//!   slots. Register `r` lives at `window_base + r * size_of::<Value>()`; the
//!   stride is 8 bytes ([`REGISTER_SLOT_BYTES`]). The base and capacity
//!   come from the frame's attached [`RegisterWindow`].
//! - **Calling convention.** Argument `i` (declaration order) is delivered in
//!   window register `i` for `i < arity`; the caller writes the arguments into
//!   the callee window starting at register 0 before transferring control. The
//!   prologue binds each into its local storage. Locals and scratch temporaries
//!   occupy registers above the arguments.
//! - **SELF / `this` are frame fields, not window registers.** They live in
//!   [`Frame::self_value`] / [`Frame::this_value`] and are materialized into a
//!   register on demand by the load opcodes, so a callee never reserves a
//!   window slot for them. `new.target` is stored in the same activation record.
//! - **Header.** [`Frame::function_id`] + [`Frame::pc`] identify the resume
//!   point; [`Frame::return_register`] names the caller register that receives
//!   the completion value (`None` for `<main>`).
//!
//! # See also
//! - [crate::active_frame]
//! - [crate::executable]

#![forbid(unsafe_code)]

use otter_bytecode::Function;

use crate::{
    JsPromiseHandle, RegisterWindow, Value, VmError,
    native_abi::{Frame, VmFrameHeader},
};

/// Byte stride between adjacent registers in a frame window. Register `r` sits
/// at `window_base + r * REGISTER_SLOT_BYTES`. Frozen: the optimizing tier
/// bakes this stride into every windowed register access and the deopt record
/// reconstructs interpreter registers at this stride.
pub(crate) const REGISTER_SLOT_BYTES: usize = std::mem::size_of::<Value>();
const _: () = assert!(REGISTER_SLOT_BYTES == 8);

/// One enumeration for pending allocation, relocation and remembered writes.
/// The visitor cannot retain a reference to a field beyond the call.
pub(crate) trait FrameEdges {
    fn value(&mut self, value: &mut Value);
    fn handle<T>(&mut self, handle: &mut otter_gc::Gc<T>);
}

impl FrameEdges for otter_gc::BodyTracer<'_> {
    fn value(&mut self, value: &mut Value) {
        value.trace_body(self);
    }

    fn handle<T>(&mut self, handle: &mut otter_gc::Gc<T>) {
        self.handle(handle);
    }
}

impl FrameEdges for otter_gc::RootTrace<'_> {
    fn value(&mut self, value: &mut Value) {
        use otter_gc::GcStore;
        match self {
            Self::Mark(mark) => value.visit_gc_edges(*mark),
            Self::Relocate(pass) => value.relocate_root(pass),
        }
    }

    fn handle<T>(&mut self, handle: &mut otter_gc::Gc<T>) {
        match self {
            Self::Mark(mark) => {
                if let Some(edge) = otter_gc::GcEdge::from_gc(*handle) {
                    mark(edge);
                }
            }
            Self::Relocate(pass) => handle.relocate_root(pass),
        }
    }
}

impl std::ops::Deref for Frame {
    type Target = VmFrameHeader;

    fn deref(&self) -> &Self::Target {
        &self.header
    }
}

impl std::ops::DerefMut for Frame {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.header
    }
}

/// One parked instruction per activation. The frame retains its source PC,
/// and the child packet owns the first destination. Only a step has two outputs.
#[derive(Debug, Clone)]
pub(crate) enum PendingProtocol {
    GetIterator {
        primordial: bool,
    },
    IteratorNext {
        iterator: Value,
        done_dst: u16,
    },
    ToPrimitive {
        obj: Value,
        next: crate::conversion::PrimitiveStep,
    },
}

/// A regular async body settles its invocation promise. Both synchronous
/// and asynchronous generators instead belong to the generator object.
#[derive(Debug, Clone, Copy)]
pub(crate) enum SuspensionOwner {
    Async(JsPromiseHandle),
    Generator(crate::generator::JsGenerator),
}

impl Frame {
    /// Advance the canonical instruction-index program counter by one.
    /// Surfaces [`VmError::InvalidOperand`] on overflow.
    #[inline]
    pub(crate) fn advance_pc(&mut self) -> Result<(), VmError> {
        self.pc = self.pc.checked_add(1).ok_or(VmError::InvalidOperand)?;
        Ok(())
    }

    /// Frame for a bytecode [`Function`] record with an explicit SELF and
    /// receiver. Hosts and tests that hold only the compiler DTO use this;
    /// dispatch builds frames from verified [`CodeBlock`]s through
    /// [`Self::for_code_block`].
    #[must_use]
    pub fn for_function(
        function: &Function,
        return_register: Option<u16>,
        self_value: Value,
        this_value: Value,
        window: RegisterWindow,
    ) -> Self {
        let total = function
            .param_count
            .saturating_add(function.locals)
            .saturating_add(function.scratch) as usize;
        debug_assert_eq!(window.len(), total);
        let mut frame = Self::new(
            VmFrameHeader::interpreter(function.id, total as u16),
            window.as_mut_ptr() as u64,
            self_value,
            this_value,
        );
        frame.registers = window;
        frame.set_return_register(return_register);
        frame
    }
}
