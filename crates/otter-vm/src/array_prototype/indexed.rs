//! Live indexed access and search for Array and TypedArray methods.
//!
//! # Contents
//! - [Family] selects ordinary properties or integer-indexed elements.
//! - [Family::search] implements indexOf, lastIndexOf and includes.
//!
//! # Invariants
//! Capture length before coercing fromIndex. The unvisited range shrinks
//! after each dense comparison. A hole leaves that index for observable
//! lookup and ends the storage borrow before any prototype or proxy work.
//! Only includes uses SameValueZero and observes a missing index as undefined.
//!
//! # See also
//! [super::callbacks] shares the length and element operations.

#![forbid(unsafe_code)]
use super::{ArrayMethodTag as Tag, length_of_array_like};
use crate::{
    ActivationStack, ExecutionContext, Interpreter, Local, NativeCtx, NativeError, Value,
    ValueWindow, VmError, VmPropertyKey, abstract_ops, array,
    native_abi::CommittedValueError::{self, Fatal, JavaScript},
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Family {
    Ordinary,
    Typed,
}

impl Family {
    pub(super) fn length(
        self,
        vm: &mut Interpreter,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        receiver: Value,
    ) -> Result<usize, CommittedValueError> {
        match self {
            Self::Ordinary => length_of_array_like(vm, stack, context, &receiver),
            Self::Typed => {
                let view = receiver
                    .as_typed_array(&vm.gc_heap)
                    .ok_or(JavaScript(VmError::TypeMismatch))?;
                if view.is_out_of_bounds(&vm.gc_heap) {
                    return Err(JavaScript(
                        vm.err_type("TypedArray is detached or out of bounds".into()),
                    ));
                }
                Ok(view.length(&vm.gc_heap))
            }
        }
    }

    /// None denotes a skipped property. A present undefined still visits
    /// the callback and can match the search value.
    pub(super) fn element(
        self,
        vm: &mut Interpreter,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        source: Local<'_>,
        index: usize,
        visit_absent: bool,
    ) -> Result<Option<Value>, CommittedValueError> {
        let receiver = vm.escape_scoped(source);
        if self == Self::Typed {
            let view = receiver
                .as_typed_array(&vm.gc_heap)
                .ok_or(Fatal(VmError::InvalidOperand))?;
            let Some(bits) = view.element_bits(&vm.gc_heap, index) else {
                return Ok(visit_absent.then_some(Value::UNDEFINED));
            };
            return view
                .kind()
                .decode_bits(&mut vm.gc_heap, bits)
                .map(Some)
                .map_err(crate::oom_to_vm)
                .map_err(JavaScript);
        }
        if let Some(arr) = receiver.as_array()
            && let Some(value) = array::own_data_element_without_accessors(arr, &vm.gc_heap, index)
        {
            return Ok(Some(value));
        }
        let name = index.to_string();
        let key = VmPropertyKey::String(&name);
        if !visit_absent
            && !vm.ordinary_has_property_value(stack, Some(context), receiver, &key, 0)?
        {
            return Ok(None);
        }
        // A Proxy has trap can run guest code and move the original receiver.
        vm.get_scoped(stack, Some(context), source, &key).map(Some)
    }

    pub(super) fn search(
        self,
        vm: &mut Interpreter,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        receiver: Value,
        tag: Tag,
        args: ValueWindow<'_>,
    ) -> Result<Value, CommittedValueError> {
        let includes = tag == Tag::Includes;
        let reverse = tag == Tag::LastIndexOf;
        let absent = if includes {
            Value::boolean(false)
        } else {
            Value::number_i32(-1)
        };
        let found = |index: usize| {
            if includes {
                Value::boolean(true)
            } else {
                Value::number_f64(index as f64)
            }
        };
        vm.with_handle_scope(|vm, scope| {
            let source = vm.scoped_value(scope, receiver);
            let needle = vm.scoped_value(scope, args.argument(0));
            let len = self.length(vm, stack, context, receiver)?;
            if len == 0 {
                return Ok(absent);
            }
            let from = match args.get(1) {
                None if reverse => len as i64 - 1,
                value => vm.integer_or_infinity_for_arg(stack, context, value.as_ref())? as i64,
            };
            let start = if from < 0 { len as i64 + from } else { from };
            let mut range = if reverse {
                0..(start.min(len as i64 - 1) + 1).max(0) as usize
            } else {
                start.max(0) as usize..len
            };
            if range.is_empty() {
                return Ok(absent);
            }
            let matches = if includes {
                abstract_ops::same_value_zero
            } else {
                abstract_ops::is_strictly_equal
            };
            // No getters run under a slab borrow. Read either direction
            // directly and leave the unexamined suffix for the property walk.
            if let Some(arr) = vm.escape_scoped(source).as_array() {
                let heap = &vm.gc_heap;
                let search = vm.escape_scoped(needle);
                let hit = array::ArrayBody::with_indexed_read(arr, heap, None, |slab, _| {
                    while !range.is_empty() {
                        let index = if reverse { range.end - 1 } else { range.start };
                        let value = slab.get(index).filter(|v| !v.is_hole())?;
                        if matches(&value, &search, heap) {
                            return Some(index);
                        }
                        if reverse {
                            range.end -= 1;
                        } else {
                            range.start += 1;
                        }
                    }
                    None
                });
                if let Some(Some(index)) = hit {
                    return Ok(found(index));
                }
            }
            while let Some(index) = if reverse {
                range.next_back()
            } else {
                range.next()
            } {
                if let Some(value) = self.element(vm, stack, context, source, index, includes)?
                    && matches(&value, &vm.escape_scoped(needle), &vm.gc_heap)
                {
                    return Ok(found(index));
                }
            }
            Ok(absent)
        })
    }
}

fn typed_search(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
    tag: Tag,
) -> Result<Value, NativeError> {
    let receiver = ctx.this_value().get();
    let context = ctx
        .execution_context()
        .ok_or_else(|| NativeError::TypeError {
            name: tag.name(),
            reason: "missing execution context".into(),
        })?;
    ctx.with_turn_parts(|vm, stack| {
        Family::Typed
            .search(vm, stack, context, receiver, tag, args)
            .map_err(|err| err.into_native(vm, tag.name()))
    })
}

pub(crate) fn ta_index_of(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    typed_search(ctx, args, Tag::IndexOf)
}
pub(crate) fn ta_last_index_of(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    typed_search(ctx, args, Tag::LastIndexOf)
}
pub(crate) fn ta_includes(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    typed_search(ctx, args, Tag::Includes)
}
