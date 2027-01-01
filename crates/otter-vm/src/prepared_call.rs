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
//! restored or explicitly initialized entry state. A detached cold record stays in the
//! image until a physical activation claims it. Rejected inputs simply drop. Only a new invocation
//! binds formals. Parked frames and inlined exits already
//! own their formals and entry effects, including at PC zero.
//!
//! # See also
//! - [`crate::native_abi::CallRequest`] for the machine-readable packet.
//! - [`crate::activation_stack::ActivationStack`] for request publication.
//! - [`crate::frame_state`] for suspension owners and GC visitors.

#![forbid(unsafe_code)]

use crate::{
    CodeBlock, JsObject, Value, VmError,
    cold_frame::ColdFrame,
    frame_state::FrameEdges,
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
    pub(crate) cold: Option<ColdFrame>,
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
        Self::new(
            VmFrameHeader::interpreter(function.id, function.register_count),
            self_value,
            this_value,
            return_register,
            ResumeInput::Call {
                parameters: function.param_count,
            },
        )
    }

    fn new(
        header: VmFrameHeader,
        self_value: Value,
        this_value: Value,
        return_register: Option<u16>,
        resume: ResumeInput,
    ) -> Self {
        Self {
            header,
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
            resume,
        }
    }

    /// Capture while both native windows are published. Completion is a
    /// property of the popped extent, never of the resumed activation.
    pub(crate) fn suspend(frame: &crate::Frame, cold: Option<ColdFrame>) -> Box<Self> {
        debug_assert!(frame.cold.is_none());
        let mut header = frame.header;
        header.flags = header.flags.without(NativeFrameFlags::COMPLETED);
        let view = crate::ActiveFrameRef::from_frame(frame);
        Box::new(Self {
            header,
            self_value: frame.self_value(),
            this_value: frame.this_value(),
            new_target_value: frame.new_target(),
            arguments_object: frame.arguments_object().unwrap_or_else(JsObject::null),
            construct_layout: frame.construct_layout.get(),
            derived_this_context: frame.derived_this_context.get(),
            construct_receiver: frame.construct_receiver.get(),
            return_register: frame.return_register(),
            cold,
            arguments: view
                .actuals_after(0)
                .iter()
                .map(std::cell::Cell::get)
                .collect(),
            initial_registers: frame.registers.values().collect(),
            resume: ResumeInput::Restored,
        })
    }

    /// Rehydrate an authorized snapshot after the receiving VM has checked
    /// its source, instruction layout and slot count.
    pub(crate) fn checkpoint(
        header: VmFrameHeader,
        callee: Value,
        receiver: Value,
        registers: SmallVec<[Value; 8]>,
        arguments: SmallVec<[Value; 8]>,
    ) -> Box<Self> {
        Box::new(Self {
            initial_registers: registers,
            arguments,
            ..Self::new(header, callee, receiver, None, ResumeInput::Restored)
        })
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
        let mut header = VmFrameHeader::interpreter(function.id, function.register_count);
        header.pc = pc;
        let mut call = Self::new(
            header,
            bindings.callee,
            bindings.receiver,
            Some(destination),
            ResumeInput::Restored,
        );
        call.new_target_value = bindings.new_target;
        call.initial_registers = registers;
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
            // The interpreter claims cold state only after successful entry.
            cold: None,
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
        // Only a restored image accepts resume values. Missing registers
        // indicate corrupt suspension data, never an instruction to grow it.
        *self
            .initial_registers
            .get_mut(usize::from(register))
            .ok_or(VmError::InvalidOperand)? = value;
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
}

impl GcStore for PreparedCall {
    fn visit_gc_edges(&self, visit: &mut (impl FnMut(GcEdge) + ?Sized)) {
        if let ResumeInput::Throw(value) = &self.resume {
            value.visit_gc_edges(visit);
        }
        if let Some(cold) = &self.cold {
            cold.visit_gc_edges(visit);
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
}

impl PreparedCall {
    pub(crate) fn relocate(&mut self, relocator: &mut RootRelocator<'_>) {
        self.trace_slots(&mut otter_gc::RootTrace::Relocate(relocator.reborrow()));
    }

    pub(crate) fn trace_slots(&mut self, visitor: &mut (impl FrameEdges + ?Sized)) {
        if let ResumeInput::Throw(value) = &mut self.resume {
            visitor.value(value);
        }
        if let Some(cold) = &mut self.cold {
            cold.trace_cold_slots(visitor);
        }
        for value in self.initial_registers.iter_mut().chain(&mut self.arguments) {
            visitor.value(value);
        }
        visitor.value(&mut self.self_value);
        visitor.value(&mut self.this_value);
        visitor.value(&mut self.new_target_value);
        visitor.value(&mut self.construct_receiver);
        visitor.handle(&mut self.derived_this_context);
        visitor.handle(&mut self.construct_layout);
        visitor.handle(&mut self.arguments_object);
    }

    pub(crate) fn visit_function_ids(&self, visitor: &mut dyn FnMut(u32)) {
        visitor(self.header.function_id);
        if let Some(cold) = &self.cold {
            cold.visit_function_ids(visitor);
        }
        if let ResumeInput::Throw(value) = &self.resume {
            crate::code_liveness::visit_value(value, visitor);
        }
        for value in self.initial_registers.iter().chain(&self.arguments).chain([
            &self.self_value,
            &self.this_value,
            &self.new_target_value,
            &self.construct_receiver,
        ]) {
            crate::code_liveness::visit_value(value, visitor);
        }
        // Constructor layout describes allocation, not a live source function.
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
