//! One source of closure layout for literal evaluation and native emission.
//!
//! # Contents
//! - [ClosureTemplate] resolves the linked identity, lookup kind and receiver.
//! - [LexicalInputs] holds the instruction's explicit environment and bindings.
//! - [ClosureInit] materializes a pending body and the matching traced suffix.
//!
//! # Invariants
//! A template contains only scalar metadata. No heap reference from the
//! creating activation enters a compile snapshot. An arrow always binds its
//! receiver even when undefined. Only a defined lexical new.target extends
//! a literal's trailing words. An async or generator literal has a separate
//! prototype and never advertises ordinary lookup.
//!
//! # See also
//! - [super::ClosureCallHeader] owns the machine layout.
//! - [crate::jit::JitClosureAllocationPlan] carries the context-cell guard.

#![forbid(unsafe_code)]

use super::{
    CLOSURE_CALL_FLAG_BOUND_NEW_TARGET, CLOSURE_CALL_FLAG_BOUND_THIS,
    CLOSURE_FLAGS_ORDINARY_LOOKUP, ClosureCallHeader, ClosureInit, ClosureRareHandle,
    JsClosureBody,
};
use crate::{ExecutionContext, Value, VmError};
use std::cell::Cell;

pub(crate) struct LexicalInputs {
    pub(crate) environment: Value,
    pub(crate) receiver: Value,
    pub(crate) new_target: Value,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ClosureTemplate {
    function_id: u32,
    flags: u32,
}

impl ClosureTemplate {
    fn new(function_id: u32, ordinary: bool, binds_this: bool) -> Self {
        let mut flags = 0;
        if ordinary {
            flags |= CLOSURE_FLAGS_ORDINARY_LOOKUP;
        }
        if binds_this {
            flags |= CLOSURE_CALL_FLAG_BOUND_THIS;
        }
        Self { function_id, flags }
    }

    /// Function constants and the function table share one linked chunk.
    /// A lazy record already declares its kind before its body is prepared.
    pub(crate) fn resolve(source: &ExecutionContext, index: u32, captures: bool) -> Option<Self> {
        let function_id = source.function_id_constant(index)?;
        let function = source.function(function_id)?;
        let ordinary = !(function.is_generator || function.is_async || function.is_async_generator);
        Some(Self::new(
            function_id,
            ordinary,
            captures && function.is_arrow,
        ))
    }

    pub(crate) fn ordinary_for_test(function_id: u32, arrow: bool) -> Self {
        Self::new(function_id, true, arrow)
    }

    pub(crate) fn ordinary(self) -> bool {
        self.flags & CLOSURE_FLAGS_ORDINARY_LOOKUP != 0
    }
    pub(crate) fn binds_this(self) -> bool {
        self.flags & CLOSURE_CALL_FLAG_BOUND_THIS != 0
    }
    pub(crate) fn function_id(self) -> u32 {
        self.function_id
    }
    pub(crate) fn call_word(self) -> u64 {
        u64::from(self.function_id) | (u64::from(self.flags) << 32)
    }

    fn initialize(
        self,
        environment: Value,
        receiver: Value,
        new_target: Option<Value>,
    ) -> ClosureInit {
        debug_assert!(environment.is_undefined() || environment.as_context().is_some());
        let mut flags = self.flags;
        if new_target.is_some() {
            flags |= CLOSURE_CALL_FLAG_BOUND_NEW_TARGET;
        }
        ClosureInit {
            body: JsClosureBody {
                map: otter_gc::cell_map::TypeMap::NEW,
                rare: ClosureRareHandle::null(),
                call_header: ClosureCallHeader {
                    function_id: self.function_id,
                    flags,
                    context: environment,
                },
            },
            bound: [
                Cell::new(receiver),
                Cell::new(new_target.unwrap_or(Value::UNDEFINED)),
            ],
        }
    }

    #[cfg(test)]
    pub(crate) fn plain_for_test(function_id: u32) -> ClosureInit {
        Self::ordinary_for_test(function_id, false).initialize(
            Value::UNDEFINED,
            Value::UNDEFINED,
            None,
        )
    }
}

impl ClosureInit {
    pub(crate) fn literal(
        source: &ExecutionContext,
        index: u32,
        captures: Option<LexicalInputs>,
    ) -> Result<Self, VmError> {
        let template = ClosureTemplate::resolve(source, index, captures.is_some())
            .ok_or(VmError::InvalidOperand)?;
        let environment = captures
            .as_ref()
            .map_or(Value::UNDEFINED, |inputs| inputs.environment);
        crate::context_ops::context_operand(environment)?;
        let (receiver, target) = match captures {
            Some(inputs) if template.binds_this() => (
                inputs.receiver,
                (!inputs.new_target.is_undefined()).then_some(inputs.new_target),
            ),
            _ => (Value::UNDEFINED, None),
        };
        Ok(template.initialize(environment, receiver, target))
    }

    /// A host-provided closure has no verified lookup kind. The caller can
    /// request either bound slot independently, including a placeholder.
    pub(super) fn new(
        function_id: u32,
        context: Value,
        bound_this: Option<Value>,
        bound_new_target: Option<Value>,
    ) -> Self {
        ClosureTemplate::new(function_id, false, bound_this.is_some()).initialize(
            context,
            bound_this.unwrap_or(Value::UNDEFINED),
            bound_new_target,
        )
    }
}
