//! Ordered argument conversion for String prototype methods.
//!
//! # Contents
//! - [pending] selects only conversions that need the active VM.
//! - [coerce] keeps converted arguments alive across reentry.
//!
//! # Invariants
//! - The native argument window is live. Read each input just before its
//!   conversion, then build the body arguments after the last callback.
//!
//! # See also
//! - [super::native_string_method] resolves symbol hooks before conversion.

use crate::{NativeError, Value, ValueWindow, runtime_cx::NativeScope};
use smallvec::SmallVec;

/// `(argument index, is_int)` pairs a `String.prototype` method coerces before
/// its body runs, in the exact order the spec coerces them, so observable side
/// effects (and abrupt completions) fire in spec order — e.g. `lastIndexOf`
/// runs ToString(searchString=arg0) before ToNumber(position=arg1)
/// (§22.1.3.9 steps 3-4), whereas `split` coerces ToUint32(limit=arg1) before
/// ToString(separator=arg0) (§22.1.3.21 steps 6-7).
#[inline]
fn string_method_coercion_order(name: &str) -> &'static [(usize, bool)] {
    match name {
        "indexOf" | "lastIndexOf" => &[(0, false), (1, true)],
        // includes/startsWith/endsWith must run IsRegExp(searchString)
        // (and throw) before ToString, so the raw search argument has
        // to reach the impl uncoerced; only the position is pre-coerced.
        "includes" | "startsWith" | "endsWith" => &[(1, true)],
        "slice" | "substring" | "substr" => &[(0, true), (1, true)],
        "at" | "charAt" | "charCodeAt" | "codePointAt" => &[(0, true)],
        "repeat" => &[(0, true)],
        "padStart" | "padEnd" => &[(0, true), (1, false)],
        "split" => &[(1, true), (0, false)],
        "concat" => &[(0, false), (1, false), (2, false), (3, false)],
        "match" | "matchAll" | "search" | "normalize" => &[(0, false)],
        // §22.1.3.10 step 3 — `That = ? ToString(that)`.
        "localeCompare" => &[(0, false)],
        "anchor" | "fontcolor" | "fontsize" | "link" => &[(0, false)],
        _ => &[],
    }
}

pub(super) fn pending<'a>(
    name: &'static str,
    args: ValueWindow<'a>,
) -> impl Iterator<Item = (usize, bool)> + 'a {
    let regexp_hook = matches!(name, "match" | "matchAll" | "search");
    string_method_coercion_order(name)
        .iter()
        .copied()
        .filter(move |&(index, numeric)| {
            args.get(index).is_some_and(|value| {
                if numeric {
                    !(value.is_number() || value.is_boolean() || value.is_nullish())
                } else {
                    !(value.is_primitive() || (regexp_hook && value.is_regexp()))
                }
            })
        })
}

pub(super) fn coerce(
    scope: &mut NativeScope<'_, '_>,
    name: &'static str,
    args: ValueWindow<'_>,
    pending: impl Iterator<Item = (usize, bool)>,
) -> Result<Option<SmallVec<[Value; 4]>>, NativeError> {
    let Some(exec) = scope.context().execution_context().cloned() else {
        return Ok(None);
    };
    let mut converted = SmallVec::<[(usize, crate::Local<'_>); 4]>::new();
    for (index, numeric) in pending {
        let value = args.at(index);
        let result = scope.with_turn_parts(|vm, stack| {
            if numeric {
                vm.coerce_to_number(stack, &exec, &value).map(Value::number)
            } else {
                vm.evaluate_to_primitive(
                    stack,
                    &exec,
                    &value,
                    crate::abstract_ops::ToPrimitiveHint::String,
                )
            }
        });
        let value =
            result.map_err(|error| error.into_native(scope.context().interp_mut(), name))?;
        converted.push((index, scope.value(value)));
    }
    if converted.is_empty() {
        return Ok(None);
    }
    let mut values: SmallVec<[Value; 4]> = args.iter().collect();
    for (index, handle) in converted {
        values[index] = scope.raw(handle);
    }
    Ok(Some(values))
}
