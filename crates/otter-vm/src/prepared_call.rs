//! Owned input to a native-stack JavaScript activation.
//!
//! # Contents
//! - [`PreparedCall`] owns an entry image and its actuals.
//! - The activation stack owns continuation order and visits each frame.
//! - [`EntryBindings`] holds the live bindings of a restored call.
//! - One packet constructor for fresh and restored interpreter entries.
//! - Tracing while a request is queued but has not entered its native frame.
//!
//! # Invariants
//! Fresh and restored packets own their arguments. Only ordinary staged
//! requests can borrow registers from a suspended caller.
//! Its buffers stay rooted until the trampoline has copied them. Ordinary
//! calls seed formals directly from actuals; register seeds are reserved for
//! restored or explicitly initialized entry state. Cold identity is transferred
//! exactly once to the frame created by the trampoline. Only a new invocation
//! binds formals. Parked frames and inlined exits already
//! own their formals and entry effects, including at PC zero.
//!
//! # See also
//! - [`crate::native_abi::CallRequest`] for the machine-readable packet.
//! - [`crate::activation_stack::ActivationStack`] for request publication.
//! - [`crate::frame_state::ParkedFrameState`] for suspended ownership.

#![forbid(unsafe_code)]

use crate::{
    CodeBlock, JsObject, Value, VmError,
    cold_frame::ColdFrameIdx,
    native_abi::{CallRequest, NativeFrameFlags, VmFrameHeader},
};
use otter_gc::{GcEdge, GcStore, RootRelocator};
use smallvec::SmallVec;

/// Ordinary calls may carry a lexical new.target without constructing.
/// The caller owns these unrooted values until it returns or publishes them.
#[derive(Clone, Copy)]
pub(crate) struct EntryBindings {
    pub(crate) callee: Value,
    pub(crate) receiver: Value,
    pub(crate) new_target: Value,
}

/// Determines both how assembly seeds formals and how the interpreter
/// handles entry. A saved register image never rebinds incoming arguments.
#[derive(Debug)]
pub(crate) enum ResumeInput {
    Call { parameters: u16 },
    Restored,
    Throw(Value),
}

#[derive(Debug)]
pub(crate) struct PreparedCall {
    pub(crate) header: VmFrameHeader,
    pub(crate) self_value: Value,
    pub(crate) this_value: Value,
    pub(crate) new_target_value: Value,
    pub(crate) arguments_object: JsObject,
    pub(crate) construct_layout: crate::constructor_layout::ConstructorLayout,
    pub(crate) derived_this_context: crate::context::ContextHandle,
    pub(crate) construct_receiver: Value,
    pub(crate) return_register: Option<u16>,
    pub(crate) cold: Option<ColdFrameIdx>,
    pub(crate) arguments: SmallVec<[Value; 8]>,
    pub(crate) initial_registers: SmallVec<[Value; 8]>,
    pub(crate) resume: ResumeInput,
}

impl PreparedCall {
    pub(crate) fn for_code_block(
        function: &CodeBlock,
        return_register: Option<u16>,
        self_value: Value,
        this_value: Value,
    ) -> Self {
        Self {
            header: VmFrameHeader::interpreter(function.id, function.register_count),
            self_value,
            this_value,
            new_target_value: Value::UNDEFINED,
            arguments_object: JsObject::null(),
            construct_layout: crate::constructor_layout::ConstructorLayout::null(),
            derived_this_context: crate::context::ContextHandle::null(),
            construct_receiver: Value::UNDEFINED,
            return_register,
            cold: None,
            arguments: SmallVec::new(),
            initial_registers: SmallVec::new(),
            resume: ResumeInput::Call {
                parameters: function.param_count,
            },
        }
    }

    /// Build a continuation at the instruction that owns the next effect.
    /// Waiting parents advance only upon receiving a successful child return.
    pub(crate) fn continuation(
        function: &CodeBlock,
        destination: u16,
        bindings: EntryBindings,
        pc: u32,
        registers: SmallVec<[Value; 8]>,
    ) -> Self {
        debug_assert_eq!(registers.len(), usize::from(function.register_count));
        let mut call = Self::for_code_block(
            function,
            Some(destination),
            bindings.callee,
            bindings.receiver,
        );
        call.set_new_target(bindings.new_target);
        call.pc = pc;
        call.initial_registers = registers;
        call.resume = ResumeInput::Restored;
        call
    }

    pub(crate) fn packet(&self) -> CallRequest {
        CallRequest {
            entry: crate::activation_stack::interpreter_entry as *const () as u64,
            header: self.header,
            code_object_id: 0,
            arguments: self.arguments.as_ptr(),
            argument_count: self.arguments.len() as u32,
            parameter_count: match self.resume {
                ResumeInput::Call { parameters } => u32::from(parameters),
                _ => 0,
            },
            callee: self.self_value,
            receiver: self.this_value,
            new_target: self.new_target_value,
            initial_registers: self.initial_registers.as_ptr(),
            initial_register_count: self.initial_registers.len() as u32,
            return_destination: self.return_register.map_or(u32::MAX, u32::from),
            cold: self.cold,
            arguments_object: self.arguments_object,
            construct_layout: self.construct_layout,
            derived_this_context: self.derived_this_context,
            construct_receiver: self.construct_receiver,
            // Parked ownership cannot retain an ancestor's native address.
            super_origin: 0,
            caller: 0,
            caller_return_pc: 0,
        }
    }

    pub(crate) fn seed_register(&mut self, register: u16, value: Value) -> Result<(), VmError> {
        if register >= self.header.register_count {
            return Err(VmError::InvalidOperand);
        }
        let index = usize::from(register);
        if self.initial_registers.len() <= index {
            self.initial_registers.resize(index + 1, Value::UNDEFINED);
        }
        self.initial_registers[index] = value;
        Ok(())
    }

    pub(crate) fn set_new_target(&mut self, value: Value) {
        self.new_target_value = value;
    }
    pub(crate) fn set_construct(&mut self) {
        self.header.flags =
            NativeFrameFlags::from_bits(self.header.flags.bits() | NativeFrameFlags::CONSTRUCT);
    }
    pub(crate) fn set_derived_constructor(&mut self) {
        self.header.flags = NativeFrameFlags::from_bits(
            self.header.flags.bits()
                | NativeFrameFlags::CONSTRUCT
                | NativeFrameFlags::DERIVED_CONSTRUCTOR,
        );
    }

    pub(crate) fn mark(&self, visit: &mut dyn FnMut(GcEdge)) {
        if let ResumeInput::Throw(value) = &self.resume {
            value.visit_gc_edges(visit);
        }
        self.self_value.visit_gc_edges(visit);
        self.this_value.visit_gc_edges(visit);
        self.new_target_value.visit_gc_edges(visit);
        self.construct_receiver.visit_gc_edges(visit);
        self.derived_this_context.visit_gc_edges(visit);
        self.construct_layout.visit_gc_edges(visit);
        self.arguments_object.visit_gc_edges(visit);
        for value in self.arguments.iter().chain(&self.initial_registers) {
            value.visit_gc_edges(visit);
        }
    }

    pub(crate) fn relocate(&mut self, relocator: &mut RootRelocator<'_>) {
        if let ResumeInput::Throw(value) = &mut self.resume {
            value.relocate_root(relocator);
        }
        self.self_value.relocate_root(relocator);
        self.this_value.relocate_root(relocator);
        self.new_target_value.relocate_root(relocator);
        self.construct_receiver.relocate_root(relocator);
        self.derived_this_context.relocate_root(relocator);
        self.construct_layout.relocate_root(relocator);
        self.arguments_object.relocate_root(relocator);
        for value in self.arguments.iter_mut().chain(&mut self.initial_registers) {
            value.relocate_root(relocator);
        }
    }
}

impl std::ops::Deref for PreparedCall {
    type Target = VmFrameHeader;
    fn deref(&self) -> &Self::Target {
        &self.header
    }
}
impl std::ops::DerefMut for PreparedCall {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.header
    }
}
