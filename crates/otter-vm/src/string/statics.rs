//! String constructor static methods installed as ordinary callable properties.
//!
//! # Contents
//! - [STRING_STATIC_METHODS] binds the constructor surface.
//! - `String.raw` reads the template and substitutions in observable order.
//!
//! # Invariants
//! - Calls through loaded and extracted methods share the same native identity.
//! - The raw template and pending substitutions are rooted across getters.
//! - The result retains every UTF-16 unit, including isolated surrogates.
//!
//! # See also
//! - [super::from_codes] owns character and code point conversion.

use super::from_codes::{string_from_char_code, string_from_code_point};
use crate::ValueWindow;
use crate::js_surface::{Attr, MethodSpec};
use crate::native_function::NativeCall;
use crate::{NativeCtx, NativeError, Value};

/// Static methods installed on the `String` constructor.
///
/// Consumed by [`crate::bootstrap`] through
/// `ObjectBuilder::method_from_spec` so the surface stays declarative
/// and the installer body stays small.
pub static STRING_STATIC_METHODS: &[MethodSpec] = &[
    MethodSpec {
        name: "fromCharCode",
        length: 1,
        attrs: Attr::builtin_function(),
        call: NativeCall::Static(string_from_char_code),
    },
    MethodSpec {
        name: "fromCodePoint",
        length: 1,
        attrs: Attr::builtin_function(),
        call: NativeCall::Static(string_from_code_point),
    },
    MethodSpec {
        name: "raw",
        length: 1,
        attrs: Attr::builtin_function(),
        call: NativeCall::Static(string_raw),
    },
];

/// `String.raw(template, ...substitutions)` — ECMA-262 §22.1.2.4.
///
/// # Algorithm
/// 1. `cooked = ? ToObject(template)`; `raw = ? ToObject(? Get(cooked,
///    "raw"))`.
/// 2. `literalSegments = ? LengthOfArrayLike(raw)`; return `""` when
///    it is `<= 0`.
/// 3. Walk `nextIndex` in `[0, literalSegments)`, appending
///    `? ToString(? Get(raw, ToString(nextIndex)))` and — for every
///    index but the last — `? ToString(substitutions[nextIndex])`.
///
/// Each `Get` flows through the interpreter's `[[Get]]` ladder so
/// accessor `raw` segments observe user getters, and every `ToString`
/// re-enters `@@toPrimitive` / `toString` / `valueOf` on object
/// operands.
fn string_raw(ctx: &mut NativeCtx<'_>, args: ValueWindow<'_>) -> Result<Value, NativeError> {
    let context = ctx
        .execution_context()
        .cloned()
        .ok_or_else(|| NativeError::TypeError {
            name: "String.raw",
            reason: "no execution context available".to_string(),
        })?;
    let units = ctx
        .scope(|mut scope| {
            let template = scope.argument(args, 0);
            let substitutions: smallvec::SmallVec<[crate::Local<'_>; 4]> = args
                .tail(1)
                .iter()
                .map(|value| scope.value(value))
                .collect();
            let raw = scope.with_turn_parts(|vm, stack| {
                vm.get_scoped(
                    stack,
                    Some(&context),
                    template,
                    &crate::VmPropertyKey::String("raw"),
                )
            })?;
            let raw = scope.value(raw);
            scope.with_turn_parts(|vm, stack| {
                let length = vm.get_scoped(
                    stack,
                    Some(&context),
                    raw,
                    &crate::VmPropertyKey::String("length"),
                )?;
                let count = crate::coerce::to_length_or_throw(vm, stack, &context, &length)?;
                let mut units = Vec::new();
                for index in 0..count {
                    let mut digits = itoa::Buffer::new();
                    let key = crate::VmPropertyKey::String(digits.format(index));
                    let segment = vm.get_scoped(stack, Some(&context), raw, &key)?;
                    let segment =
                        crate::coerce::to_js_string_or_throw(vm, stack, &context, &segment)?;
                    segment.with_utf16(&vm.gc_heap, |text| units.extend_from_slice(text));
                    if index + 1 < count
                        && let Some(&slot) = substitutions.get(index)
                    {
                        let value = vm.escape_scoped(slot);
                        let text =
                            crate::coerce::to_js_string_or_throw(vm, stack, &context, &value)?;
                        text.with_utf16(&vm.gc_heap, |text| units.extend_from_slice(text));
                    }
                }
                Ok::<_, crate::native_abi::CommittedValueError>(units)
            })
        })
        .map_err(|error| error.into_native(ctx.interp_mut(), "String.raw"))?;
    super::JsString::from_utf16_units(&units, ctx.heap_mut())
        .map(Value::string)
        .map_err(|error| NativeError::OutOfMemory {
            name: "String.raw",
            requested_bytes: error.requested_bytes(),
            heap_limit_bytes: error.heap_limit_bytes(),
        })
}
