//! TypedArray species creation and the two range methods.
//!
//! # Contents
//! - Species resolution for length and buffer requests.
//! - Shared range coercion, length-tracking subarrays and ordered slice copies.
//!
//! # Invariants
//! Capture length before coercion. Reload the view after user code. Subarray
//! preserves the original byte offset. Slice revalidates the source for a
//! nonempty copy and retains exact bytes for identical element types.
//!
//! # See also
//! [crate::array_prototype::callbacks] supplies length requests for map and filter.
#![forbid(unsafe_code)]

use super::{
    clamp_relative_index, receiver, to_integer_or_infinity_arg, type_error, validate_typed_array,
};
use crate::{
    ActivationStack, ExecutionContext, Interpreter, Local, NativeCtx, NativeError, Value,
    ValueWindow, VmError,
    binary::{JsTypedArray, dispatch::ViewRequest},
    native_abi::CommittedValueError::{self, Fatal, JavaScript},
};
use smallvec::SmallVec;

impl Interpreter {
    pub(crate) fn typed_array_species_create(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        source: Local<'_>,
        length: usize,
    ) -> Result<Value, CommittedValueError> {
        let view = self
            .escape_scoped(source)
            .as_typed_array(&self.gc_heap)
            .ok_or(Fatal(VmError::InvalidOperand))?;
        self.typed_array_create_via_species(stack, context, &view, ViewRequest::Length(length))
            .map(Value::typed_array)
    }

    /// Whether TypedArraySpeciesCreate's constructor for `exemplar` is the
    /// intrinsic constructor of its kind, provable without running code:
    /// `constructor` resolves as data to that constructor (or is absent or
    /// `undefined`, which selects it as the default), and the constructor's
    /// `@@species` is still `%TypedArray%`'s original getter, which returns
    /// it. Only the default realm, whose intrinsics these are, qualifies.
    fn typed_array_species_is_intrinsic(&self, exemplar: crate::binary::JsTypedArray) -> bool {
        if self.active_realm_id != 0 {
            return false;
        }
        let heap = &self.gc_heap;
        let kind = exemplar.kind();
        let (Some(constructor), Some(species)) = (
            self.realm_intrinsics().typed_array_constructor(kind),
            self.realm_intrinsics().typed_array_species_getter(),
        ) else {
            return false;
        };
        if exemplar.expando(heap).is_some_and(|bag| {
            !matches!(
                crate::object::lookup_own(bag, heap, "constructor"),
                crate::object::PropertyLookup::Absent
            )
        }) {
            return false;
        }
        let prototype = match exemplar.custom_proto(heap) {
            Some(prototype) => prototype.as_object(),
            None => self.realm_intrinsics().get(
                crate::realm_intrinsics::Intrinsic::typed_array_prototype(kind),
            ),
        };
        let Some(prototype) = prototype else {
            return false;
        };
        match self.resolve_property_load(prototype, self.atomized_key("constructor")) {
            crate::property_cache::PropertyLoad::Absent(_) => return true,
            crate::property_cache::PropertyLoad::Data(resolved)
                if resolved.value.is_undefined() =>
            {
                return true;
            }
            crate::property_cache::PropertyLoad::Data(resolved)
                if resolved
                    .value
                    .as_native_function()
                    .is_some_and(|value| value.raw() == constructor.raw()) => {}
            _ => return false,
        }
        let own = constructor.own_properties_bag(heap);
        if !own.is_null()
            && crate::object::has_own_well_known_symbol(
                own,
                heap,
                crate::symbol::WellKnown::Species,
            )
        {
            return false;
        }
        let Some(parent) = constructor
            .prototype_override(heap)
            .and_then(|parent| parent.as_native_function())
        else {
            return false;
        };
        let bag = parent.own_properties_bag(heap);
        !bag.is_null()
            && matches!(
                crate::object::lookup_own_well_known_symbol(bag, heap, crate::symbol::WellKnown::Species),
                crate::object::PropertyLookup::Accessor { getter: Some(getter), .. }
                    if getter.as_native_function().is_some_and(|getter| getter.raw() == species.raw())
            )
    }

    /// Only a user-defined species constructor needs JS arguments. The
    /// intrinsic consumes the prepared length or buffer range directly.
    fn typed_array_create_via_species(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        exemplar: &crate::binary::JsTypedArray,
        request: ViewRequest<'_>,
    ) -> Result<crate::binary::JsTypedArray, CommittedValueError> {
        let kind = exemplar.kind();
        if self.typed_array_species_is_intrinsic(*exemplar) {
            return request
                .allocate(kind, self)
                .map_err(CommittedValueError::JavaScript);
        }
        let default_ctor = self
            .realm_intrinsics()
            .typed_array_constructor(kind)
            .map(Value::native_function)
            .ok_or_else(|| {
                CommittedValueError::JavaScript(
                    self.err_type(format!("%{}% intrinsic is missing", kind.name()).into()),
                )
            })?;
        let constructor = self.species_constructor_value(
            stack,
            context,
            &Value::typed_array(*exemplar),
            &default_ctor,
        )?;
        let number = |n: usize| Value::number_f64(n as f64);
        let mut args = SmallVec::new();
        let min_length = match request {
            ViewRequest::Length(n) => {
                args.push(number(n));
                Some(n)
            }
            ViewRequest::Buffer {
                buffer,
                byte_offset,
                length,
            } => {
                args.push(self.escape_scoped(buffer));
                args.push(number(byte_offset));
                if let Some(n) = length {
                    args.push(number(n));
                }
                None
            }
        };
        let result = self
            .run_construct_sync_rooted(stack, context, &constructor, constructor, args, 0)
            .map_err(CommittedValueError::completed_call)?;
        let Some(view) = result.as_typed_array(&self.gc_heap) else {
            return Err(CommittedValueError::JavaScript(self.err_type(
                "Species constructor did not return a TypedArray".into(),
            )));
        };
        if view.is_out_of_bounds(&self.gc_heap) {
            return Err(CommittedValueError::JavaScript(self.err_type(
                "Species constructor returned an out-of-bounds TypedArray".into(),
            )));
        }
        if min_length.is_some_and(|min| view.length(&self.gc_heap) < min) {
            return Err(CommittedValueError::JavaScript(self.err_type(
                "Species constructor returned a TypedArray smaller than required".into(),
            )));
        }
        if view.kind().is_bigint() != kind.is_bigint() {
            return Err(CommittedValueError::JavaScript(self.err_type(
                "Species constructor changed TypedArray content type".into(),
            )));
        }
        Ok(view)
    }
}

/// Read end only after begin coercion, from the live native argument window.
fn bounds(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
    len: usize,
    name: &'static str,
) -> Result<(usize, usize), NativeError> {
    let len = len as i64;
    let begin = to_integer_or_infinity_arg(ctx, args.first().as_ref(), 0, name)?;
    let end = to_integer_or_infinity_arg(ctx, args.get(1).as_ref(), len, name)?;
    let start = clamp_relative_index(begin, len) as usize;
    let end = clamp_relative_index(end, len) as usize;
    Ok((start, end.saturating_sub(start)))
}

pub(crate) fn ta_subarray(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    let len = receiver(ctx)?.length(ctx.heap());
    let (start, count) = bounds(ctx, args, len, "subarray")?;
    let source = receiver(ctx)?;
    let buffer = source.buffer(ctx.heap());
    let byte_offset =
        source.raw_byte_offset(ctx.heap()) + start * source.kind().bytes_per_element();
    let tracking = args.argument(1).is_undefined() && source.is_length_tracking(ctx.heap());
    let context = ctx
        .execution_context()
        .ok_or_else(|| type_error("missing execution context"))?;
    ctx.with_turn_parts(|vm, stack| {
        vm.with_handle_scope(|vm, scope| {
            let request = ViewRequest::Buffer {
                buffer: vm.scoped_value(scope, Value::array_buffer(buffer)),
                byte_offset,
                length: (!tracking).then_some(count),
            };
            vm.typed_array_create_via_species(stack, context, &source, request)
                .map(Value::typed_array)
        })
        .map_err(|error| error.into_native(vm, "subarray"))
    })
}

pub(crate) fn ta_slice(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    let source = receiver(ctx)?;
    validate_typed_array(&source, ctx.heap())?;
    let len = source.length(ctx.heap());
    let (base, count) = bounds(ctx, args, len, "slice")?;
    let source = ctx.this_value().get();
    let context = ctx
        .execution_context()
        .ok_or_else(|| type_error("missing execution context"))?;
    ctx.with_turn_parts(|vm, stack| {
        vm.with_handle_scope(|vm, scope| {
            let input = vm.scoped_value(scope, source);
            let result = vm.typed_array_species_create(stack, context, input, count)?;
            if count == 0 {
                return Ok(result);
            }
            let source = vm
                .escape_scoped(input)
                .as_typed_array(&vm.gc_heap)
                .ok_or(Fatal(VmError::InvalidOperand))?;
            if source.is_out_of_bounds(&vm.gc_heap) {
                return Err(JavaScript(vm.err_type(
                    "TypedArray buffer was detached or resized out of bounds during slice".into(),
                )));
            }
            let target = result
                .as_typed_array(&vm.gc_heap)
                .ok_or(Fatal(VmError::InvalidOperand))?;
            let copy_count = count.min(source.length(&vm.gc_heap).saturating_sub(base));
            if source.kind() == target.kind() {
                copy_bytes(vm, source, target, base, copy_count);
                return Ok(result);
            }
            // Both kinds have the same content type. A BigInt read may move
            // the views. No coercion of a user object is possible here.
            let output = vm.scoped_value(scope, result);
            for n in 0..copy_count {
                let source = vm
                    .escape_scoped(input)
                    .as_typed_array(&vm.gc_heap)
                    .ok_or(Fatal(VmError::InvalidOperand))?;
                let value = source
                    .get(&mut vm.gc_heap, base + n)
                    .map_err(crate::oom_to_vm)
                    .map_err(JavaScript)?;
                let target = vm
                    .escape_scoped(output)
                    .as_typed_array(&vm.gc_heap)
                    .ok_or(Fatal(VmError::InvalidOperand))?;
                target.set(&mut vm.gc_heap, n, &value);
            }
            Ok(vm.escape_scoped(output))
        })
        .map_err(|err| err.into_native(vm, "slice"))
    })
}

fn copy_bytes(
    interp: &mut Interpreter,
    source: JsTypedArray,
    target: JsTypedArray,
    base: usize,
    copy_count: usize,
) {
    let bpe = source.kind().bytes_per_element();
    let src_start = source.byte_offset(&interp.gc_heap) + base * bpe;
    let dst_start = target.byte_offset(&interp.gc_heap);
    let src_buffer = source.buffer(&interp.gc_heap);
    let dst_buffer = target.buffer(&interp.gc_heap);
    // A species constructor can hand back a view over a
    // shrunk (or the very same) buffer, so the span is
    // clamped to what both sides still hold.
    let src_avail = src_buffer
        .with_bytes(&interp.gc_heap, |b| b.len())
        .saturating_sub(src_start);
    let dst_avail = dst_buffer
        .with_bytes(&interp.gc_heap, |b| b.len())
        .saturating_sub(dst_start);
    let span = (copy_count * bpe).min(src_avail).min(dst_avail);
    if span > 0 {
        if src_buffer == dst_buffer {
            // Source and target share storage: copy byte by
            // byte in ascending index order, exactly as the
            // spec's GetValueFromBuffer / SetValueInBuffer
            // loop does, so an overlap propagates.
            dst_buffer.with_bytes_mut(&mut interp.gc_heap, |d| {
                for i in 0..span {
                    d[dst_start + i] = d[src_start + i];
                }
            });
        } else {
            let bytes: Vec<u8> =
                src_buffer.with_bytes(&interp.gc_heap, |b| b[src_start..src_start + span].to_vec());
            dst_buffer.with_bytes_mut(&mut interp.gc_heap, |d| {
                d[dst_start..dst_start + span].copy_from_slice(&bytes);
            });
        }
    }
}
