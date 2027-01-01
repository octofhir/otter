//! Live argument windows for indexed reads and committed apply forwarding.
//!
//! # Contents
//! - CreateListFromArrayLike for dense arrays, arguments and observable sources.
//! - Elided-arguments eligibility/count observation without allocation or JS.
//! - Live mapped-parameter reads from published register and context slots.
//! - A single ordered merge of incoming values and mapped parameters.
//! - Immutable binding reads for native SSA operand and liveness construction.
//! - Frozen wordcode owns the aliases for all consumers.
//! - Ordered scalar mappings keep duplicate and extra actuals distinct.
//!
//! # Invariants
//! - The list consumer runs once, after the last observable read. Handles keep
//!   earlier values current through length coercion and indexed getters.
//! - A materialized arguments object is never treated as an incoming window:
//!   its getters, length and mutations require canonical observable collection.
//! - Forwarding reads each supplied argument from exactly one source.
//!   Duplicate names leave gaps and extra actuals keep their incoming values.
//! - Native callee entries own window construction and missing-formal values;
//!   forwarding copies no formal register window.
//!
//! # See also
//! - [`crate::arguments_object`] owns materialized identities.
//! - [`crate::runtime_activation`] — compiled-frame access boundary.

use crate::{
    ActivationStack, ActiveFrameRef, CodeBlock, CommittedValueError, ExecutionContext, Interpreter,
    Value, VmError, runtime_cx::NativeContext, to_length,
};
use otter_bytecode::{ArgumentBindingStorage, ArgumentsObjectKind};
use smallvec::SmallVec;

impl CodeBlock {
    /// Immutable mapped bindings consumed by elided argument forwarding.
    ///
    /// The argument index is not a register index: duplicate formals and captured
    /// parameters retain the compiler's exact storage mapping. Unmapped bodies
    /// consume only their original actual window and expose no binding reads.
    pub fn forwarded_argument_bindings(
        &self,
    ) -> impl Iterator<Item = (u16, ArgumentBindingStorage)> + '_ {
        let bindings = if self.arguments_object_kind == ArgumentsObjectKind::Mapped {
            self.code.wordcode().mapped_argument_bindings()
        } else {
            &[]
        };
        bindings
            .iter()
            .map(|binding| (binding.argument_index, binding.storage))
    }

    /// Resolve a verified scalar index. Dense maps take one indexed read.
    /// Duplicate names leave gaps, so a sparse map searches by argument
    /// index instead of treating it as a formal register number.
    #[must_use]
    #[inline]
    pub fn scalar_argument_binding(&self, index: usize) -> Option<ArgumentBindingStorage> {
        let bindings = self.code.wordcode().mapped_argument_bindings();
        let index = u16::try_from(index).ok()?;
        let entry = bindings
            .get(usize::from(index))
            .filter(|entry| entry.argument_index == index)
            .or_else(|| {
                let pos = bindings
                    .binary_search_by_key(&index, |b| b.argument_index)
                    .ok()?;
                bindings.get(pos)
            })?;
        Some(entry.storage)
    }

    /// Prove a direct mapped slot read against the scope that allocated
    /// this context. The source map alone does not establish its capacity.
    #[must_use]
    pub fn context_contains_slot(&self, scope: u32, slot: u16) -> bool {
        self.scopes
            .get(scope as usize)
            .is_some_and(|s| usize::from(slot) < s.descriptor().slots.len())
    }

    /// Frame register holding the context of the context-held mapped formals,
    /// when a forwarded argument list reads any. Every such formal names the
    /// same parameter-scope context register.
    ///
    /// A committed forward packet carries this context as its trailing word:
    /// `[method, callee, receiver, register bindings…, formals context]`.
    #[must_use]
    pub fn forwarded_formals_context(&self) -> Option<u16> {
        self.forwarded_argument_bindings()
            .find_map(|(_, storage)| match storage {
                ArgumentBindingStorage::Context { reg, .. } => Some(reg),
                ArgumentBindingStorage::Register { .. } => None,
            })
    }
}

impl Interpreter {
    #[inline]
    pub(crate) fn live_argument_binding(
        &self,
        storage: ArgumentBindingStorage,
        read: impl FnOnce(u16) -> Result<Value, VmError>,
    ) -> Result<Value, VmError> {
        Ok(match storage {
            ArgumentBindingStorage::Register { reg } => read(reg)?,
            ArgumentBindingStorage::Context { reg, slot } => {
                let context = read(reg)?.as_context().ok_or(VmError::InvalidOperand)?;
                crate::context::read_slot(&self.gc_heap, context, slot)
                    .ok_or(VmError::InvalidOperand)?
            }
        })
    }

    /// Merge the verified sparse map into the outgoing packet. No stale
    /// incoming value is copied for a parameter with a live binding.
    pub(crate) fn forward_actuals(
        function: &CodeBlock,
        frame: &ActiveFrameRef<'_>,
        out: &mut SmallVec<[Value; 8]>,
        mut read: impl FnMut(ArgumentBindingStorage) -> Result<Value, CommittedValueError>,
    ) -> Result<(), CommittedValueError> {
        use CommittedValueError::Fatal;
        let count = frame.incoming_argument_count();
        out.reserve(count);
        let mut next = 0;
        for (index, storage) in function.forwarded_argument_bindings() {
            let index = usize::from(index);
            if index >= count {
                break;
            }
            if next < index {
                frame.append_actuals(next..index, out).map_err(Fatal)?;
            }
            out.push(read(storage)?);
            next = index + 1;
        }
        frame.append_actuals(next..count, out).map_err(Fatal)
    }

    pub(crate) fn create_list_from_array_like(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        value: Value,
    ) -> Result<SmallVec<[Value; 8]>, CommittedValueError> {
        self.with_array_like(
            stack,
            NativeContext::Exact(Some(context)),
            value,
            |_, values| values.collect(),
        )
    }

    /// CreateListFromArrayLike. The consumer copies the finished list into
    /// its final destination without calling JS. Direct storage needs no
    /// caller context. Observable reads keep handles until the last getter.
    pub(crate) fn with_array_like<R>(
        &mut self,
        stack: &mut ActivationStack,
        caller: NativeContext<'_>,
        value: Value,
        consume: impl Fn(&mut ActivationStack, &mut dyn Iterator<Item = Value>) -> R,
    ) -> Result<R, CommittedValueError> {
        let direct = |values: &mut dyn Iterator<Item = Value>| consume(stack, values);
        if let Some(result) = match value.as_array() {
            Some(array) => crate::array::with_plain_dense_values(array, &self.gc_heap, direct),
            None => self.with_arguments_range(value, |len| 0..len, direct),
        } {
            return Ok(result);
        }
        let context = caller
            .get(self)
            .ok_or(CommittedValueError::Fatal(VmError::InvalidOperand))?;
        // CreateListFromArrayLike accepts all JS object kinds, including
        // callable objects and proxies. Only Function.apply admits nullish
        // lists, which are handled before reaching this boundary.
        if !value.is_object_type() {
            return Err(CommittedValueError::JavaScript(
                self.err_type("argumentsList must be an object".into()),
            ));
        }
        self.with_handle_scope(|interp, scope| {
            let source = interp.scoped_value(scope, value);
            let length = interp.get_property(stack, context, value, "length")?;
            // ToLength and every indexed getter may allocate or reenter.
            // Retain both the array-like source and all earlier result values
            // in the arena until the complete argument list is ready.
            let length_num = interp.coerce_to_number(stack, context, &length)?;
            let len = to_length(&Value::number(length_num), &interp.gc_heap)
                .map_err(CommittedValueError::JavaScript)?;
            let mut values = SmallVec::<[_; 8]>::new();
            for index in 0..len {
                let key = index.to_string();
                let value =
                    interp.get_property(stack, context, interp.escape_scoped(source), &key)?;
                values.push(interp.scoped_value(scope, value));
            }
            let mut values = values.into_iter().map(|value| interp.escape_scoped(value));
            Ok(consume(stack, &mut values))
        })
    }
}
