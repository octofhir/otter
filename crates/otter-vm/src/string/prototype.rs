//! `String.prototype.*` native implementations.
//!
//! Primitive string receivers reach these methods through the
//! JS-visible `String.prototype` native functions installed by the
//! `String` `couch!` surface.
//!
//! # Contents
//! - [`STRING_PROTOTYPE_METHODS`] — native method specs installed on
//!   the global `String.prototype`.
//! - One private `impl_*` function per method.
//!
//! # Invariants
//! - Every method validates the receiver as a primitive string or a
//!   String wrapper with `[[StringData]]`; a non-string raises
//!   `TypeError`.
//! - Numeric arguments follow each method's coercion and index-range rules.
//! - `indexOf` polls the runtime interrupt flag every
//!   [`crate::string::INDEX_OF_INTERRUPT_BUDGET`] iterations.
//! - Collecting rope flattening keeps operands in handle scopes and reads
//!   their updated handles before scanning; contiguous scans do not allocate.
//! - `toLowerCase` / `toUpperCase` use Unicode default case mappings
//!   plus Final_Sigma; locale variants validate the requested locale
//!   list and apply the Turkic/Lithuanian SpecialCasing rules covered
//!   by ECMA-402.
//! - `replace` / `replaceAll` / `split` / `match` / `matchAll` /
//!   `search` run the full §22.1.3 ladder: an Object argument
//!   delegates to its `@@replace` / `@@split` / `@@match` /
//!   `@@matchAll` / `@@search` method; the string-search paths honour
//!   functional replacers and the `$$` / `$&` / `` $` `` / `$'`
//!   substitution patterns.
//!
//!
//! Native coercion and callback failures finish through the existing committed
//! completion owner: local allocation refusals retain their authored native OOM
//! facts, while completed terminal failures retain exact detail and source frames.
//! # See also
//! - <https://tc39.es/ecma262/#sec-properties-of-the-string-prototype-object>

use crate::ValueWindow;
use smallvec::SmallVec;

use crate::Value;
use crate::js_surface::{Attr, MethodSpec};
use crate::native_function::NativeCall;
use crate::number::NumberValue;
use crate::regexp::JsRegExp;
use crate::string::Interrupted;
use crate::string::JsString;
use crate::symbol::WellKnown;
use crate::{NativeCtx, NativeError, VmGetOutcome, VmPropertyKey};

fn type_error(name: &'static str, reason: impl Into<String>) -> NativeError {
    NativeError::TypeError {
        name,
        reason: reason.into(),
    }
}

fn range_error(name: &'static str, reason: impl Into<String>) -> NativeError {
    NativeError::RangeError {
        name,
        reason: reason.into(),
    }
}

fn concat_error(error: crate::string::StringConcatError) -> NativeError {
    match error {
        crate::string::StringConcatError::StringTooLong { .. } => range_error(
            "String.prototype.concat",
            crate::string::STRING_TOO_LONG_MESSAGE,
        ),
        crate::string::StringConcatError::OutOfMemory(error) => error.into(),
    }
}

/// §22.1.3.1 thisStringValue / §7.1.17 ToString glue for
/// `String.prototype.*` receivers.
///
/// Spec algorithm per method:
/// 1. `RequireObjectCoercible(O)` — `null` / `undefined` reject with
///    TypeError.
/// 2. `S = ? ToString(O)` — primitives coerce via §7.1.17, wrapper
///    objects read `[[StringData]]`, plain objects walk the
///    `Symbol.toPrimitive` / `toString` / `valueOf` ladder (not yet
///    wired here — see callers of `receiver_string`).
///
/// We accept:
/// - `Value::String` directly.
/// - `Value::Object` carrying `[[StringData]]` (String wrapper).
/// - `Value::Boolean` → `"true"` / `"false"`.
/// - `Value::Number` → display-string form.
/// - `Value::BigInt` → its decimal display.
/// - `Value::Symbol` rejects (§22.1.3.7 — Symbol receivers throw
///   TypeError in every String.prototype.* method).
/// - `Value::Null` / `Value::Undefined` reject per
///   `RequireObjectCoercible`.
fn receiver_string(ctx: &mut NativeCtx<'_>, receiver: &Value) -> Result<JsString, NativeError> {
    let recv = receiver;
    if let Some(s) = recv.as_string(ctx.heap_mut()) {
        return Ok(s);
    }
    if let Some(obj) = recv.as_object() {
        let gc = ctx.heap();
        if let Some(s) = crate::object::string_data(obj, gc) {
            return Ok(s);
        }
        if let Some(b) = crate::object::boolean_data(obj, gc) {
            let text = if b { "true" } else { "false" };
            return Ok(JsString::from_str(text, ctx.heap_mut())?);
        }
        if let Some(n) = crate::object::number_data(obj, gc) {
            let text = n.to_display_string();
            return Ok(JsString::from_str(&text, ctx.heap_mut())?);
        }
        return Ok(JsString::from_str("[object Object]", ctx.heap_mut())?);
    }
    if let Some(b) = recv.as_boolean() {
        let text = if b { "true" } else { "false" };
        return Ok(JsString::from_str(text, ctx.heap_mut())?);
    }
    if let Some(n) = recv.as_number() {
        let text = n.to_display_string();
        return Ok(JsString::from_str(&text, ctx.heap_mut())?);
    }
    if let Some(b) = recv.as_big_int() {
        let text = b.to_decimal_string(ctx.heap());
        return Ok(JsString::from_str(&text, ctx.heap_mut())?);
    }
    if let Some(arr) = recv.as_array() {
        // §22.1.3.32 Array.prototype.toString → Array.prototype.join(",").
        let gc = ctx.heap();
        let items: Vec<String> = crate::array::with_elements(arr, gc, |els| {
            els.iter()
                .map(|v| {
                    if v.is_null() || v.is_undefined() || v.is_hole() {
                        String::new()
                    } else if let Some(s) = v.as_string(gc) {
                        s.to_lossy_string(gc)
                    } else if let Some(n) = v.as_number() {
                        n.to_display_string()
                    } else if let Some(b) = v.as_boolean() {
                        if b { "true" } else { "false" }.to_string()
                    } else {
                        v.display_string(gc)
                    }
                })
                .collect()
        });
        return Ok(JsString::from_str(&items.join(","), ctx.heap_mut())?);
    }
    if let Some(re) = recv.as_regexp() {
        // §22.2.6.13 RegExp.prototype.toString — `/source/flags`.
        let gc = ctx.heap();
        let pattern = re.source(gc);
        let flags = re.flags(gc);
        let pattern_str = if pattern.is_empty() {
            "(?:)".to_string()
        } else {
            pattern
        };
        let text = format!("/{}/{}", pattern_str, flags.to_js_string());
        return Ok(JsString::from_str(&text, ctx.heap_mut())?);
    }
    Err(type_error("String.prototype", "expected string"))
}

/// §7.1.17 ToString applied to argument `index`.
///
/// Returns an owned `JsString`. Primitives coerce directly; wrapper
/// objects with `[[StringData]]` unwrap; `Symbol` and ordinary
/// objects bail (the latter needs §7.1.1 OrdinaryToPrimitive routing
/// through user-defined `toString`, which sits behind an
/// `ExecutionContext` we don't carry here yet).
///
/// Missing arguments coerce to `"undefined"` per §7.1.17 step 1
/// (`ToString(undefined) = "undefined"`).
fn arg_to_string(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
    index: u16,
) -> Result<JsString, NativeError> {
    let Some(arg) = args.get(index as usize) else {
        return Ok(JsString::undefined_str(ctx.heap_mut())?);
    };
    if arg.is_undefined() {
        return Ok(JsString::undefined_str(ctx.heap_mut())?);
    }
    if arg.is_null() {
        return Ok(JsString::null_str(ctx.heap_mut())?);
    }
    if let Some(s) = arg.as_string(ctx.heap_mut()) {
        return Ok(s);
    }
    if let Some(b) = arg.as_boolean() {
        let text = if b { "true" } else { "false" };
        return Ok(JsString::from_str(text, ctx.heap_mut())?);
    }
    if let Some(n) = arg.as_number() {
        let text = n.to_display_string();
        return Ok(JsString::from_str(&text, ctx.heap_mut())?);
    }
    if let Some(b) = arg.as_big_int() {
        let text = b.to_decimal_string(ctx.heap());
        return Ok(JsString::from_str(&text, ctx.heap_mut())?);
    }
    if let Some(obj) = arg.as_object() {
        let gc = ctx.heap();
        return crate::object::string_data(obj, gc)
            .ok_or_else(|| type_error("String.prototype", "must be a string"));
    }
    if arg.is_symbol() {
        return Err(type_error(
            "String.prototype",
            "Symbol values cannot be converted to a string",
        ));
    }
    Err(type_error("String.prototype", "must be a string"))
}

/// Pull a u32 index from arg `index`. §7.1.5 ToUint32 coerces every
/// spec-relevant operand: `Value::Number` clamps to `[0, u32::MAX]`,
/// `Value::Boolean` (true → 1, false → 0), `Value::Null` → 0,
/// `Value::String` parses as decimal (NaN-on-failure clamps to 0
/// per ToUint32 modulo), `Value::Undefined` and missing arguments
/// collapse to `default`.
fn arg_u32_or(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
    index: u16,
    default: u32,
) -> Result<u32, NativeError> {
    let Some(arg) = args.get(index as usize) else {
        return Ok(default);
    };
    if arg.is_undefined() {
        return Ok(default);
    }
    if let Some(n) = arg.as_number() {
        return Ok(number_to_u32(n));
    }
    if let Some(b) = arg.as_boolean() {
        return Ok(if b { 1 } else { 0 });
    }
    if arg.is_null() {
        return Ok(0);
    }
    if let Some(s) = arg.as_string(ctx.heap_mut()) {
        return Ok(parse_index(s, ctx.heap_mut()).unwrap_or(0));
    }
    Err(type_error(
        "String.prototype",
        "must be a non-negative integer",
    ))
}

fn number_to_u32(n: NumberValue) -> u32 {
    match n.as_smi() {
        Some(v) if v >= 0 => v as u32,
        Some(_) => 0,
        None => {
            let f = n.as_f64();
            if f.is_nan() || f.is_sign_negative() {
                0
            } else if f >= u32::MAX as f64 {
                u32::MAX
            } else {
                f as u32
            }
        }
    }
}

fn parse_index(s: JsString, heap: &otter_gc::GcHeap) -> Option<u32> {
    let text = s.to_lossy_string(heap);
    text.trim().parse::<u32>().ok()
}

/// Pull a signed integer (negative-tolerant) from arg `index`.
/// Mirrors `ToIntegerOrInfinity` for the foundation subset:
/// `NaN`/missing/`undefined` → `default`; non-finite values clamp
/// to [`i64::MIN`] / [`i64::MAX`]; finite floats truncate toward
/// zero.
fn arg_int_or(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
    index: u16,
    default: i64,
) -> Result<i64, NativeError> {
    // §7.1.5 ToIntegerOrInfinity — coerce the spec-relevant operand
    // set (Number / Boolean / Null / String) before treating
    // non-finite / NaN as the default.
    let Some(arg) = args.get(index as usize) else {
        return Ok(default);
    };
    if arg.is_undefined() {
        return Ok(default);
    }
    if let Some(n) = arg.as_number() {
        return Ok(number_to_int(n));
    }
    if let Some(b) = arg.as_boolean() {
        return Ok(if b { 1 } else { 0 });
    }
    if arg.is_null() {
        return Ok(0);
    }
    if let Some(s) = arg.as_string(ctx.heap_mut()) {
        let text = s.to_lossy_string(ctx.heap_mut());
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Ok(0);
        }
        return Ok(trimmed.parse::<i64>().unwrap_or(0));
    }
    Err(type_error("String.prototype", "must be a number"))
}

fn number_to_int(n: NumberValue) -> i64 {
    if let Some(v) = n.as_smi() {
        return i64::from(v);
    }
    let f = n.as_f64();
    if f.is_nan() {
        0
    } else if f >= i64::MAX as f64 {
        i64::MAX
    } else if f <= i64::MIN as f64 {
        i64::MIN
    } else {
        f.trunc() as i64
    }
}

/// Spec `WhiteSpace` ∪ `LineTerminator` (§7.2 + §11.3).
///
/// USP characters from the Unicode `Space_Separator` category are
/// included via the explicit ranges below; the broader Unicode
/// space categories are deferred until ICU integration.
fn is_ws_code_unit(u: u16) -> bool {
    matches!(
        u,
        0x0009
            | 0x000A
            | 0x000B
            | 0x000C
            | 0x000D
            | 0x0020
            | 0x00A0
            | 0x1680
            | 0x2028
            | 0x2029
            | 0x202F
            | 0x205F
            | 0x3000
            | 0xFEFF
    ) || (0x2000..=0x200A).contains(&u)
}

/// Run a regex over `text_units` and collect every match. Honours
/// the `g` flag — without it we stop after the first match. We
/// collect offsets into one owned batch, sharing names once,
/// so we can release the search's borrow on `text_units` before
/// allocating replacement strings or building result arrays.
fn collect_regex_matches(
    ctx: &mut NativeCtx<'_>,
    re: &JsRegExp,
    text_units: &[u16],
) -> Result<crate::regexp::engine::MatchBatch, NativeError> {
    let global = re.flags(ctx.heap()).global;
    let execution = re.find_batch(
        ctx.heap(),
        crate::string::CodeUnits::Utf16(text_units),
        0,
        usize::MAX,
        &ctx.regex_search(),
    );
    let mut out = crate::regexp::finish_execution(ctx, execution)?;
    if !global {
        out.truncate(1);
    }
    Ok(out)
}

/// `GetSubstitution`-lite: handles `$$`, `$&`, and `$1`–`$9`.
/// Named groups (`$<name>`) and `$'` / `$\`` are deferred.
fn apply_substitution(
    template: &[u16],
    text_units: &[u16],
    m: &crate::regexp::engine::Match<'_>,
) -> Vec<u16> {
    let mut out = Vec::with_capacity(template.len());
    let mut i = 0;
    while i < template.len() {
        let c = template[i];
        if c != b'$' as u16 || i + 1 >= template.len() {
            out.push(c);
            i += 1;
            continue;
        }
        let next = template[i + 1];
        match next {
            n if n == b'$' as u16 => {
                out.push(b'$' as u16);
                i += 2;
            }
            n if n == b'&' as u16 => {
                out.extend_from_slice(&text_units[m.range.clone()]);
                i += 2;
            }
            n if (b'1' as u16..=b'9' as u16).contains(&n) => {
                let idx = (n - b'0' as u16) as usize;
                if idx <= m.captures.len() {
                    if let Some(range) = m.captures.get(idx - 1) {
                        out.extend_from_slice(&text_units[range.clone()]);
                    }
                } else {
                    // Out-of-range group → emit `$N` literally.
                    out.push(c);
                    out.push(next);
                }
                i += 2;
            }
            _ => {
                out.push(c);
                i += 1;
            }
        }
    }
    out
}

/// First-occurrence search for `needle` inside `haystack` starting
/// at code-unit offset `from`. Used by methods that materialise
/// flat code-unit buffers (`replace`, `split`).
///
/// SWAR-assisted: the candidate scan for the needle's first code
/// unit goes through [`crate::swar::find_u16`] (4 lanes per
/// `u64`); the verify step is a single slice equality.
fn find_substr(haystack: &[u16], needle: &[u16], from: usize) -> Option<usize> {
    if needle.is_empty() {
        return Some(from.min(haystack.len()));
    }
    if haystack.len() < needle.len() {
        return None;
    }
    let last_start = haystack.len() - needle.len();
    let first = needle[0];
    let n_len = needle.len();
    let mut search_start = from;
    while search_start <= last_start {
        let rel = crate::swar::find_u16(&haystack[search_start..=last_start], first, 0)?;
        let i = search_start + rel;
        if haystack[i..i + n_len] == *needle {
            return Some(i);
        }
        search_start = i + 1;
    }
    None
}

fn impl_length(
    ctx: &mut NativeCtx<'_>,
    receiver: &Value,
    _args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    let recv = receiver_string(ctx, receiver)?;
    Ok(Value::number_u32(recv.len()))
}

fn impl_char_code_at(
    ctx: &mut NativeCtx<'_>,
    receiver: &Value,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    let recv = receiver_string(ctx, receiver)?;
    // §22.1.3.4 — position is `ToIntegerOrInfinity(pos)` (signed): a
    // negative or out-of-range index returns NaN rather than clamping
    // to index 0, so `"abc".charCodeAt(-1)` is NaN.
    let pos = arg_int_or(ctx, args, 0, 0)?;
    let len = i64::from(recv.len());
    if pos < 0 || pos >= len {
        return Ok(Value::number(NumberValue::Double(f64::NAN)));
    }
    // Indexing a rope descends it per call; flatten it once, so a scan over a
    // concatenated string is linear.
    let recv = if recv.is_contiguous(ctx.heap()) {
        recv
    } else {
        ctx.scope(|mut scope| {
            let receiver = scope.value(Value::string(recv));
            recv.flatten_in_place(scope.context().heap_mut())?;
            Ok::<_, NativeError>(
                scope
                    .raw(receiver)
                    .as_string(scope.context().heap())
                    .expect("flattened receiver is a string"),
            )
        })?
    };
    let value = match recv.char_code_at(pos as u32, ctx.heap_mut()) {
        Some(unit) => NumberValue::from_i32(i32::from(unit)),
        None => NumberValue::Double(f64::NAN),
    };
    Ok(Value::number(value))
}

/// `true` when `value` is still the original native trampoline for one
/// `String.prototype` method, whether held bare or behind a callable object.
pub(crate) fn is_prototype_builtin(
    value: Value,
    heap: &otter_gc::GcHeap,
    bridge: StringNativeBridge,
) -> bool {
    value
        .as_native_function()
        .is_some_and(|native| native.is_static_fn(heap, bridge))
        || value
            .as_object()
            .and_then(|obj| crate::object::call_native(obj, heap))
            .and_then(|native| native.as_native_function())
            .is_some_and(|native| native.is_static_fn(heap, bridge))
}

/// Native trampoline shape every `String.prototype` method is installed under.
pub(crate) type StringNativeBridge =
    fn(&mut NativeCtx<'_>, ValueWindow<'_>) -> Result<Value, NativeError>;

pub(crate) fn is_char_code_at_builtin(value: Value, heap: &otter_gc::GcHeap) -> bool {
    is_prototype_builtin(value, heap, bridge_char_code_at)
}

pub(crate) fn fast_primitive_char_code_at(
    receiver: Value,
    args: ValueWindow<'_>,
    heap: &mut otter_gc::GcHeap,
) -> Option<Value> {
    let recv = receiver.as_string(heap)?;
    let pos = match args.first().copied() {
        None => 0,
        Some(arg) if arg.is_undefined() => 0,
        Some(arg) => arg.as_number().map(number_to_int)?,
    };
    let len = i64::from(recv.len());
    if pos < 0 || pos >= len {
        return Some(Value::number(NumberValue::Double(f64::NAN)));
    }
    // A rope takes the full native path, which flattens it once; this
    // copied receiver could not be re-read after that allocation.
    if !recv.is_contiguous(heap) {
        return None;
    }
    let value = match recv.char_code_at(pos as u32, heap) {
        Some(unit) => NumberValue::from_i32(i32::from(unit)),
        None => NumberValue::Double(f64::NAN),
    };
    Some(Value::number(value))
}

fn impl_char_at(
    ctx: &mut NativeCtx<'_>,
    receiver: &Value,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    let recv = receiver_string(ctx, receiver)?;
    // §22.1.3.1 — position is `ToIntegerOrInfinity(pos)` (signed): a
    // negative or out-of-range index returns the empty string rather
    // than clamping to index 0, so `"abc".charAt(-1)` is `""`.
    let pos = arg_int_or(ctx, args, 0, 0)?;
    let len = recv.len() as i64;
    if pos < 0 || pos >= len {
        return Ok(Value::string(JsString::empty(ctx.heap_mut())?));
    }
    match recv.char_code_at(pos as u32, ctx.heap_mut()) {
        Some(u) => {
            let s = JsString::from_utf16_units(&[u], ctx.heap_mut())?;
            Ok(Value::string(s))
        }
        None => Ok(Value::string(JsString::empty(ctx.heap_mut())?)),
    }
}

fn impl_slice(
    ctx: &mut NativeCtx<'_>,
    receiver: &Value,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    // §22.1.3.20 — `intStart` / `intEnd` are ToIntegerOrInfinity, so a
    // negative index counts from the end (`max(len + n, 0)`) rather than
    // clamping to zero; only then is the span taken.
    let recv = receiver_string(ctx, receiver)?;
    let total = recv.len() as i64;
    let int_start = arg_int_or(ctx, args, 0, 0)?;
    let from = if int_start < 0 {
        (total + int_start).max(0)
    } else {
        int_start.min(total)
    };
    let int_end = arg_int_or(ctx, args, 1, total)?;
    let to = if int_end < 0 {
        (total + int_end).max(0)
    } else {
        int_end.min(total)
    };
    let length = (to - from).max(0);
    let out = recv.slice(from as u32, length as u32, ctx.heap_mut())?;
    Ok(Value::string(out))
}

fn impl_substring(
    ctx: &mut NativeCtx<'_>,
    receiver: &Value,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    let recv = receiver_string(ctx, receiver)?;
    let total = recv.len();
    let mut start = arg_u32_or(ctx, args, 0, 0)?.min(total);
    let mut end = match args.get(1) {
        Some(_) => arg_u32_or(ctx, args, 1, total)?.min(total),
        None => total,
    };
    // Spec: if start > end, swap.
    if start > end {
        std::mem::swap(&mut start, &mut end);
    }
    let length = end - start;
    let out = recv.slice(start, length, ctx.heap_mut())?;
    Ok(Value::string(out))
}

/// `ToString(this)` and `ToString(search)` for the search methods, each
/// flattened once so this and later scans use the Latin-1 / flat fast path
/// instead of re-materializing a rope on every call. The two-sided fast path
/// needs *both* sides flat, so a rope needle would otherwise defeat it.
///
/// Rendering a primitive receiver or search value and flattening either
/// operand can each allocate, so both live in rooted slots until the flat
/// handles are returned. The caller must not allocate before its scan.
fn flat_search_operands(
    ctx: &mut NativeCtx<'_>,
    receiver: &Value,
    args: ValueWindow<'_>,
) -> Result<(JsString, JsString), NativeError> {
    // Two already-contiguous strings need no rendering or flattening, so
    // nothing can allocate and no operand needs a rooted slot.
    let heap = ctx.heap();
    if let (Some(recv), Some(needle)) = (
        receiver.as_string(heap),
        args.first().and_then(|search| search.as_string(heap)),
    ) && recv.is_contiguous(heap)
        && needle.is_contiguous(heap)
    {
        return Ok((recv, needle));
    }
    ctx.scope(|mut scope| {
        let search = scope.value(args.first().copied().unwrap_or_else(Value::undefined));
        let receiver_value = *receiver;
        let recv = receiver_string(scope.context(), &receiver_value)?;
        let recv = scope.value(Value::string(recv));
        let search_value = scope.raw(search);
        let needle = arg_to_string(
            scope.context(),
            ValueWindow::from(std::slice::from_ref(&search_value)),
            0,
        )?;
        let needle = scope.value(Value::string(needle));
        for operand in [recv, needle] {
            scope
                .raw(operand)
                .as_string(scope.context().heap())
                .expect("search operand is a string")
                .flatten_in_place(scope.context().heap_mut())
                .map_err(|_| type_error("String.prototype", "out of memory"))?;
        }
        let (recv, needle) = (scope.raw(recv), scope.raw(needle));
        let heap = scope.context().heap();
        Ok((
            recv.as_string(heap).expect("search receiver is a string"),
            needle.as_string(heap).expect("search needle is a string"),
        ))
    })
}

fn impl_index_of(
    ctx: &mut NativeCtx<'_>,
    receiver: &Value,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    let from = arg_u32_or(ctx, args, 1, 0)?;
    let (recv, needle) = flat_search_operands(ctx, receiver, args)?;
    let pos = recv
        .index_of(needle, from, None, ctx.heap_mut())
        .map_err(|Interrupted| type_error("String.prototype", "interrupted"))?;
    let value = match pos {
        Some(p) => NumberValue::from_i32(p as i32),
        None => NumberValue::from_i32(-1),
    };
    Ok(Value::number(value))
}

fn impl_starts_with(
    ctx: &mut NativeCtx<'_>,
    receiver: &Value,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    let recv = receiver_string(ctx, receiver)?;
    let search = args.first().copied().unwrap_or(Value::undefined());
    // §22.1.3.21 step 4-6 — a RegExp searchString throws before its ToString.
    if is_reg_exp(ctx, search, "String.prototype.startsWith")? {
        return Err(type_error(
            "String.prototype.startsWith",
            "searchString must not be a RegExp",
        ));
    }
    let needle = value_to_string(ctx, search, "String.prototype.startsWith")?;
    let from = arg_u32_or(ctx, args, 1, 0)?;
    Ok(Value::boolean(recv.starts_with(
        needle,
        from,
        ctx.heap_mut(),
    )))
}

fn impl_ends_with(
    ctx: &mut NativeCtx<'_>,
    receiver: &Value,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    let recv = receiver_string(ctx, receiver)?;
    let search = args.first().copied().unwrap_or(Value::undefined());
    // §22.1.3.7 step 4-6 — a RegExp searchString throws before its ToString.
    if is_reg_exp(ctx, search, "String.prototype.endsWith")? {
        return Err(type_error(
            "String.prototype.endsWith",
            "searchString must not be a RegExp",
        ));
    }
    let needle = value_to_string(ctx, search, "String.prototype.endsWith")?;
    let end_pos = arg_u32_or(ctx, args, 1, recv.len())?;
    Ok(Value::boolean(recv.ends_with(
        needle,
        end_pos,
        ctx.heap_mut(),
    )))
}

fn impl_includes(
    ctx: &mut NativeCtx<'_>,
    receiver: &Value,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    let heap = ctx.heap();
    if let (Some(recv), Some(needle)) = (
        receiver.as_string(heap),
        args.first().and_then(|value| value.as_string(heap)),
    ) && recv.is_contiguous(heap)
        && needle.is_contiguous(heap)
    {
        let from = arg_u32_or(ctx, args, 1, 0)?;
        let pos = recv
            .index_of(needle, from, None, ctx.heap_mut())
            .map_err(|Interrupted| type_error("String.prototype", "interrupted"))?;
        return Ok(Value::boolean(pos.is_some()));
    }
    ctx.scope(|mut scope| {
        let receiver = scope.value(*receiver);
        let search = scope.value(args.first().copied().unwrap_or_else(Value::undefined));
        let position = scope.value(args.get(1).copied().unwrap_or_else(Value::undefined));
        let receiver_value = scope.raw(receiver);
        let recv = receiver_string(scope.context(), &receiver_value)?;
        let recv = scope.value(Value::string(recv));
        // IsRegExp precedes ToString(search), including observable @@match.
        let search_value = scope.raw(search);
        if is_reg_exp(scope.context(), search_value, "String.prototype.includes")? {
            return Err(type_error(
                "String.prototype.includes",
                "searchString must not be a RegExp",
            ));
        }
        let search_value = scope.raw(search);
        let needle = value_to_string(scope.context(), search_value, "String.prototype.includes")?;
        let needle = scope.value(Value::string(needle));
        let position_value = scope.raw(position);
        let from = arg_u32_or(
            scope.context(),
            ValueWindow::from(std::slice::from_ref(&position_value)),
            0,
            0,
        )?;
        for operand in [recv, needle] {
            scope
                .raw(operand)
                .as_string(scope.context().heap())
                .expect("includes operand is a string")
                .flatten_in_place(scope.context().heap_mut())
                .map_err(|_| type_error("String.prototype", "out of memory"))?;
        }
        let recv = scope.raw(recv).as_string(scope.context().heap()).unwrap();
        let needle = scope.raw(needle).as_string(scope.context().heap()).unwrap();
        let pos = recv
            .index_of(needle, from, None, scope.context().heap_mut())
            .map_err(|Interrupted| type_error("String.prototype", "interrupted"))?;
        Ok(Value::boolean(pos.is_some()))
    })
}

fn impl_concat(
    ctx: &mut NativeCtx<'_>,
    receiver: &Value,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    // §22.1.3.5 — `for each next of arguments: nextString = ?
    // ToString(next)`. Coerce every operand via the shared
    // `arg_to_string` helper (primitives + wrapper objects with
    // `[[StringData]]`); plain objects without an inherited
    // `toString` still reject.
    ctx.scope(|mut scope| {
        let receiver = scope.value(*receiver);
        let receiver_value = scope.raw(receiver);
        let recv = receiver_string(scope.context(), &receiver_value)?;
        let mut result = scope.value(Value::string(recv));
        for i in 0..args.len() {
            let piece = arg_to_string(scope.context(), args, i as u16)?;
            let piece = scope.value(Value::string(piece));
            let result_string = scope
                .raw(result)
                .as_string(scope.context().heap())
                .expect("concatenation accumulator is a string");
            let piece_string = scope
                .raw(piece)
                .as_string(scope.context().heap())
                .expect("ToString result is a string");
            let joined = JsString::concat(result_string, piece_string, scope.context().heap_mut())
                .map_err(concat_error)?;
            result = scope.value(Value::string(joined));
        }
        Ok(scope.finish(result))
    })
}

fn impl_repeat(
    ctx: &mut NativeCtx<'_>,
    receiver: &Value,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    let recv = receiver_string(ctx, receiver)?;
    // §22.1.3.18 steps 3-4 — n = ToIntegerOrInfinity(count); a negative
    // or `+∞` count is a RangeError, checked BEFORE the `n = 0` /
    // empty-string shortcuts so `"".repeat(Infinity)` and
    // `"".repeat(-1)` throw rather than returning `""`. The argument is
    // pre-coerced to a Number by the String method coercion pass.
    let raw = match args.first() {
        Some(v) if !v.is_undefined() => v.as_number().map_or(0.0, |n| n.as_f64()),
        _ => 0.0,
    };
    let n = if raw.is_nan() { 0.0 } else { raw.trunc() };
    if n < 0.0 || n == f64::INFINITY {
        return Err(range_error(
            "String.prototype.repeat",
            "count must be a non-negative finite number",
        ));
    }
    let count = n as i64;
    if count == 0 || recv.is_empty() {
        return Ok(Value::string(JsString::empty(ctx.heap_mut())?));
    }
    let total = u64::from(recv.len()).saturating_mul(count as u64);
    if total > u32::MAX as u64 {
        return Err(range_error(
            "String.prototype",
            "result would exceed maximum string length",
        ));
    }
    // A Latin-1 receiver repeats byte-wise: widening it would double the
    // working buffer only for `from_utf16_units` to narrow the result back.
    if let Some(bytes) = recv.with_latin1(ctx.heap(), <[u8]>::to_vec) {
        let mut buf = Vec::with_capacity(total as usize);
        for _ in 0..count {
            buf.extend_from_slice(&bytes);
        }
        return Ok(Value::string(JsString::from_latin1(&buf, ctx.heap_mut())?));
    }
    let units = recv.to_utf16_vec(ctx.heap_mut());
    let mut buf = Vec::with_capacity(total as usize);
    for _ in 0..count {
        buf.extend_from_slice(&units);
    }
    Ok(Value::string(JsString::from_utf16_units(
        &buf,
        ctx.heap_mut(),
    )?))
}

/// Pad-direction selector for [`pad_impl`].
#[derive(Clone, Copy)]
enum PadSide {
    Start,
    End,
}

fn pad_impl(
    ctx: &mut NativeCtx<'_>,
    receiver: &Value,
    args: ValueWindow<'_>,
    side: PadSide,
) -> Result<Value, NativeError> {
    let recv = receiver_string(ctx, receiver)?;
    let target = arg_int_or(ctx, args, 0, 0)?;
    let recv_len = recv.len() as i64;
    if target <= recv_len {
        return Ok(Value::string(recv));
    }
    // §22.1.3.16 step 11 / §22.1.3.17 step 11 — `fillString` is
    // either `undefined` (single-space default) or the result of
    // `ToString(fillString)`. Coerce every spec-relevant operand
    // shape through `arg_to_string` so primitive fill strings
    // round-trip without bailing.
    let pad_units: Vec<u16> = match args.get(1) {
        None => vec![0x0020],
        Some(v) if v.is_undefined() => vec![0x0020],
        _ => arg_to_string(ctx, args, 1)?.to_utf16_vec(ctx.heap_mut()),
    };
    if pad_units.is_empty() {
        return Ok(Value::string(recv));
    }
    let pad_count = (target - recv_len) as usize;
    let recv_units = recv.to_utf16_vec(ctx.heap_mut());
    let mut buf: Vec<u16> = Vec::with_capacity(target as usize);
    let mut filled = 0;
    if matches!(side, PadSide::End) {
        buf.extend_from_slice(&recv_units);
    }
    while filled < pad_count {
        let take = (pad_count - filled).min(pad_units.len());
        buf.extend_from_slice(&pad_units[..take]);
        filled += take;
    }
    if matches!(side, PadSide::Start) {
        buf.extend_from_slice(&recv_units);
    }
    Ok(Value::string(JsString::from_utf16_units(
        &buf,
        ctx.heap_mut(),
    )?))
}

fn impl_pad_start(
    ctx: &mut NativeCtx<'_>,
    receiver: &Value,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    pad_impl(ctx, receiver, args, PadSide::Start)
}

fn impl_pad_end(
    ctx: &mut NativeCtx<'_>,
    receiver: &Value,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    pad_impl(ctx, receiver, args, PadSide::End)
}

/// Trim-direction selector for [`trim_impl`].
#[derive(Clone, Copy)]
enum TrimSide {
    Both,
    Start,
    End,
}

fn trim_impl(
    ctx: &mut NativeCtx<'_>,
    receiver: &Value,
    _args: ValueWindow<'_>,
    side: TrimSide,
) -> Result<Value, NativeError> {
    let recv = receiver_string(ctx, receiver)?;
    // Latin-1 bodies locate the trim bounds in place and take a slice, so the
    // content is never widened and the untrimmed span is never copied.
    if let Some((start, end)) = recv.with_latin1(ctx.heap(), |bytes| {
        let ws = |b: u8| is_ws_code_unit(u16::from(b));
        let start = match side {
            TrimSide::Both | TrimSide::Start => {
                bytes.iter().position(|&b| !ws(b)).unwrap_or(bytes.len())
            }
            TrimSide::End => 0,
        };
        let end = match side {
            TrimSide::Both | TrimSide::End => {
                bytes.iter().rposition(|&b| !ws(b)).map_or(start, |i| i + 1)
            }
            TrimSide::Start => bytes.len(),
        };
        (start as u32, end.max(start) as u32)
    }) {
        let out = recv.slice(start, end - start, ctx.heap_mut())?;
        return Ok(Value::string(out));
    }
    let units = recv.to_utf16_vec(ctx.heap_mut());
    let start = match side {
        TrimSide::Both | TrimSide::Start => units
            .iter()
            .position(|u| !is_ws_code_unit(*u))
            .unwrap_or(units.len()),
        TrimSide::End => 0,
    };
    let end = match side {
        TrimSide::Both | TrimSide::End => units
            .iter()
            .rposition(|u| !is_ws_code_unit(*u))
            .map_or(start, |i| i + 1),
        TrimSide::Start => units.len(),
    };
    let slice = if start <= end {
        &units[start..end]
    } else {
        &[][..]
    };
    Ok(Value::string(JsString::from_utf16_units(
        slice,
        ctx.heap_mut(),
    )?))
}

fn impl_trim(
    ctx: &mut NativeCtx<'_>,
    receiver: &Value,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    trim_impl(ctx, receiver, args, TrimSide::Both)
}

/// §B.2.3.1 `CreateHTML(string, tag, attribute, value)`.
///
/// Wraps the receiver string in an HTML tag, optionally with a
/// single `attribute="value"` pair (double-quoted, `"` in the value
/// escaped to `&quot;`). Implements the foundation of the
/// `String.prototype.{anchor, big, blink, bold, fixed, fontcolor,
/// fontsize, italics, link, small, strike, sub, sup}` AnnexB shims.
fn create_html(
    ctx: &mut NativeCtx<'_>,
    receiver: &Value,
    args: ValueWindow<'_>,
    tag: &str,
    attribute: Option<&str>,
) -> Result<Value, NativeError> {
    let recv = receiver_string(ctx, receiver)?;
    let body = recv.to_lossy_string(ctx.heap_mut());
    let mut out = String::with_capacity(body.len() + tag.len() * 2 + 5);
    out.push('<');
    out.push_str(tag);
    if let Some(attr) = attribute {
        let raw = if let Some(arg) = args.first() {
            if arg.is_undefined() {
                "undefined".to_string()
            } else if let Some(s) = arg.as_string(ctx.heap_mut()) {
                s.to_lossy_string(ctx.heap_mut())
            } else {
                arg.display_string(ctx.heap())
            }
        } else {
            "undefined".to_string()
        };
        let escaped = raw.replace('"', "&quot;");
        out.push(' ');
        out.push_str(attr);
        out.push('=');
        out.push('"');
        out.push_str(&escaped);
        out.push('"');
    }
    out.push('>');
    out.push_str(&body);
    out.push_str("</");
    out.push_str(tag);
    out.push('>');
    Ok(Value::string(JsString::from_str(&out, ctx.heap_mut())?))
}

/// §B.2.3.1 `String.prototype.substr(start, length)`.
///
/// 1. Let `O` be `? RequireObjectCoercible(this)`.
/// 2. Let `S` be `? ToString(O)`.
/// 3. Let `size` be the length of `S`.
/// 4. Let `intStart` be `? ToIntegerOrInfinity(start)`. If `-∞`,
///    clamp to 0; if negative, clamp to `max(size + intStart, 0)`;
///    else clamp to `min(intStart, size)`.
/// 5. If `length` is undefined → `intLength = size`; else
///    `intLength = ? ToIntegerOrInfinity(length)` and clamp to
///    `min(max(intLength, 0), size - intStart)`.
/// 6. If `intLength <= 0` return the empty string.
/// 7. Return the substring of `S` from `intStart` of length `intLength`.
///
/// # See also
/// - <https://tc39.es/ecma262/#sec-string.prototype.substr>
///
/// §22.1.3.10 `String.prototype.isWellFormed()`. Returns `true` if
/// every surrogate code unit is part of a valid pair.
fn impl_is_well_formed(
    ctx: &mut NativeCtx<'_>,
    receiver: &Value,
    _args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    let recv = receiver_string(ctx, receiver)?;
    let units = recv.to_utf16_vec(ctx.heap_mut());
    let mut i = 0;
    while i < units.len() {
        let u = units[i];
        if (0xD800..=0xDBFF).contains(&u) {
            if i + 1 >= units.len() || !(0xDC00..=0xDFFF).contains(&units[i + 1]) {
                return Ok(Value::boolean(false));
            }
            i += 2;
        } else if (0xDC00..=0xDFFF).contains(&u) {
            return Ok(Value::boolean(false));
        } else {
            i += 1;
        }
    }
    Ok(Value::boolean(true))
}

/// §22.1.3.11 `String.prototype.toWellFormed()`. Replaces every
/// unpaired surrogate with `U+FFFD` (REPLACEMENT CHARACTER).
fn impl_to_well_formed(
    ctx: &mut NativeCtx<'_>,
    receiver: &Value,
    _args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    let recv = receiver_string(ctx, receiver)?;
    let units = recv.to_utf16_vec(ctx.heap_mut());
    let mut out: Vec<u16> = Vec::with_capacity(units.len());
    let mut i = 0;
    while i < units.len() {
        let u = units[i];
        if (0xD800..=0xDBFF).contains(&u) {
            if i + 1 < units.len() && (0xDC00..=0xDFFF).contains(&units[i + 1]) {
                out.push(u);
                out.push(units[i + 1]);
                i += 2;
                continue;
            }
            out.push(0xFFFD);
        } else if (0xDC00..=0xDFFF).contains(&u) {
            out.push(0xFFFD);
        } else {
            out.push(u);
        }
        i += 1;
    }
    Ok(Value::string(JsString::from_utf16_units(
        &out,
        ctx.heap_mut(),
    )?))
}

fn impl_substr(
    ctx: &mut NativeCtx<'_>,
    receiver: &Value,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    let recv = receiver_string(ctx, receiver)?;
    let size = recv.len() as i64;
    let raw_start = arg_int_or(ctx, args, 0, 0)?;
    let int_start = if raw_start == i64::MIN {
        0
    } else if raw_start < 0 {
        std::cmp::max(size + raw_start, 0)
    } else {
        std::cmp::min(raw_start, size)
    };
    let int_length = match args.get(1) {
        None => size,
        Some(v) if v.is_undefined() => size,
        Some(_) => {
            let raw = arg_int_or(ctx, args, 1, 0)?;
            std::cmp::min(std::cmp::max(raw, 0), size - int_start)
        }
    };
    if int_length <= 0 {
        return Ok(Value::string(JsString::empty(ctx.heap_mut())?));
    }
    Ok(Value::string(recv.slice(
        int_start as u32,
        int_length as u32,
        ctx.heap_mut(),
    )?))
}

fn impl_anchor(
    ctx: &mut NativeCtx<'_>,
    receiver: &Value,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    create_html(ctx, receiver, args, "a", Some("name"))
}
fn impl_big(
    ctx: &mut NativeCtx<'_>,
    receiver: &Value,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    create_html(ctx, receiver, args, "big", None)
}
fn impl_blink(
    ctx: &mut NativeCtx<'_>,
    receiver: &Value,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    create_html(ctx, receiver, args, "blink", None)
}
fn impl_bold(
    ctx: &mut NativeCtx<'_>,
    receiver: &Value,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    create_html(ctx, receiver, args, "b", None)
}
fn impl_fixed(
    ctx: &mut NativeCtx<'_>,
    receiver: &Value,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    create_html(ctx, receiver, args, "tt", None)
}
fn impl_fontcolor(
    ctx: &mut NativeCtx<'_>,
    receiver: &Value,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    create_html(ctx, receiver, args, "font", Some("color"))
}
fn impl_fontsize(
    ctx: &mut NativeCtx<'_>,
    receiver: &Value,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    create_html(ctx, receiver, args, "font", Some("size"))
}
fn impl_italics(
    ctx: &mut NativeCtx<'_>,
    receiver: &Value,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    create_html(ctx, receiver, args, "i", None)
}
fn impl_link(
    ctx: &mut NativeCtx<'_>,
    receiver: &Value,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    create_html(ctx, receiver, args, "a", Some("href"))
}
fn impl_small(
    ctx: &mut NativeCtx<'_>,
    receiver: &Value,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    create_html(ctx, receiver, args, "small", None)
}
fn impl_strike(
    ctx: &mut NativeCtx<'_>,
    receiver: &Value,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    create_html(ctx, receiver, args, "strike", None)
}
fn impl_sub(
    ctx: &mut NativeCtx<'_>,
    receiver: &Value,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    create_html(ctx, receiver, args, "sub", None)
}
fn impl_sup(
    ctx: &mut NativeCtx<'_>,
    receiver: &Value,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    create_html(ctx, receiver, args, "sup", None)
}

fn impl_trim_start(
    ctx: &mut NativeCtx<'_>,
    receiver: &Value,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    trim_impl(ctx, receiver, args, TrimSide::Start)
}

fn impl_trim_end(
    ctx: &mut NativeCtx<'_>,
    receiver: &Value,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    trim_impl(ctx, receiver, args, TrimSide::End)
}

fn impl_at(
    ctx: &mut NativeCtx<'_>,
    receiver: &Value,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    let recv = receiver_string(ctx, receiver)?;
    let raw = arg_int_or(ctx, args, 0, 0)?;
    let len = recv.len() as i64;
    let idx = if raw < 0 {
        raw.saturating_add(len)
    } else {
        raw
    };
    if idx < 0 || idx >= len {
        return Ok(Value::undefined());
    }
    let unit = recv
        .char_code_at(idx as u32, ctx.heap_mut())
        .expect("index in range yields a code unit");
    Ok(Value::string(JsString::from_utf16_units(
        &[unit],
        ctx.heap_mut(),
    )?))
}

fn impl_code_point_at(
    ctx: &mut NativeCtx<'_>,
    receiver: &Value,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    let recv = receiver_string(ctx, receiver)?;
    let raw = arg_int_or(ctx, args, 0, 0)?;
    let len = recv.len() as i64;
    if raw < 0 || raw >= len {
        return Ok(Value::undefined());
    }
    let idx = raw as u32;
    let cu1 = recv
        .char_code_at(idx, ctx.heap_mut())
        .expect("index in range");
    if (0xD800..=0xDBFF).contains(&cu1) && (idx + 1) < len as u32 {
        let cu2 = recv
            .char_code_at(idx + 1, ctx.heap_mut())
            .expect("idx+1 in range");
        if (0xDC00..=0xDFFF).contains(&cu2) {
            let cp = 0x10000u32 + ((u32::from(cu1) - 0xD800) << 10) + (u32::from(cu2) - 0xDC00);
            return Ok(Value::number(NumberValue::from_i32(cp as i32)));
        }
    }
    Ok(Value::number(NumberValue::from_i32(i32::from(cu1))))
}

/// Decode a UTF-16 unit slice to its code-point sequence. A lone
/// surrogate is preserved as its own scalar value so case mapping
/// round-trips it unchanged (§22.1.3.26 operates on code points).
fn decode_code_points(units: &[u16]) -> Vec<u32> {
    let mut cps = Vec::with_capacity(units.len());
    let mut i = 0;
    while i < units.len() {
        let u = units[i];
        if (0xD800..=0xDBFF).contains(&u)
            && let Some(&low) = units.get(i + 1)
            && (0xDC00..=0xDFFF).contains(&low)
        {
            let cp = 0x10000 + (((u as u32) - 0xD800) << 10) + ((low as u32) - 0xDC00);
            cps.push(cp);
            i += 2;
        } else {
            cps.push(u as u32);
            i += 1;
        }
    }
    cps
}

fn push_char_utf16(out: &mut Vec<u16>, ch: char) {
    let mut buf = [0u16; 2];
    out.extend_from_slice(ch.encode_utf16(&mut buf));
}

fn push_code_point_utf16(out: &mut Vec<u16>, cp: u32) {
    if let Some(ch) = char::from_u32(cp) {
        push_char_utf16(out, ch);
    } else {
        out.push(cp as u16);
    }
}

/// §11.4 Cased — a letter that has a case. Approximated by the
/// Uppercase / Lowercase derived properties exposed by `char`,
/// which covers the cased scalars the case-mapping tests exercise
/// (Latin, Greek, supplementary-plane mathematical letters).
fn is_cased(cp: u32) -> bool {
    char::from_u32(cp).is_some_and(|c| c.is_uppercase() || c.is_lowercase())
}

/// §11.4 Case_Ignorable — characters skipped over when testing the
/// Final_Sigma context: combining marks, format characters, modifier
/// letters/symbols, and the MidLetter/Single_Quote punctuation set.
fn is_case_ignorable(cp: u32) -> bool {
    matches!(cp,
        0x0027 | 0x002E | 0x003A | 0x00AD | 0x00B7 | 0x058A | 0x0387
        | 0x05F4 | 0x2018 | 0x2019 | 0x2024 | 0x2027 | 0x2060..=0x2064
        | 0xFE52 | 0xFE55 | 0xFF07 | 0xFF0E | 0xFF1A | 0x180E
        | 0x200B..=0x200F | 0x202A..=0x202E | 0xFEFF
        | 0x0300..=0x036F | 0x0483..=0x0489 | 0x0591..=0x05BD
        | 0x0610..=0x061A | 0x064B..=0x065F | 0x0670
        | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF | 0x20D0..=0x20FF
        | 0xFE00..=0xFE0F | 0xFE20..=0xFE2F
        // Supplementary-plane non-spacing marks (musical / variation).
        | 0x1D167..=0x1D169 | 0x1D17B..=0x1D182 | 0x1D185..=0x1D18B
        | 0x1D1AA..=0x1D1AD | 0x1D242..=0x1D244 | 0xE0100..=0xE01EF
    ) || char::from_u32(cp).is_some_and(|c| {
        // Lm (modifier letter) heuristic via the common ranges.
        matches!(c as u32, 0x02B0..=0x02FF | 0x1D2C..=0x1D6A | 0x1DA0..=0x1DBF)
    })
}

/// §22.1.3.26 Final_Sigma context: the GREEK CAPITAL LETTER SIGMA at
/// `idx` is preceded by a cased scalar and not followed by one,
/// skipping Case_Ignorable scalars in both directions.
fn sigma_is_final(cps: &[u32], idx: usize) -> bool {
    let before = (0..idx).rev().find(|&j| !is_case_ignorable(cps[j]));
    let preceded = before.is_some_and(|j| is_cased(cps[j]));
    let after = ((idx + 1)..cps.len()).find(|&j| !is_case_ignorable(cps[j]));
    let followed = after.is_some_and(|j| is_cased(cps[j]));
    preceded && !followed
}

fn combining_class_for_locale_case(cp: u32) -> u8 {
    match cp {
        0x0300 | 0x0301 | 0x0303 | 0x0307 | 0x1D185 => 230,
        0x0323 | 0x0325 | 0x101FD => 220,
        _ => 0,
    }
}

fn has_turkic_dot_above_after_i(cps: &[u32], idx: usize) -> bool {
    for &cp in cps.iter().skip(idx + 1) {
        if cp == 0x0307 {
            return true;
        }
        match combining_class_for_locale_case(cp) {
            0 | 230 => return false,
            _ => {}
        }
    }
    false
}

fn turkic_dot_above_is_after_i(cps: &[u32], idx: usize) -> bool {
    for &cp in cps[..idx].iter().rev() {
        if cp == 0x0049 {
            return true;
        }
        match combining_class_for_locale_case(cp) {
            0 | 230 => return false,
            _ => {}
        }
    }
    false
}

fn has_more_above(cps: &[u32], idx: usize) -> bool {
    for &cp in cps.iter().skip(idx + 1) {
        match combining_class_for_locale_case(cp) {
            230 => return true,
            0 => return false,
            _ => {}
        }
    }
    false
}

fn is_soft_dotted(cp: u32) -> bool {
    matches!(
        cp,
        0x0069
            | 0x006A
            | 0x012F
            | 0x0249
            | 0x0268
            | 0x029D
            | 0x02B2
            | 0x03F3
            | 0x0456
            | 0x0458
            | 0x1D62
            | 0x1D96
            | 0x1DA4
            | 0x1DA8
            | 0x1E2D
            | 0x1ECB
            | 0x2071
            | 0x2148
            | 0x2149
            | 0x2C7C
            | 0x1D422..=0x1D423
            | 0x1D456..=0x1D457
            | 0x1D48A..=0x1D48B
            | 0x1D4BE..=0x1D4BF
            | 0x1D4F2..=0x1D4F3
            | 0x1D526..=0x1D527
            | 0x1D55A..=0x1D55B
            | 0x1D58E..=0x1D58F
            | 0x1D5C2..=0x1D5C3
            | 0x1D5F6..=0x1D5F7
            | 0x1D62A..=0x1D62B
            | 0x1D65E..=0x1D65F
            | 0x1D692..=0x1D693
    )
}

fn dot_above_is_after_soft_dotted(cps: &[u32], idx: usize) -> bool {
    for &cp in cps[..idx].iter().rev() {
        if is_soft_dotted(cp) {
            return true;
        }
        match combining_class_for_locale_case(cp) {
            0 | 230 => return false,
            _ => {}
        }
    }
    false
}

fn push_default_case_mapping(out: &mut Vec<u16>, cps: &[u32], idx: usize, upper: bool) {
    let cp = cps[idx];
    let Some(ch) = char::from_u32(cp) else {
        out.push(cp as u16);
        return;
    };
    if !upper && cp == 0x03A3 {
        out.push(if sigma_is_final(cps, idx) {
            0x03C2
        } else {
            0x03C3
        });
        return;
    }
    if upper {
        ch.to_uppercase().for_each(|m| push_char_utf16(out, m));
    } else {
        ch.to_lowercase().for_each(|m| push_char_utf16(out, m));
    }
}

/// §22.1.3.{26,28} `toUnicodeLowercase` / `toUnicodeUppercase` over
/// code points via the Unicode default case mappings (`char`'s
/// `to_lowercase` / `to_uppercase`, which include the unconditional
/// SpecialCasing 1→N expansions such as `ß`→`SS`), plus the
/// conditional Final_Sigma lowercase rule.
fn unicode_case_map(units: &[u16], upper: bool) -> Vec<u16> {
    let cps = decode_code_points(units);
    let mut out: Vec<u16> = Vec::with_capacity(units.len());
    for i in 0..cps.len() {
        push_default_case_mapping(&mut out, &cps, i, upper);
    }
    out
}

fn locale_language_tag(
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Option<String>, NativeError> {
    let locales = args.first().copied().unwrap_or_else(Value::undefined);
    let requested = crate::intl::supported::canonicalize_locale_list(ctx, locales)?;
    Ok(requested
        .first()
        .and_then(|locale| locale.split('-').next())
        .map(str::to_ascii_lowercase))
}

fn locale_case_map(units: &[u16], upper: bool, language: Option<&str>) -> Vec<u16> {
    let turkic = matches!(language, Some("tr" | "az"));
    let lithuanian = matches!(language, Some("lt"));
    if !turkic && !lithuanian {
        return unicode_case_map(units, upper);
    }

    let cps = decode_code_points(units);
    let mut out = Vec::with_capacity(units.len());
    for (i, &cp) in cps.iter().enumerate() {
        if turkic {
            if upper {
                match cp {
                    0x0069 => {
                        out.push(0x0130);
                        continue;
                    }
                    0x0131 => {
                        out.push(0x0049);
                        continue;
                    }
                    _ => {}
                }
            } else {
                if cp == 0x0307 && turkic_dot_above_is_after_i(&cps, i) {
                    continue;
                }
                if cp == 0x0130 {
                    out.push(0x0069);
                    continue;
                }
                if cp == 0x0049 {
                    out.push(if has_turkic_dot_above_after_i(&cps, i) {
                        0x0069
                    } else {
                        0x0131
                    });
                    continue;
                }
            }
        }

        if lithuanian {
            if upper {
                if cp == 0x0307 && dot_above_is_after_soft_dotted(&cps, i) {
                    continue;
                }
            } else {
                match cp {
                    0x0049 | 0x004A | 0x012E if has_more_above(&cps, i) => {
                        push_default_case_mapping(&mut out, &cps, i, false);
                        out.push(0x0307);
                        continue;
                    }
                    0x00CC => {
                        out.extend_from_slice(&[0x0069, 0x0307, 0x0300]);
                        continue;
                    }
                    0x00CD => {
                        out.extend_from_slice(&[0x0069, 0x0307, 0x0301]);
                        continue;
                    }
                    0x0128 => {
                        out.extend_from_slice(&[0x0069, 0x0307, 0x0303]);
                        continue;
                    }
                    _ => {}
                }
            }
        }

        if char::from_u32(cp).is_some() {
            push_default_case_mapping(&mut out, &cps, i, upper);
        } else {
            push_code_point_utf16(&mut out, cp);
        }
    }
    out
}

/// Case-mapped bytes for an ASCII-only Latin-1 body, or `None` when the
/// receiver is a rope, a wide body, or carries any byte above `0x7F`.
///
/// No code point below `0x80` has a SpecialCasing 1→N expansion or a
/// conditional rule, and every ASCII mapping lands back in ASCII, so the
/// byte-wise map is the full Unicode result. Skips the widen, the code-point
/// decode, and the mapping-table walk.
fn ascii_case_mapped_bytes(
    recv: JsString,
    upper: bool,
    heap: &otter_gc::GcHeap,
) -> Option<Vec<u8>> {
    recv.with_latin1(heap, |bytes| {
        bytes.is_ascii().then(|| {
            if upper {
                bytes.to_ascii_uppercase()
            } else {
                bytes.to_ascii_lowercase()
            }
        })
    })?
}

fn impl_to_lower_case(
    ctx: &mut NativeCtx<'_>,
    receiver: &Value,
    _args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    let recv = receiver_string(ctx, receiver)?;
    if let Some(bytes) = ascii_case_mapped_bytes(recv, false, ctx.heap()) {
        return Ok(Value::string(JsString::from_latin1(
            &bytes,
            ctx.heap_mut(),
        )?));
    }
    let units = recv.to_utf16_vec(ctx.heap_mut());
    let lowered = unicode_case_map(&units, false);
    Ok(Value::string(JsString::from_utf16_units(
        &lowered,
        ctx.heap_mut(),
    )?))
}

fn impl_to_upper_case(
    ctx: &mut NativeCtx<'_>,
    receiver: &Value,
    _args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    let recv = receiver_string(ctx, receiver)?;
    if let Some(bytes) = ascii_case_mapped_bytes(recv, true, ctx.heap()) {
        return Ok(Value::string(JsString::from_latin1(
            &bytes,
            ctx.heap_mut(),
        )?));
    }
    let units = recv.to_utf16_vec(ctx.heap_mut());
    let upper = unicode_case_map(&units, true);
    Ok(Value::string(JsString::from_utf16_units(
        &upper,
        ctx.heap_mut(),
    )?))
}

fn impl_to_locale_lower_case(
    ctx: &mut NativeCtx<'_>,
    receiver: &Value,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    let recv = receiver_string(ctx, receiver)?;
    let language = locale_language_tag(ctx, args)?;
    let units = recv.to_utf16_vec(ctx.heap_mut());
    let lowered = locale_case_map(&units, false, language.as_deref());
    Ok(Value::string(JsString::from_utf16_units(
        &lowered,
        ctx.heap_mut(),
    )?))
}

fn impl_to_locale_upper_case(
    ctx: &mut NativeCtx<'_>,
    receiver: &Value,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    let recv = receiver_string(ctx, receiver)?;
    let language = locale_language_tag(ctx, args)?;
    let units = recv.to_utf16_vec(ctx.heap_mut());
    let upper = locale_case_map(&units, true, language.as_deref());
    Ok(Value::string(JsString::from_utf16_units(
        &upper,
        ctx.heap_mut(),
    )?))
}

/// `? Get(value, key)` honouring accessor getters; used for the
/// `@@`-symbol method probe and `flags` read.
fn get_value(
    ctx: &mut NativeCtx<'_>,
    value: Value,
    key: &VmPropertyKey,
    name: &'static str,
) -> Result<Value, NativeError> {
    let exec = ctx
        .execution_context()
        .cloned()
        .ok_or_else(|| type_error(name, "missing execution context"))?;
    ctx.scope(|mut scope| {
        let receiver = scope.value(value);
        let receiver_value = scope.raw(receiver);
        let outcome = scope.with_turn_parts(|interp, stack| {
            interp.ordinary_get_value(stack, Some(&exec), receiver_value, receiver_value, key, 0)
        });
        let outcome = match outcome {
            Ok(outcome) => outcome,
            Err(error) => return Err(error.into_native(scope.context().interp_mut(), name)),
        };
        let result = match outcome {
            VmGetOutcome::Value(value) => value,
            VmGetOutcome::InvokeGetter { getter } => {
                let getter = scope.value(getter);
                let getter_value = scope.raw(getter);
                let receiver_value = scope.raw(receiver);
                let result = scope.with_turn_parts(|interp, stack| {
                    interp.run_callable_sync_rooted(
                        stack,
                        Some(&exec),
                        &getter_value,
                        receiver_value,
                        SmallVec::new(),
                    )
                });
                match result {
                    Ok(value) => value,
                    Err(error) => {
                        return Err(crate::CommittedValueError::completed_call(error)
                            .into_native(scope.context().interp_mut(), name));
                    }
                }
            }
        };
        let result = scope.value(result);
        Ok(scope.finish(result))
    })
}

/// §7.3.11 GetMethod for a well-known symbol: returns `None` when the
/// property is `undefined`/`null`, errors when present but not
/// callable.
fn get_symbol_method(
    ctx: &mut NativeCtx<'_>,
    value: Value,
    wk: WellKnown,
    name: &'static str,
) -> Result<Option<Value>, NativeError> {
    let sym = ctx.interp_mut().well_known_symbols().get(wk);
    let method = get_value(ctx, value, &VmPropertyKey::Symbol(sym), name)?;
    if method.is_nullish() {
        return Ok(None);
    }
    if !method.is_callable() {
        return Err(type_error(name, "method is not callable"));
    }
    Ok(Some(method))
}

/// §7.2.8 IsRegExp — `@@match` (if defined) decides; otherwise the
/// native `[[RegExpMatcher]]` brand.
fn is_reg_exp(
    ctx: &mut NativeCtx<'_>,
    value: Value,
    name: &'static str,
) -> Result<bool, NativeError> {
    ctx.scope(|mut scope| {
        let value = scope.value(value);
        if !scope.raw(value).is_object_type() {
            return Ok(false);
        }
        let sym = scope
            .context()
            .interp_mut()
            .well_known_symbols()
            .get(WellKnown::Match);
        let current_value = scope.raw(value);
        let matcher = get_value(
            scope.context(),
            current_value,
            &VmPropertyKey::Symbol(sym),
            name,
        )?;
        let matcher = scope.value(matcher);
        let matcher_value = scope.raw(matcher);
        if !matcher_value.is_undefined() {
            return Ok(matcher_value.to_boolean(scope.context().heap()));
        }
        Ok(scope.raw(value).as_regexp().is_some())
    })
}

/// Coerce a single value with the §7.1.17 `ToString` ladder (user
/// `toString` / `valueOf` / `@@toPrimitive` observable; objects route
/// through ToPrimitive). User exceptions propagate verbatim.
fn value_to_string(
    ctx: &mut NativeCtx<'_>,
    value: Value,
    name: &'static str,
) -> Result<JsString, NativeError> {
    if let Some(s) = value.as_string(ctx.heap()) {
        return Ok(s);
    }
    let exec = ctx
        .execution_context()
        .cloned()
        .ok_or_else(|| type_error(name, "missing execution context"))?;
    let string = ctx.with_turn_parts(|interp, stack| {
        crate::coerce::to_js_string_or_throw(interp, stack, &exec, &value)
    });
    string.map_err(|error| error.into_native(ctx.interp_mut(), name))
}

/// §22.1.3.17.1 GetSubstitution over UTF-16 units for a string-search
/// replace (no capture groups, so `$n` / `$<name>` stay literal).
/// Honours `$$`, `$&`, `` $` ``, and `$'`.
fn get_substitution(
    matched: &[u16],
    string: &[u16],
    position: usize,
    template: &[u16],
) -> Vec<u16> {
    let mut out: Vec<u16> = Vec::with_capacity(template.len());
    let mut i = 0;
    while i < template.len() {
        let c = template[i];
        if c != b'$' as u16 || i + 1 >= template.len() {
            out.push(c);
            i += 1;
            continue;
        }
        match template[i + 1] {
            0x24 => {
                out.push(0x24);
                i += 2;
            } // $$
            0x26 => {
                out.extend_from_slice(matched);
                i += 2;
            } // $&
            0x60 => {
                out.extend_from_slice(&string[..position.min(string.len())]);
                i += 2;
            } // $`
            0x27 => {
                let tail = (position + matched.len()).min(string.len());
                out.extend_from_slice(&string[tail..]);
                i += 2;
            } // $'
            _ => {
                out.push(c);
                i += 1;
            } // literal `$`
        }
    }
    out
}

/// §22.1.3.19 `String.prototype.replace` / §22.1.3.20 `replaceAll`,
/// full spec ladder: `@@replace` dispatch, `ToString` coercion of
/// receiver / searchValue, functional and `$`-template substitution.
fn string_replace_spec(
    replace_all: bool,
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    let name: &'static str = if replace_all { "replaceAll" } else { "replace" };
    // A string subject, a pristine RegExp and a string template: the
    // built-in `@@replace` core, before any handle scope exists.
    let this_value = *ctx.this_value();
    let search_value = args.first().copied().unwrap_or(Value::undefined());
    let template_value = args.get(1).copied().unwrap_or(Value::undefined());
    if this_value.is_string()
        && template_value.is_string()
        && search_value
            .as_regexp()
            .is_some_and(|regexp| !replace_all || regexp.flags(ctx.heap()).global)
        && ctx.interp_mut().is_pristine_regexp_proved(search_value)
        && let Some(result) = crate::regexp_fast::replace_direct(
            ctx.interp_mut(),
            search_value,
            this_value,
            template_value,
        )
    {
        let interp = ctx.interp_mut();
        return result
            .map_err(|error| crate::native_function::vm_to_native_error(interp, error, name));
    }
    ctx.scope(|mut scope| {
        let this = scope.this();
        if scope.raw(this).is_nullish() {
            return Err(type_error(name, "called on null or undefined"));
        }
        let search = scope.argument(args, 0);
        let replace_value = scope.argument(args, 1);

        // §22.1.3.19 step 2 — only an Object searchValue is probed for
        // `@@replace`; a primitive never has its `@@replace` accessed.
        if scope.raw(search).is_object_type() {
            // A pristine RegExp's `IsRegExp`, `flags` and `@@replace` reads
            // run no code; with a string subject and a string or callable
            // replacement its `@@replace` is exactly the match-and-splice
            // core, entered without the method call.
            let search_value = scope.raw(search);
            if let Some(regexp) = search_value.as_regexp()
                && scope
                    .context()
                    .interp_mut()
                    .is_pristine_regexp(search_value)
            {
                let flags = regexp.flags(scope.context().heap());
                if replace_all && !flags.global {
                    return Err(type_error(
                        name,
                        "replaceAll must be called with a global RegExp",
                    ));
                }
                let (this_value, replacement) = (scope.raw(this), scope.raw(replace_value));
                let functional = scope.is_callable(replace_value);
                if this_value.is_string()
                    && !flags.sticky
                    && (functional || replacement.is_string())
                {
                    let result = crate::regexp_fast::replace(
                        scope.context(),
                        search_value,
                        this_value,
                        replacement,
                        functional,
                    )?;
                    let result = scope.value(result);
                    return Ok(scope.finish(result));
                }
            }
            if replace_all {
                let search_value = scope.raw(search);
                if is_reg_exp(scope.context(), search_value, name)? {
                    let search_value = scope.raw(search);
                    let flags_value = get_value(
                        scope.context(),
                        search_value,
                        &VmPropertyKey::String("flags"),
                        name,
                    )?;
                    let flags = scope.value(flags_value);
                    if scope.raw(flags).is_nullish() {
                        return Err(type_error(name, "flags is null or undefined"));
                    }
                    let flags_value = scope.raw(flags);
                    let flags_str = value_to_string(scope.context(), flags_value, name)?;
                    if !flags_str
                        .to_lossy_string(scope.context().heap())
                        .contains('g')
                    {
                        return Err(type_error(
                            name,
                            "replaceAll must be called with a global RegExp",
                        ));
                    }
                }
            }
            // A pristine RegExp's `@@replace` is the built-in, and reading
            // it runs no code: call its body without the lookup and the call.
            let search_value = scope.raw(search);
            if search_value.as_regexp().is_some()
                && scope
                    .context()
                    .interp_mut()
                    .is_pristine_regexp(search_value)
            {
                let call_args = [scope.raw(this), scope.raw(replace_value)];
                let search_value = scope.raw(search);
                let result = crate::regexp_prototype::regexp_symbol_replace(
                    scope.context(),
                    search_value,
                    ValueWindow::from(&call_args),
                )?;
                let result = scope.value(result);
                return Ok(scope.finish(result));
            }
            let search_value = scope.raw(search);
            if let Some(method_value) =
                get_symbol_method(scope.context(), search_value, WellKnown::Replace, name)?
            {
                let method = scope.value(method_value);
                let result = match scope.call_vm(method, search, &[this, replace_value]) {
                    Ok(value) => value,
                    Err(error) => {
                        return Err(crate::CommittedValueError::completed_call(error)
                            .into_native(scope.context().interp_mut(), name));
                    }
                };
                return Ok(scope.finish(result));
            }
        }

        // String search path. Keep every GC value in the scope; the UTF-16
        // copies are deliberately owned because they span repeated callback
        // re-entry and form the output builder's stable source.
        let this_value = scope.raw(this);
        let string_value = Value::string(value_to_string(scope.context(), this_value, name)?);
        let string = scope.value(string_value);
        let search_value = scope.raw(search);
        let search_string_value =
            Value::string(value_to_string(scope.context(), search_value, name)?);
        let search_string = scope.value(search_string_value);
        let functional = scope.is_callable(replace_value);
        let replace_template = if functional {
            None
        } else {
            let replace_value = scope.raw(replace_value);
            let template = Value::string(value_to_string(scope.context(), replace_value, name)?);
            Some(scope.value(template))
        };

        let string_units = scope
            .raw(string)
            .as_string(scope.context().heap())
            .expect("ToString result")
            .to_utf16_vec(scope.context().heap());
        let search_units = scope
            .raw(search_string)
            .as_string(scope.context().heap())
            .expect("ToString result")
            .to_utf16_vec(scope.context().heap());
        let template_units = replace_template.map(|template| {
            scope
                .raw(template)
                .as_string(scope.context().heap())
                .expect("ToString result")
                .to_utf16_vec(scope.context().heap())
        });

        let search_len = search_units.len();
        let mut out: Vec<u16> = Vec::with_capacity(string_units.len());
        let mut cursor = 0usize;
        let mut position = find_substr(&string_units, &search_units, 0);
        while let Some(pos) = position {
            out.extend_from_slice(&string_units[cursor..pos]);
            let replacement = if functional {
                scope.scope(|mut callback_scope| {
                    let matched = JsString::from_utf16_units(
                        &search_units,
                        callback_scope.context().heap_mut(),
                    )?;
                    let matched = callback_scope.value(Value::string(matched));
                    let position = callback_scope.value(Value::number_f64(pos as f64));
                    let undefined = callback_scope.value(Value::undefined());
                    let result = match callback_scope.call_vm(
                        replace_value,
                        undefined,
                        &[matched, position, string],
                    ) {
                        Ok(value) => value,
                        Err(error) => {
                            return Err(crate::CommittedValueError::completed_call(error)
                                .into_native(callback_scope.context().interp_mut(), name));
                        }
                    };
                    let result_value = callback_scope.raw(result);
                    let replacement =
                        value_to_string(callback_scope.context(), result_value, name)?;
                    Ok::<Vec<u16>, NativeError>(
                        replacement.to_utf16_vec(callback_scope.context().heap()),
                    )
                })?
            } else {
                get_substitution(
                    &search_units,
                    &string_units,
                    pos,
                    template_units
                        .as_ref()
                        .expect("non-functional has template"),
                )
            };
            out.extend_from_slice(&replacement);
            cursor = pos + search_len;
            if !replace_all {
                break;
            }
            // Advance by at least one unit for an empty search string so an
            // empty match cannot loop forever.
            let next_from = if search_len == 0 { pos + 1 } else { cursor };
            if next_from > string_units.len() {
                break;
            }
            if search_len == 0 && pos < string_units.len() {
                out.push(string_units[pos]);
                cursor = next_from;
            }
            position = find_substr(&string_units, &search_units, next_from);
        }
        out.extend_from_slice(&string_units[cursor.min(string_units.len())..]);
        let result = JsString::from_utf16_units(&out, scope.context().heap_mut())?;
        let result = scope.value(Value::string(result));
        Ok(scope.finish(result))
    })
}

fn impl_replace(
    ctx: &mut NativeCtx<'_>,
    receiver: &Value,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    let recv = receiver_string(ctx, receiver)?;
    let recv_units = recv.to_utf16_vec(ctx.heap());
    if args.first().and_then(|v| v.as_regexp()).is_some() {
        let replacement = arg_to_string(ctx, args, 1)?;
        let replacement_units = replacement.to_utf16_vec(ctx.heap_mut());
        let re = args
            .first()
            .and_then(|value| value.as_regexp())
            .ok_or_else(|| type_error("String.prototype.replace", "RegExp root was lost"))?;
        return regex_replace(ctx, &recv_units, &re, &replacement_units);
    }
    let needle = arg_to_string(ctx, args, 0)?;
    let needle_units = needle.to_utf16_vec(ctx.heap());
    let replacement = arg_to_string(ctx, args, 1)?;
    let replacement_units = replacement.to_utf16_vec(ctx.heap());

    if needle_units.is_empty() {
        let mut buf = Vec::with_capacity(recv_units.len() + replacement_units.len());
        buf.extend_from_slice(&replacement_units);
        buf.extend_from_slice(&recv_units);
        return Ok(Value::string(JsString::from_utf16_units(
            &buf,
            ctx.heap_mut(),
        )?));
    }
    let pos = match find_substr(&recv_units, &needle_units, 0) {
        Some(p) => p,
        None => {
            return Ok(Value::string(JsString::from_utf16_units(
                &recv_units,
                ctx.heap_mut(),
            )?));
        }
    };
    let mut buf =
        Vec::with_capacity(recv_units.len() - needle_units.len() + replacement_units.len());
    buf.extend_from_slice(&recv_units[..pos]);
    buf.extend_from_slice(&replacement_units);
    buf.extend_from_slice(&recv_units[pos + needle_units.len()..]);
    Ok(Value::string(JsString::from_utf16_units(
        &buf,
        ctx.heap_mut(),
    )?))
}

fn impl_replace_all(
    ctx: &mut NativeCtx<'_>,
    receiver: &Value,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    let recv = receiver_string(ctx, receiver)?;
    let recv_units = recv.to_utf16_vec(ctx.heap());
    if args.first().and_then(|v| v.as_regexp()).is_some() {
        // Spec: `replaceAll` requires the `g` flag for regex args.
        if !args
            .first()
            .and_then(|value| value.as_regexp())
            .expect("checked RegExp argument")
            .flags(ctx.heap())
            .global
        {
            return Err(type_error(
                "String.prototype",
                "must be a global regular expression",
            ));
        }
        let replacement = arg_to_string(ctx, args, 1)?;
        let replacement_units = replacement.to_utf16_vec(ctx.heap_mut());
        let re = args
            .first()
            .and_then(|value| value.as_regexp())
            .ok_or_else(|| type_error("String.prototype.replaceAll", "RegExp root was lost"))?;
        return regex_replace(ctx, &recv_units, &re, &replacement_units);
    }
    let needle = arg_to_string(ctx, args, 0)?;
    let needle_units = needle.to_utf16_vec(ctx.heap());
    let replacement = arg_to_string(ctx, args, 1)?;
    let replacement_units = replacement.to_utf16_vec(ctx.heap());

    if needle_units.is_empty() {
        // Spec: insert replacement before each unit and at the end.
        let mut buf =
            Vec::with_capacity(recv_units.len() + replacement_units.len() * (recv_units.len() + 1));
        for &u in &recv_units {
            buf.extend_from_slice(&replacement_units);
            buf.push(u);
        }
        buf.extend_from_slice(&replacement_units);
        return Ok(Value::string(JsString::from_utf16_units(
            &buf,
            ctx.heap_mut(),
        )?));
    }
    if recv_units.len() < needle_units.len() {
        return Ok(Value::string(JsString::from_utf16_units(
            &recv_units,
            ctx.heap_mut(),
        )?));
    }
    let last_start = recv_units.len() - needle_units.len();
    let mut buf = Vec::with_capacity(recv_units.len());
    let mut i = 0;
    while i <= last_start {
        if recv_units[i..i + needle_units.len()] == needle_units[..] {
            buf.extend_from_slice(&replacement_units);
            i += needle_units.len();
        } else {
            buf.push(recv_units[i]);
            i += 1;
        }
    }
    buf.extend_from_slice(&recv_units[i..]);
    Ok(Value::string(JsString::from_utf16_units(
        &buf,
        ctx.heap_mut(),
    )?))
}

fn impl_split(
    ctx: &mut NativeCtx<'_>,
    receiver: &Value,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    let recv = receiver_string(ctx, receiver)?;

    // Regex separator → defer to the dedicated walker.
    if let Some(re) = args.first().and_then(|v| v.as_regexp()) {
        let limit = parse_split_limit(ctx, args)?;
        return regex_split(ctx, recv, &re, limit);
    }

    // §22.1.3.21 step 6 — lim = ToUint32(limit), coerced BEFORE the
    // separator's ToString (step 7) per spec operand order.
    let limit = parse_split_limit(ctx, args)?;
    // step 7 — R = ToString(separator). A missing / `undefined`
    // separator has no coercion side effect; every other operand runs
    // the ToString ladder here.
    let separator_owned: JsString;
    let separator: Option<JsString> = match args.first() {
        None => None,
        Some(v) if v.is_undefined() => None,
        Some(v) => Some(if let Some(s) = v.as_string(ctx.heap_mut()) {
            s
        } else {
            separator_owned = arg_to_string(ctx, args, 0)?;
            separator_owned
        }),
    };
    // step 8 — `lim = 0` returns an empty array, ahead of the
    // `undefined` separator whole-string case (step 9).
    if limit == 0 {
        return Ok(Value::array(ctx.array_from_elements_with_roots(
            std::iter::empty(),
            &mut [],
            &mut [],
        )?));
    }
    // step 9 — a `undefined` / missing separator yields `[S]`.
    let Some(separator) = separator else {
        let singleton = [Value::string(recv)];
        return Ok(Value::array(ctx.array_from_elements_with_roots(
            singleton,
            &mut [],
            &mut [],
        )?));
    };

    let recv_units = recv.to_utf16_vec(ctx.heap_mut());
    let sep_units = separator.to_utf16_vec(ctx.heap_mut());

    // Empty separator: split into individual code units (capped).
    if sep_units.is_empty() {
        let mut out: Vec<Value> = Vec::with_capacity((limit as usize).min(recv_units.len()));
        for &u in recv_units.iter().take(limit as usize) {
            let part = {
                let mut visit = |visitor: &mut dyn FnMut(*mut otter_gc::raw::RawGc)| {
                    for v in &out {
                        v.trace_value_slots(visitor);
                    }
                };
                JsString::from_utf16_units_with_roots(&[u], ctx.heap_mut(), &mut visit)?
            };
            out.push(Value::string(part));
        }
        return Ok(Value::array(ctx.array_from_elements_with_roots(
            out,
            &mut [],
            &mut [],
        )?));
    }

    let mut out: Vec<Value> = Vec::new();
    let mut start: usize = 0;
    while (out.len() as u32) < limit {
        match find_substr(&recv_units, &sep_units, start) {
            Some(pos) => {
                // Root the accumulated parts across each substring alloc: the
                // parts are young strings, and this alloc can scavenge and
                // relocate the ones already in `out`.
                let part = {
                    let mut visit = |visitor: &mut dyn FnMut(*mut otter_gc::raw::RawGc)| {
                        for v in &out {
                            v.trace_value_slots(visitor);
                        }
                    };
                    JsString::from_utf16_units_with_roots(
                        &recv_units[start..pos],
                        ctx.heap_mut(),
                        &mut visit,
                    )?
                };
                out.push(Value::string(part));
                start = pos + sep_units.len();
            }
            None => break,
        }
    }
    if (out.len() as u32) < limit {
        let part = {
            let mut visit = |visitor: &mut dyn FnMut(*mut otter_gc::raw::RawGc)| {
                for v in &out {
                    v.trace_value_slots(visitor);
                }
            };
            JsString::from_utf16_units_with_roots(&recv_units[start..], ctx.heap_mut(), &mut visit)?
        };
        out.push(Value::string(part));
    }
    Ok(Value::array(ctx.array_from_elements_with_roots(
        out,
        &mut [],
        &mut [],
    )?))
}

/// Common limit-arg parser shared by string-separator and
/// regex-separator `split` paths.
fn parse_split_limit(ctx: &mut NativeCtx<'_>, args: ValueWindow<'_>) -> Result<u32, NativeError> {
    // §22.1.3.23 step 6: `limit` defaults to 2^32 - 1 and is
    // ToUint32-coerced. Foundation accepts the spec set
    // (`Number` / `Boolean` / `null` / `String` — strings parsed as
    // decimal integers). Non-integer / negative coerce to 0 per
    // ToUint32 modulo.
    let Some(arg) = args.get(1) else {
        return Ok(u32::MAX);
    };
    if arg.is_undefined() {
        return Ok(u32::MAX);
    }
    if let Some(n) = arg.as_number() {
        // §7.1.6 ToUint32 — NaN / ±∞ → +0, otherwise the truncated
        // magnitude taken modulo 2^32 (so `2**32` wraps to 0 rather
        // than clamping to the maximum).
        let f = n.as_f64();
        let u = if !f.is_finite() {
            0
        } else {
            f.trunc().rem_euclid(4_294_967_296.0) as u32
        };
        return Ok(u);
    }
    if let Some(b) = arg.as_boolean() {
        return Ok(if b { 1 } else { 0 });
    }
    if arg.is_null() {
        return Ok(0);
    }
    if let Some(s) = arg.as_string(ctx.heap_mut()) {
        let text = s.to_lossy_string(ctx.heap_mut());
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Ok(0);
        }
        return Ok(trimmed.parse::<i64>().map_or(0, |v| {
            if v < 0 {
                0
            } else if v > u32::MAX as i64 {
                u32::MAX
            } else {
                v as u32
            }
        }));
    }
    Err(type_error("String.prototype", "must be a number"))
}

fn regex_replace(
    ctx: &mut NativeCtx<'_>,
    recv_units: &[u16],
    re: &JsRegExp,
    replacement_template: &[u16],
) -> Result<Value, NativeError> {
    let matches = collect_regex_matches(ctx, re, recv_units)?;
    if matches.is_empty() {
        return Ok(Value::string(JsString::from_utf16_units(
            recv_units,
            ctx.heap_mut(),
        )?));
    }
    let mut buf = Vec::with_capacity(recv_units.len());
    let mut cursor = 0;
    for m in matches.iter() {
        buf.extend_from_slice(&recv_units[cursor..m.range.start]);
        let rendered = apply_substitution(replacement_template, recv_units, &m);
        buf.extend_from_slice(&rendered);
        cursor = m.range.end;
    }
    buf.extend_from_slice(&recv_units[cursor..]);
    Ok(Value::string(JsString::from_utf16_units(
        &buf,
        ctx.heap_mut(),
    )?))
}

fn regex_split(
    ctx: &mut NativeCtx<'_>,
    recv: JsString,
    re: &JsRegExp,
    limit: u32,
) -> Result<Value, NativeError> {
    if limit == 0 {
        return Ok(Value::array(ctx.array_from_elements_with_roots(
            std::iter::empty(),
            &mut [],
            &mut [],
        )?));
    }
    let recv_units = recv.to_utf16_vec(ctx.heap_mut());
    let mut out: Vec<Value> = Vec::new();
    let mut cursor: usize = 0;
    let execution = re.find_batch(
        ctx.heap(),
        crate::string::CodeUnits::Utf16(&recv_units),
        0,
        usize::MAX,
        &ctx.regex_search(),
    );
    let mut matches = crate::regexp::finish_execution(ctx, execution)?;
    let mut match_index = 0;
    while (out.len() as u32) < limit {
        let m = match matches.get(match_index) {
            Some(m) => m,
            None => break,
        };
        match_index += 1;
        // Spec quirk: zero-width match at the cursor is skipped to
        // prevent an infinite loop. We advance by one code unit and
        // try again.
        if m.range.start == cursor && m.range.end == cursor {
            if cursor >= recv_units.len() {
                break;
            }
            // Resume a fresh batch after the cursor advance.
            cursor += 1;
            let execution = re.find_batch(
                ctx.heap(),
                crate::string::CodeUnits::Utf16(&recv_units),
                cursor,
                usize::MAX,
                &ctx.regex_search(),
            );
            matches = crate::regexp::finish_execution(ctx, execution)?;
            match_index = 0;
            continue;
        }
        let part = JsString::from_utf16_units(&recv_units[cursor..m.range.start], ctx.heap_mut())?;
        out.push(Value::string(part));
        cursor = m.range.end;
    }
    if (out.len() as u32) < limit {
        let part = JsString::from_utf16_units(&recv_units[cursor..], ctx.heap_mut())?;
        out.push(Value::string(part));
    }
    Ok(Value::array(ctx.array_from_elements_with_roots(
        out,
        &mut [],
        &mut [],
    )?))
}

/// §22.1.3.13 step 6 / §22.1.3.14 step 6 / §22.1.3.15 step 4: when
/// the first argument is not a `RegExp`, ToString-coerce it and run
/// `RegExpCreate(pattern, flags)`. The string fast-path matters for
/// idiomatic JS like `"foo".match("o+")` and `"foo".matchAll("o")`.
fn coerce_pattern_to_regexp(
    value: &Value,
    flags: &str,
    gc_heap: &mut otter_gc::GcHeap,
) -> Result<JsRegExp, NativeError> {
    // §22.1.3.{13,14,15} step 6 — `pattern = ? ToString(arg)`.
    // Coerce every spec-relevant operand before compiling.
    let pattern_units: Vec<u16> = if value.is_undefined() {
        Vec::new()
    } else if let Some(s) = value.as_string(gc_heap) {
        s.to_utf16_vec(gc_heap)
    } else if value.is_null() {
        "null".encode_utf16().collect()
    } else if let Some(b) = value.as_boolean() {
        if b { "true" } else { "false" }.encode_utf16().collect()
    } else if let Some(n) = value.as_number() {
        n.to_display_string().encode_utf16().collect()
    } else if let Some(b) = value.as_big_int() {
        b.to_decimal_string(&*gc_heap).encode_utf16().collect()
    } else if let Some(r) = value.as_regexp() {
        // RegExpCreate(R, flags) with a RegExp source reuses its pattern
        // (the requested flags win), so `matchAll`'s synthesised matcher
        // sweeps the same pattern with `g` set.
        r.pattern_utf16(gc_heap)
    } else if let Some(obj) = value.as_object() {
        let gc = &*gc_heap;
        if let Some(s) = crate::object::string_data(obj, gc) {
            s.to_utf16_vec(gc_heap)
        } else if let Some(b) = crate::object::boolean_data(obj, gc) {
            if b { "true" } else { "false" }.encode_utf16().collect()
        } else if let Some(n) = crate::object::number_data(obj, gc) {
            n.to_display_string().encode_utf16().collect()
        } else {
            "[object Object]".encode_utf16().collect()
        }
    } else {
        return Err(type_error(
            "String.prototype",
            "must be a regular expression or string",
        ));
    };
    JsRegExp::compile(gc_heap, &pattern_units, flags).map_err(|_| {
        type_error(
            "String.prototype",
            "is not a valid regular expression pattern",
        )
    })
}

fn impl_match(
    ctx: &mut NativeCtx<'_>,
    receiver: &Value,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    // §22.1.3.13 fallback (steps 4-7): a non-`@@match` argument (the
    // upstream symbol-method block already delegated a regexp / object
    // that defines `@@match`) becomes `RegExpCreate(regexp, undefined)`,
    // then the result is `Invoke(rx, @@match, « S »)` — so a
    // user-overridden `RegExp.prototype[@@match]` is observed instead of
    // an inlined matcher.
    invoke_regexp_string_fallback(
        ctx,
        receiver,
        args,
        "",
        WellKnown::Match,
        "String.prototype.match",
        "RegExp has no @@match method",
    )
}

fn impl_match_all(
    ctx: &mut NativeCtx<'_>,
    receiver: &Value,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    // The receiver is already `S = ToString(O)` (coerced uniformly by
    // `native_string_method`), and `native_string_method`'s symbol-method
    // block has already handled §22.1.3.14 steps 2.a-d — the `@@matchAll`
    // delegation and the global-flag check for a non-nullish RegExp arg.
    // What reaches here is the fallback: steps 4-5 build a fresh global
    // matcher and `Invoke(rx, @@matchAll, « S »)`, so a user-overridden
    // `RegExp.prototype[@@matchAll]` is observed instead of an inlined
    // iterator.
    invoke_regexp_string_fallback(
        ctx,
        receiver,
        args,
        "g",
        WellKnown::MatchAll,
        "String.prototype.matchAll",
        "RegExp has no @@matchAll method",
    )
}

fn impl_search(
    ctx: &mut NativeCtx<'_>,
    receiver: &Value,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    // §22.1.3.15 fallback (steps 4-7): a non-`@@search` argument becomes
    // `RegExpCreate(regexp, undefined)`, then `Invoke(rx, @@search, « S »)`,
    // so a user-overridden `RegExp.prototype[@@search]` runs rather than an
    // inlined search.
    invoke_regexp_string_fallback(
        ctx,
        receiver,
        args,
        "",
        WellKnown::Search,
        "String.prototype.search",
        "RegExp has no @@search method",
    )
}

fn invoke_regexp_string_fallback(
    ctx: &mut NativeCtx<'_>,
    receiver: &Value,
    args: ValueWindow<'_>,
    flags: &str,
    method_symbol: WellKnown,
    name: &'static str,
    missing_method: &'static str,
) -> Result<Value, NativeError> {
    ctx.scope(|mut scope| {
        let receiver = scope.value(*receiver);
        let receiver_value = scope.raw(receiver);
        let string = receiver_string(scope.context(), &receiver_value)?;
        let string = scope.value(Value::string(string));
        let arg = scope.argument(args, 0);
        let arg_value = scope.raw(arg);
        let rx = coerce_pattern_to_regexp(&arg_value, flags, scope.context().heap_mut())?;
        let rx = scope.value(Value::regexp(rx));
        let rx_value = scope.raw(rx);
        let method_value = get_symbol_method(scope.context(), rx_value, method_symbol, name)?
            .ok_or_else(|| type_error(name, missing_method))?;
        let method = scope.value(method_value);
        let result = match scope.call_vm(method, rx, &[string]) {
            Ok(value) => value,
            Err(error) => {
                return Err(crate::CommittedValueError::completed_call(error)
                    .into_native(scope.context().interp_mut(), name));
            }
        };
        Ok(scope.finish(result))
    })
}

type StringNativeFn = fn(&mut NativeCtx<'_>, &Value, ValueWindow<'_>) -> Result<Value, NativeError>;

fn intrinsic_impl(name: &str) -> Option<StringNativeFn> {
    Some(match name {
        "length" => impl_length,
        "charCodeAt" => impl_char_code_at,
        "charAt" => impl_char_at,
        "codePointAt" => impl_code_point_at,
        "at" => impl_at,
        "slice" => impl_slice,
        "substring" => impl_substring,
        "indexOf" => impl_index_of,
        "lastIndexOf" => impl_last_index_of,
        "includes" => impl_includes,
        "startsWith" => impl_starts_with,
        "endsWith" => impl_ends_with,
        "concat" => impl_concat,
        "repeat" => impl_repeat,
        "padStart" => impl_pad_start,
        "padEnd" => impl_pad_end,
        "trim" => impl_trim,
        "trimStart" | "trimLeft" => impl_trim_start,
        "trimEnd" | "trimRight" => impl_trim_end,
        "isWellFormed" => impl_is_well_formed,
        "toWellFormed" => impl_to_well_formed,
        "substr" => impl_substr,
        "anchor" => impl_anchor,
        "big" => impl_big,
        "blink" => impl_blink,
        "bold" => impl_bold,
        "fixed" => impl_fixed,
        "fontcolor" => impl_fontcolor,
        "fontsize" => impl_fontsize,
        "italics" => impl_italics,
        "link" => impl_link,
        "small" => impl_small,
        "strike" => impl_strike,
        "sub" => impl_sub,
        "sup" => impl_sup,
        "toLowerCase" => impl_to_lower_case,
        "toLocaleLowerCase" => impl_to_locale_lower_case,
        "toUpperCase" => impl_to_upper_case,
        "toLocaleUpperCase" => impl_to_locale_upper_case,
        "replace" => impl_replace,
        "replaceAll" => impl_replace_all,
        "split" => impl_split,
        "match" => impl_match,
        "matchAll" => impl_match_all,
        "search" => impl_search,
        "localeCompare" => impl_locale_compare,
        "normalize" => impl_normalize,
        "toString" | "valueOf" => impl_to_string,
        _ => return None,
    })
}

/// §22.1.3.10 String.prototype.lastIndexOf(search, fromIndex?).
fn impl_last_index_of(
    ctx: &mut NativeCtx<'_>,
    receiver: &Value,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    let (recv, needle) = flat_search_operands(ctx, receiver, args)?;
    // §22.1.3.9 step 5 — `numPos = ToNumber(position)`; if it is NaN the
    // search position is +∞ (the whole string), otherwise
    // ToIntegerOrInfinity clamped to `[0, len]`. `position` is already
    // ToNumber-coerced by the shared arg pre-coercion, so a NaN here must
    // map to the end, not to 0.
    let len = recv.len();
    let position = match args.get(1) {
        Some(v) if !v.is_undefined() => {
            let n = v.as_number().map(|x| x.as_f64()).unwrap_or(f64::NAN);
            if n.is_nan() || n >= len as f64 {
                len
            } else if n <= 0.0 {
                0
            } else {
                n as u32
            }
        }
        _ => len,
    };
    let pos = recv
        .last_index_of(needle, position, None, ctx.heap_mut())
        .map_err(|Interrupted| type_error("String.prototype", "interrupted"))?;
    let value = match pos {
        Some(p) => NumberValue::from_i32(p as i32),
        None => NumberValue::from_i32(-1),
    };
    Ok(Value::number(value))
}

/// §22.1.3.12 String.prototype.localeCompare. Foundation falls back
/// to NFC-normalized UTF-16 code-unit comparison; locale-aware
/// ordering ships through `Intl.Collator`.
fn impl_locale_compare(
    ctx: &mut NativeCtx<'_>,
    receiver: &Value,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    let recv = receiver_string(ctx, receiver)?;
    // §22.1.3.10 step 3 — `That = ? ToString(that)`. Object operands
    // arrive pre-coerced to primitives by `coerce_string_method_args`;
    // `arg_to_string` finishes the primitive rendering (a String
    // wrapper unwraps to its `[[StringData]]`, not "[object Object]").
    let other = arg_to_string(ctx, args, 0)?;
    // §22.1.3.10 — `locales`/`options` build a Collator whose ICU
    // comparison (and whose constructor-time validation) localeCompare
    // shares, so it matches `new Intl.Collator(locales, options).compare`.
    let recv_s = recv.to_lossy_string(ctx.heap());
    let other_s = other.to_lossy_string(ctx.heap());
    let locales = args.get(1).copied().unwrap_or_else(Value::undefined);
    let options = args.get(2).copied().unwrap_or_else(Value::undefined);
    let cmp = crate::intl::collator::locale_compare(ctx, &recv_s, &other_s, locales, options)?;
    Ok(Value::number(crate::number::NumberValue::from_i32(cmp)))
}

/// §22.1.3.13 String.prototype.normalize(form?). Foundation accepts
/// `"NFC"` / `"NFD"` / `"NFKC"` / `"NFKD"` (default `"NFC"`) and
/// returns the receiver string itself — the foundation slice does
/// not perform full Unicode normalisation but mirrors the spec
/// surface so call sites that depend on the method existing keep
/// working. Real normalisation lands alongside the ICU integration
/// follow-up.
fn impl_normalize(
    ctx: &mut NativeCtx<'_>,
    receiver: &Value,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    let recv = receiver_string(ctx, receiver)?;
    // §22.1.3.13 step 3 — `f = ? ToString(form)` unless undefined.
    // Object operands arrive pre-coerced to primitives by
    // `coerce_string_method_args`; `arg_to_string` renders the rest.
    let form = match args.first() {
        None => "NFC".to_string(),
        Some(v) if v.is_undefined() => "NFC".to_string(),
        Some(_) => arg_to_string(ctx, args, 0)?.to_lossy_string(ctx.heap_mut()),
    };
    // §22.1.3.13 step 4 — an unknown form is a RangeError.
    if !matches!(form.as_str(), "NFC" | "NFD" | "NFKC" | "NFKD") {
        return Err(range_error(
            "String.prototype",
            "The normalization form should be one of NFC, NFD, NFKC, NFKD",
        ));
    }
    // §22.1.3.13 step 5 — Unicode Normalization Forms over the UTF-16
    // code units (lone surrogates pass through unchanged).
    let units = recv.to_utf16_vec(ctx.heap());
    let normalized: Vec<u16> = match form.as_str() {
        "NFC" => icu_normalizer::ComposingNormalizerBorrowed::new_nfc()
            .normalize_utf16(&units)
            .into(),
        "NFKC" => icu_normalizer::ComposingNormalizerBorrowed::new_nfkc()
            .normalize_utf16(&units)
            .into(),
        "NFD" => icu_normalizer::DecomposingNormalizerBorrowed::new_nfd()
            .normalize_utf16(&units)
            .into(),
        _ => icu_normalizer::DecomposingNormalizerBorrowed::new_nfkd()
            .normalize_utf16(&units)
            .into(),
    };
    Ok(Value::string(JsString::from_utf16_units(
        &normalized,
        ctx.heap_mut(),
    )?))
}

/// §22.1.3.28 / §22.1.3.35 `String.prototype.toString` / `valueOf` —
/// `thisStringValue(this)`: only a String primitive or a String
/// wrapper carrying `[[StringData]]` is acceptable; every other
/// receiver raises `TypeError` (these two methods are intentionally
/// non-generic, unlike the `ToString(this)` ladder the rest of
/// `String.prototype` runs).
fn impl_to_string(
    ctx: &mut NativeCtx<'_>,
    receiver: &Value,
    _args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    if let Some(s) = receiver.as_string(ctx.heap_mut()) {
        return Ok(Value::string(s));
    }
    if let Some(obj) = receiver.as_object()
        && let Some(s) = crate::object::string_data(obj, ctx.heap())
    {
        return Ok(Value::string(s));
    }
    Err(type_error(
        "String.prototype",
        "String.prototype.toString requires that 'this' be a String",
    ))
}

/// Whether `name` is installed on `String.prototype`.
#[must_use]
pub fn is_builtin_method(name: &str) -> bool {
    STRING_PROTOTYPE_METHODS.iter().any(|m| m.name == name)
}

/// Generic bridge that exposes a `String.prototype.<name>` intrinsic
/// as a JS-visible NativeFunction so user code reading the property
/// directly (`const f = "".split; f.call(s, ",")`) resolves to a
/// real callable. The compiler keeps its compile-time `CallString`
/// fast path; this bridge only services indirect access through the
/// own-property table.
///
/// The function captures the method name via a per-method
/// trampoline (see [`string_prototype_methods!`] below) and then
/// looks up the shared implementation by name.
fn native_string_method(
    name: &'static str,
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    // §22.1.3.19 `replace` / §22.1.3.20 `replaceAll` run the full spec
    // ladder (`@@replace` dispatch, `ToString` coercion, functional and
    // `$`-template substitution), which needs the interpreter context.
    if name == "replace" || name == "replaceAll" {
        return string_replace_spec(name == "replaceAll", ctx, args);
    }
    // §22.1.3.23 `split` — an Object separator delegates to `@@split`
    // (RegExp and user objects) with the un-stringified receiver.
    if name == "split" {
        let dispatch = ctx.scope(|mut scope| {
            let this = scope.this();
            if scope.raw(this).is_nullish() {
                return Err(type_error("split", "called on null or undefined"));
            }
            let separator = scope.argument(args, 0);
            if !scope.raw(separator).is_object_type() {
                return Ok(None);
            }
            // A pristine RegExp separator with the built-in species splits
            // with its own matcher: its `@@split` read and call run no code.
            let (this_value, separator_value) = (scope.raw(this), scope.raw(separator));
            if this_value.is_string()
                && separator_value.as_regexp().is_some()
                && let Some(limit) = crate::regexp_fast::plain_split_limit(
                    args.get(1).copied().unwrap_or(Value::undefined()),
                )
                && scope
                    .context()
                    .interp_mut()
                    .is_pristine_regexp(separator_value)
                && scope.context().interp_mut().regexp_species_is_builtin()
            {
                // Taking the prototype proof can allocate and move both inputs.
                let (this_value, separator_value) = (scope.raw(this), scope.raw(separator));
                let result =
                    crate::regexp_fast::split(scope.context(), separator_value, this_value, limit)?;
                let result = scope.value(result);
                return Ok(Some(scope.finish(result)));
            }
            let separator_value = scope.raw(separator);
            let Some(splitter_value) =
                get_symbol_method(scope.context(), separator_value, WellKnown::Split, "split")?
            else {
                return Ok(None);
            };
            let splitter = scope.value(splitter_value);
            let limit = scope.argument(args, 1);
            let exec = scope
                .context()
                .execution_context()
                .cloned()
                .ok_or_else(|| type_error("split", "missing execution context"))?;
            let splitter_value = scope.raw(splitter);
            let separator_value = scope.raw(separator);
            let cb_args: SmallVec<[Value; 8]> =
                smallvec::smallvec![scope.raw(this), scope.raw(limit)];
            let result = scope.with_turn_parts(|interp, stack| {
                interp.run_callable_sync_rooted(
                    stack,
                    Some(&exec),
                    &splitter_value,
                    separator_value,
                    cb_args,
                )
            });
            let result = match result {
                Ok(value) => value,
                Err(error) => {
                    return Err(crate::CommittedValueError::completed_call(error)
                        .into_native(scope.context().interp_mut(), "split"));
                }
            };
            let result = scope.value(result);
            Ok(Some(scope.finish(result)))
        })?;
        if let Some(result) = dispatch {
            return Ok(result);
        }
    }
    // §22.1.3.{11,13,14} `match` / `search` / `matchAll` — an Object
    // argument delegates to `@@match` / `@@search` / `@@matchAll`.
    if let Some(wk) = match name {
        "match" => Some(WellKnown::Match),
        "search" => Some(WellKnown::Search),
        "matchAll" => Some(WellKnown::MatchAll),
        _ => None,
    } {
        let dispatch = ctx.scope(|mut scope| {
            let this = scope.this();
            if scope.raw(this).is_nullish() {
                return Err(type_error(name, "called on null or undefined"));
            }
            let arg = scope.argument(args, 0);
            if !scope.raw(arg).is_object_type() {
                return Ok(None);
            }
            // A pristine RegExp's `@@match` / `@@search` read and call run
            // no code: match a string subject in place.
            let (this_value, arg_value) = (scope.raw(this), scope.raw(arg));
            if wk != WellKnown::MatchAll
                && this_value.is_string()
                && arg_value.as_regexp().is_some()
                && scope.context().interp_mut().is_pristine_regexp(arg_value)
            {
                let result = if wk == WellKnown::Search {
                    Some(crate::regexp_fast::search(
                        scope.context(),
                        arg_value,
                        this_value,
                    )?)
                } else {
                    crate::regexp_fast::match_pristine(scope.context(), arg_value, this_value)?
                };
                if let Some(result) = result {
                    let result = scope.value(result);
                    return Ok(Some(scope.finish(result)));
                }
            }
            // §22.1.3.14 step 5.b — `matchAll` requires a global RegExp.
            if name == "matchAll" {
                let arg_value = scope.raw(arg);
                if is_reg_exp(scope.context(), arg_value, name)? {
                    let arg_value = scope.raw(arg);
                    let flags_value = get_value(
                        scope.context(),
                        arg_value,
                        &VmPropertyKey::String("flags"),
                        name,
                    )?;
                    let flags = scope.value(flags_value);
                    if scope.raw(flags).is_nullish() {
                        return Err(type_error(name, "flags is null or undefined"));
                    }
                    let flags_value = scope.raw(flags);
                    let flags_string = value_to_string(scope.context(), flags_value, name)?;
                    if !flags_string
                        .to_lossy_string(scope.context().heap())
                        .contains('g')
                    {
                        return Err(type_error(name, "matchAll must use a global RegExp"));
                    }
                }
            }
            let arg_value = scope.raw(arg);
            let Some(method_value) = get_symbol_method(scope.context(), arg_value, wk, name)?
            else {
                return Ok(None);
            };
            let method = scope.value(method_value);
            let exec = scope
                .context()
                .execution_context()
                .cloned()
                .ok_or_else(|| type_error(name, "missing execution context"))?;
            let method_value = scope.raw(method);
            let arg_value = scope.raw(arg);
            let cb_args: SmallVec<[Value; 8]> = smallvec::smallvec![scope.raw(this)];
            let result = scope.with_turn_parts(|interp, stack| {
                interp.run_callable_sync_rooted(
                    stack,
                    Some(&exec),
                    &method_value,
                    arg_value,
                    cb_args,
                )
            });
            let result = match result {
                Ok(value) => value,
                Err(error) => {
                    return Err(crate::CommittedValueError::completed_call(error)
                        .into_native(scope.context().interp_mut(), name));
                }
            };
            let result = scope.value(result);
            Ok(Some(scope.finish(result)))
        })?;
        if let Some(result) = dispatch {
            return Ok(result);
        }
    }
    // A string receiver whose arguments need no coercion reaches the body
    // as is: no handle scope, and no caller context unless the body asks.
    let receiver = *ctx.this_value();
    if receiver.is_string() && !crate::method_ops::string_method_args_need_coercion(name, args) {
        let impl_fn = intrinsic_impl(name).ok_or_else(|| NativeError::TypeError {
            name,
            reason: "unknown String.prototype method".to_string(),
        })?;
        return impl_fn(ctx, &receiver, args);
    }
    ctx.scope(|mut scope| {
        let receiver = scope.this();
        // §22.1.3 — every `String.prototype` method (other than
        // `toString` / `valueOf`, which use `thisStringValue`) opens with
        // `RequireObjectCoercible(this)` then `S = ? ToString(this)`.
        let coerce_receiver = !matches!(name, "toString" | "valueOf");
        let receiver = if coerce_receiver {
            let receiver_value = scope.raw(receiver);
            if receiver_value.is_nullish() {
                return Err(NativeError::TypeError {
                    name,
                    reason: "Cannot convert undefined or null to object".to_string(),
                });
            }
            if !crate::abstract_ops::is_primitive(&receiver_value) {
                let exec = scope
                    .context()
                    .execution_context()
                    .cloned()
                    .ok_or_else(|| type_error(name, "missing execution context"))?;
                let string = scope.with_turn_parts(|interp, stack| {
                    crate::coerce::to_js_string_or_throw(interp, stack, &exec, &receiver_value)
                });
                let string = match string {
                    Ok(string) => string,
                    Err(error) => {
                        return Err(error.into_native(scope.context().interp_mut(), name));
                    }
                };
                scope.value(Value::string(string))
            } else {
                receiver
            }
        } else {
            receiver
        };
        // §22.1.3.* String.prototype.* int / string argument coercion —
        // run the SAME shared routine as the `Op::CallMethodValue` String
        // arm (`Interpreter::coerce_string_method_args`) so `.call(...)` /
        // `.apply(...)` and `"s".m(...)` coerce identically.
        let mut coerced_args: smallvec::SmallVec<[Value; 4]> = args.iter().copied().collect();
        if let Some(exec) = scope.context().execution_context().cloned() {
            let result = scope.with_turn_parts(|interp, stack| {
                interp.coerce_string_method_args(stack, &exec, name, &mut coerced_args)
            });
            if let Err(error) = result {
                return Err(error.into_native(scope.context().interp_mut(), name));
            }
        }
        let impl_fn = intrinsic_impl(name).ok_or_else(|| NativeError::TypeError {
            name,
            reason: "unknown String.prototype method".to_string(),
        })?;
        let receiver_value = scope.raw(receiver);
        impl_fn(
            scope.context(),
            &receiver_value,
            ValueWindow::from(&coerced_args),
        )
    })
}

/// One method's entry, inlined into its bridge with `name` constant: a
/// method without symbol-method dispatch on a string receiver whose
/// arguments need no coercion runs `body` at once; every other call takes
/// [`native_string_method`].
#[inline(always)]
fn string_method_entry(
    name: &'static str,
    body: StringNativeFn,
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    let dispatches = matches!(
        name,
        "replace" | "replaceAll" | "split" | "match" | "search" | "matchAll"
    );
    let receiver = *ctx.this_value();
    if !dispatches
        && receiver.is_string()
        && !crate::method_ops::string_method_args_need_coercion(name, args)
    {
        return body(ctx, &receiver, args);
    }
    native_string_method(name, ctx, args)
}

/// Generate a per-method trampoline + spec-table entry. The
/// trampoline binds the JavaScript method name into a `fn`-pointer
/// shape that fits `NativeCall::Static` without dynamic dispatch.
macro_rules! string_prototype_methods {
    ($($bridge:ident => $name:literal, $length:literal, $impl:ident;)*) => {
        $(
            pub(crate) fn $bridge(ctx: &mut NativeCtx<'_>, args: ValueWindow<'_>) -> Result<Value, NativeError> {
                string_method_entry($name, $impl, ctx, args)
            }
        )*

        /// Declarative `String.prototype` method specs installed as
        /// JS-visible own properties during the `String` bootstrap.
        ///
        /// Property-access surfaces (`"".split`, `Reflect.get`,
        /// `Object.getOwnPropertyNames(String.prototype)`) resolve
        /// through this table; direct calls resolve through the same
        /// native functions via `GetMethod + Call`.
        pub static STRING_PROTOTYPE_METHODS: &[MethodSpec] = &[
            $(MethodSpec {
                name: $name,
                length: $length,
                attrs: Attr::builtin_function(),
                call: NativeCall::Static($bridge),
            },)*
        ];
    };
}

string_prototype_methods!(
    bridge_char_at => "charAt", 1, impl_char_at;
    bridge_char_code_at => "charCodeAt", 1, impl_char_code_at;
    bridge_code_point_at => "codePointAt", 1, impl_code_point_at;
    bridge_at => "at", 1, impl_at;
    bridge_slice => "slice", 2, impl_slice;
    bridge_substring => "substring", 2, impl_substring;
    bridge_index_of => "indexOf", 1, impl_index_of;
    bridge_last_index_of => "lastIndexOf", 1, impl_last_index_of;
    bridge_includes => "includes", 1, impl_includes;
    bridge_starts_with => "startsWith", 1, impl_starts_with;
    bridge_ends_with => "endsWith", 1, impl_ends_with;
    bridge_concat => "concat", 1, impl_concat;
    bridge_repeat => "repeat", 1, impl_repeat;
    bridge_pad_start => "padStart", 1, impl_pad_start;
    bridge_pad_end => "padEnd", 1, impl_pad_end;
    bridge_trim => "trim", 0, impl_trim;
    bridge_trim_start => "trimStart", 0, impl_trim_start;
    bridge_trim_end => "trimEnd", 0, impl_trim_end;
    bridge_trim_left => "trimLeft", 0, impl_trim_start;
    bridge_trim_right => "trimRight", 0, impl_trim_end;
    bridge_is_well_formed => "isWellFormed", 0, impl_is_well_formed;
    bridge_to_well_formed => "toWellFormed", 0, impl_to_well_formed;
    bridge_substr => "substr", 2, impl_substr;
    bridge_anchor => "anchor", 1, impl_anchor;
    bridge_big => "big", 0, impl_big;
    bridge_blink => "blink", 0, impl_blink;
    bridge_bold => "bold", 0, impl_bold;
    bridge_fixed => "fixed", 0, impl_fixed;
    bridge_fontcolor => "fontcolor", 1, impl_fontcolor;
    bridge_fontsize => "fontsize", 1, impl_fontsize;
    bridge_italics => "italics", 0, impl_italics;
    bridge_link => "link", 1, impl_link;
    bridge_small => "small", 0, impl_small;
    bridge_strike => "strike", 0, impl_strike;
    bridge_sub => "sub", 0, impl_sub;
    bridge_sup => "sup", 0, impl_sup;
    bridge_to_lower_case => "toLowerCase", 0, impl_to_lower_case;
    bridge_to_upper_case => "toUpperCase", 0, impl_to_upper_case;
    bridge_to_locale_lower => "toLocaleLowerCase", 0, impl_to_locale_lower_case;
    bridge_to_locale_upper => "toLocaleUpperCase", 0, impl_to_locale_upper_case;
    bridge_replace => "replace", 2, impl_replace;
    bridge_replace_all => "replaceAll", 2, impl_replace_all;
    bridge_split => "split", 2, impl_split;
    bridge_match => "match", 1, impl_match;
    bridge_match_all => "matchAll", 1, impl_match_all;
    bridge_search => "search", 1, impl_search;
    bridge_locale_compare => "localeCompare", 1, impl_locale_compare;
    bridge_normalize => "normalize", 0, impl_normalize;
    bridge_to_string => "toString", 0, impl_to_string;
    bridge_value_of => "valueOf", 0, impl_to_string;
);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rooting::RootScopeExt;
    use crate::{Interpreter, NativeCallInfo};

    /// Drive a builtin string method with a string receiver. Argument inputs
    /// can be either decimal-integer strings (turned into
    /// `Value::Number`) or quoted forms — the helper auto-detects
    /// to keep the existing test cases readable.
    fn call(method: &str, recv: &str, args: &[&str]) -> String {
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        let mut recv_v = Value::undefined();
        let mut arg_vs: Vec<Value> = Vec::with_capacity(args.len());
        let mut roots = otter_gc::RootScope::new(interp.gc_heap_mut());
        // SAFETY: both slots precede the scope and remain stationary through
        // argument construction and native invocation.
        unsafe {
            roots.add_value(&mut recv_v);
            roots.add_value_vec(&mut arg_vs);
        }
        recv_v = Value::string(JsString::from_str(recv, interp.gc_heap_mut()).unwrap());
        for input in args {
            arg_vs.push(match input.parse::<i32>() {
                Ok(n) => Value::number(NumberValue::from_i32(n)),
                Err(_) => Value::string(JsString::from_str(input, interp.gc_heap_mut()).unwrap()),
            });
        }
        let impl_fn = intrinsic_impl(method).unwrap();
        let result =
            NativeCtx::with_host_context(&mut interp, NativeCallInfo::call(recv_v), None, |ctx| {
                impl_fn(ctx, &recv_v, ValueWindow::from(&arg_vs)).unwrap()
            });
        result.display_string(interp.gc_heap())
    }

    fn invoke_raw(
        method: &str,
        receiver: &Value,
        args: ValueWindow<'_>,
        interp: &mut Interpreter,
    ) -> Result<Value, NativeError> {
        let impl_fn = intrinsic_impl(method).unwrap();
        let mut receiver_root = *receiver;
        let mut args_root = args.to_vec();
        let mut roots = otter_gc::RootScope::new(interp.gc_heap_mut());
        // SAFETY: both slots precede the scope and remain stationary through
        // the complete native invocation.
        unsafe {
            roots.add_value(&mut receiver_root);
            roots.add_value_vec(&mut args_root);
        }
        NativeCtx::with_host_context(interp, NativeCallInfo::call(receiver_root), None, |ctx| {
            impl_fn(ctx, &receiver_root, ValueWindow::from(&args_root))
        })
    }

    #[test]
    fn length() {
        assert_eq!(call("length", "abc", &[]), "3");
    }

    #[test]
    fn char_code_at_basic() {
        assert_eq!(call("charCodeAt", "abc", &["1"]), "98");
        assert_eq!(call("charCodeAt", "abc", &["10"]), "NaN");
    }

    #[test]
    fn char_at_basic() {
        assert_eq!(call("charAt", "abc", &["1"]), "b");
        assert_eq!(call("charAt", "abc", &["10"]), "");
    }

    #[test]
    fn slice_basic() {
        assert_eq!(call("slice", "abcdef", &["1", "4"]), "bcd");
        assert_eq!(call("slice", "abcdef", &["2"]), "cdef");
    }

    #[test]
    fn substring_swaps_when_reversed() {
        assert_eq!(call("substring", "abcdef", &["4", "1"]), "bcd");
    }

    #[test]
    fn index_of() {
        assert_eq!(call("indexOf", "abcabc", &["bc"]), "1");
        assert_eq!(call("indexOf", "abcabc", &["bc", "2"]), "4");
        assert_eq!(call("indexOf", "abcabc", &["zz"]), "-1");
    }

    #[test]
    fn starts_ends_with() {
        assert_eq!(call("startsWith", "hello", &["he"]), "true");
        assert_eq!(call("startsWith", "hello", &["lo"]), "false");
        assert_eq!(call("endsWith", "hello", &["lo"]), "true");
        assert_eq!(call("endsWith", "hello", &["he"]), "false");
    }

    #[test]
    fn bad_receiver_rejects() {
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        let err = invoke_raw(
            "length",
            &Value::undefined(),
            ValueWindow::from(&[]),
            &mut interp,
        )
        .unwrap_err();
        assert!(matches!(err, NativeError::TypeError { .. }));
    }

    /// Argument shorthand for [`call_v`].
    enum A {
        N(i32),
        S(&'static str),
    }

    /// Drive an intrinsic with explicitly-typed arguments. Returns
    /// the raw [`Value`] so the caller can inspect non-string
    /// outputs (booleans, numbers, arrays).
    fn call_v(method: &str, recv: &str, args: &[A]) -> Value {
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        call_v_with_interp(method, recv, args, &mut interp)
    }

    fn call_v_with_interp(method: &str, recv: &str, args: &[A], interp: &mut Interpreter) -> Value {
        let mut recv_v = Value::undefined();
        let mut arg_vs: Vec<Value> = Vec::with_capacity(args.len());
        let mut roots = otter_gc::RootScope::new(interp.gc_heap_mut());
        // SAFETY: both slots precede the scope and remain stationary through
        // argument construction and invocation.
        unsafe {
            roots.add_value(&mut recv_v);
            roots.add_value_vec(&mut arg_vs);
        }
        recv_v = Value::string(JsString::from_str(recv, interp.gc_heap_mut()).unwrap());
        for arg in args {
            arg_vs.push(match arg {
                A::N(n) => Value::number(NumberValue::from_i32(*n)),
                A::S(s) => Value::string(JsString::from_str(s, interp.gc_heap_mut()).unwrap()),
            });
        }
        invoke_raw(method, &recv_v, ValueWindow::from(&arg_vs), interp).unwrap()
    }

    fn call_s(method: &str, recv: &str, args: &[A]) -> String {
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        call_v_with_interp(method, recv, args, &mut interp).display_string(interp.gc_heap())
    }

    #[test]
    fn includes_returns_boolean() {
        assert_eq!(
            call_v("includes", "abcabc", &[A::S("bc")]),
            Value::boolean(true)
        );
        assert_eq!(
            call_v("includes", "abcabc", &[A::S("zz")]),
            Value::boolean(false)
        );
        // includes uses `from` argument like indexOf.
        assert_eq!(
            call_v("includes", "abcabc", &[A::S("bc"), A::N(2)]),
            Value::boolean(true)
        );
    }

    #[test]
    fn concat_joins_strings() {
        assert_eq!(call_s("concat", "ab", &[A::S("cd"), A::S("ef")]), "abcdef");
        assert_eq!(call_s("concat", "x", &[]), "x");
    }

    #[test]
    fn concat_coerces_non_string_args() {
        // §22.1.3.5 — `for each next of arguments: nextString = ?
        // ToString(next)`. Numbers, Booleans, etc. coerce instead
        // of rejecting.
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        let recv = Value::string(JsString::from_str("a", interp.gc_heap_mut()).unwrap());
        let result = invoke_raw(
            "concat",
            &recv,
            ValueWindow::from(&[Value::number(NumberValue::from_i32(3))]),
            &mut interp,
        )
        .unwrap();
        let Some(s) = result.as_string(interp.gc_heap()) else {
            panic!("expected string result, got {result:?}");
        };
        assert_eq!(s.to_lossy_string(interp.gc_heap()), "a3");
    }

    #[test]
    fn repeat_basic() {
        assert_eq!(call_s("repeat", "abc", &[A::N(3)]), "abcabcabc");
        assert_eq!(call_s("repeat", "abc", &[A::N(0)]), "");
        assert_eq!(call_s("repeat", "", &[A::N(5)]), "");
    }

    #[test]
    fn repeat_rejects_negative() {
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        let recv = Value::string(JsString::from_str("abc", interp.gc_heap_mut()).unwrap());
        let err = invoke_raw(
            "repeat",
            &recv,
            ValueWindow::from(&[Value::number(NumberValue::from_i32(-1))]),
            &mut interp,
        )
        .unwrap_err();
        assert!(matches!(
            err,
            NativeError::TypeError { .. } | NativeError::RangeError { .. }
        ));
    }

    #[test]
    fn pad_start_basic() {
        assert_eq!(call_s("padStart", "42", &[A::N(5), A::S("0")]), "00042");
        // Default pad is space.
        assert_eq!(call_s("padStart", "ab", &[A::N(5)]), "   ab");
        // Already long enough → original.
        assert_eq!(call_s("padStart", "hello", &[A::N(3), A::S("0")]), "hello");
        // Multi-char pad gets truncated to fit.
        assert_eq!(call_s("padStart", "x", &[A::N(5), A::S("ab")]), "ababx");
    }

    #[test]
    fn pad_end_basic() {
        assert_eq!(call_s("padEnd", "42", &[A::N(5), A::S("0")]), "42000");
        assert_eq!(call_s("padEnd", "ab", &[A::N(5)]), "ab   ");
        assert_eq!(call_s("padEnd", "x", &[A::N(5), A::S("ab")]), "xabab");
    }

    #[test]
    fn trim_methods() {
        assert_eq!(call_s("trim", "  hi  ", &[]), "hi");
        assert_eq!(call_s("trimStart", "  hi  ", &[]), "hi  ");
        assert_eq!(call_s("trimEnd", "  hi  ", &[]), "  hi");
        // Includes various whitespace chars.
        assert_eq!(call_s("trim", "\t\nhi\r\n", &[]), "hi");
        // All whitespace → empty.
        assert_eq!(call_s("trim", "   ", &[]), "");
    }

    #[test]
    fn at_basic() {
        assert_eq!(call_s("at", "abc", &[A::N(0)]), "a");
        assert_eq!(call_s("at", "abc", &[A::N(2)]), "c");
        assert_eq!(call_s("at", "abc", &[A::N(-1)]), "c");
        assert_eq!(call_s("at", "abc", &[A::N(-3)]), "a");
        // Out of range → undefined.
        assert_eq!(call_v("at", "abc", &[A::N(3)]), Value::undefined());
        assert_eq!(call_v("at", "abc", &[A::N(-4)]), Value::undefined());
    }

    #[test]
    fn code_point_at_basic() {
        // ASCII.
        assert_eq!(call_s("codePointAt", "abc", &[A::N(0)]), "97");
        // Out of range.
        assert_eq!(call_v("codePointAt", "abc", &[A::N(5)]), Value::undefined());
    }

    #[test]
    fn code_point_at_combines_surrogates() {
        // U+10000 = '𐀀' = 0xD800 0xDC00
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        let units: [u16; 3] = [0xD800, 0xDC00, b'a' as u16];
        let recv = Value::string(JsString::from_utf16_units(&units, interp.gc_heap_mut()).unwrap());
        let r = invoke_raw(
            "codePointAt",
            &recv,
            ValueWindow::from(&[Value::number(NumberValue::from_i32(0))]),
            &mut interp,
        )
        .unwrap();
        assert_eq!(r.display_string(interp.gc_heap()), "65536");
        // Index 1 is the trailing surrogate alone.
        let r2 = invoke_raw(
            "codePointAt",
            &recv,
            ValueWindow::from(&[Value::number(NumberValue::from_i32(1))]),
            &mut interp,
        )
        .unwrap();
        assert_eq!(r2.display_string(interp.gc_heap()), "56320");
    }

    #[test]
    fn case_methods_unicode() {
        assert_eq!(call_s("toLowerCase", "ABC", &[]), "abc");
        assert_eq!(call_s("toUpperCase", "abc", &[]), "ABC");
        assert_eq!(call_s("toLowerCase", "Hello, World!", &[]), "hello, world!");
        // Non-ASCII folds per the Unicode default case mapping.
        let units: [u16; 3] = [0x00C9, b'a' as u16, b'b' as u16]; // 'É' + "ab"
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        let recv = Value::string(JsString::from_utf16_units(&units, interp.gc_heap_mut()).unwrap());
        let r = invoke_raw("toLowerCase", &recv, ValueWindow::from(&[]), &mut interp).unwrap();
        let Some(s) = r.as_string(interp.gc_heap()) else {
            panic!("expected string");
        };
        let v = s.to_utf16_vec(interp.gc_heap());
        // 'É' (U+00C9) → 'é' (U+00E9).
        assert_eq!(v, vec![0x00E9, b'a' as u16, b'b' as u16]);
    }

    #[test]
    fn replace_basic() {
        assert_eq!(
            call_s("replace", "abcabc", &[A::S("b"), A::S("X")]),
            "aXcabc"
        );
        // Empty needle → prepend.
        assert_eq!(call_s("replace", "abc", &[A::S(""), A::S("X")]), "Xabc");
        // No match → original.
        assert_eq!(call_s("replace", "abc", &[A::S("zz"), A::S("X")]), "abc");
    }

    #[test]
    fn replace_all_basic() {
        assert_eq!(
            call_s("replaceAll", "abcabc", &[A::S("b"), A::S("X")]),
            "aXcaXc"
        );
        // Empty needle: insert between every code unit and at ends.
        assert_eq!(
            call_s("replaceAll", "abc", &[A::S(""), A::S("X")]),
            "XaXbXcX"
        );
        // No match → original.
        assert_eq!(call_s("replaceAll", "abc", &[A::S("zz"), A::S("X")]), "abc");
        // Overlap-free advance.
        assert_eq!(call_s("replaceAll", "aaa", &[A::S("aa"), A::S("X")]), "Xa");
    }

    #[test]
    fn split_basic() {
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        let v = call_v_with_interp("split", "a,b,c", &[A::S(",")], &mut interp);
        let Some(a) = v.as_array() else {
            panic!("expected array");
        };
        assert_eq!(crate::array::len(a, interp.gc_heap()), 3);
        assert_eq!(
            crate::array::get(a, interp.gc_heap(), 0).display_string(interp.gc_heap()),
            "a"
        );
        assert_eq!(
            crate::array::get(a, interp.gc_heap(), 1).display_string(interp.gc_heap()),
            "b"
        );
        assert_eq!(
            crate::array::get(a, interp.gc_heap(), 2).display_string(interp.gc_heap()),
            "c"
        );
    }

    #[test]
    fn split_consecutive_separators_yield_empty_chunks() {
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        let v = call_v_with_interp("split", "a,,b", &[A::S(",")], &mut interp);
        let Some(a) = v.as_array() else {
            panic!("expected array");
        };
        assert_eq!(crate::array::len(a, interp.gc_heap()), 3);
        assert_eq!(
            crate::array::get(a, interp.gc_heap(), 0).display_string(interp.gc_heap()),
            "a"
        );
        assert_eq!(
            crate::array::get(a, interp.gc_heap(), 1).display_string(interp.gc_heap()),
            ""
        );
        assert_eq!(
            crate::array::get(a, interp.gc_heap(), 2).display_string(interp.gc_heap()),
            "b"
        );
    }

    #[test]
    fn split_empty_separator_yields_code_units() {
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        let v = call_v_with_interp("split", "abc", &[A::S("")], &mut interp);
        let Some(a) = v.as_array() else {
            panic!("expected array");
        };
        assert_eq!(crate::array::len(a, interp.gc_heap()), 3);
        assert_eq!(
            crate::array::get(a, interp.gc_heap(), 0).display_string(interp.gc_heap()),
            "a"
        );
        assert_eq!(
            crate::array::get(a, interp.gc_heap(), 1).display_string(interp.gc_heap()),
            "b"
        );
        assert_eq!(
            crate::array::get(a, interp.gc_heap(), 2).display_string(interp.gc_heap()),
            "c"
        );
    }

    #[test]
    fn split_with_limit() {
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        let v = call_v_with_interp("split", "a,b,c,d", &[A::S(","), A::N(2)], &mut interp);
        let Some(a) = v.as_array() else {
            panic!("expected array");
        };
        assert_eq!(crate::array::len(a, interp.gc_heap()), 2);
        assert_eq!(
            crate::array::get(a, interp.gc_heap(), 0).display_string(interp.gc_heap()),
            "a"
        );
        assert_eq!(
            crate::array::get(a, interp.gc_heap(), 1).display_string(interp.gc_heap()),
            "b"
        );
    }

    #[test]
    fn split_no_match_returns_singleton() {
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        let v = call_v_with_interp("split", "abc", &[A::S(",")], &mut interp);
        let Some(a) = v.as_array() else {
            panic!("expected array");
        };
        assert_eq!(crate::array::len(a, interp.gc_heap()), 1);
        assert_eq!(
            crate::array::get(a, interp.gc_heap(), 0).display_string(interp.gc_heap()),
            "abc"
        );
    }

    #[test]
    fn split_empty_receiver() {
        // "".split(",") === [""]
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        let v = call_v_with_interp("split", "", &[A::S(",")], &mut interp);
        let Some(a) = v.as_array() else {
            panic!("expected array");
        };
        assert_eq!(crate::array::len(a, interp.gc_heap()), 1);
        assert_eq!(
            crate::array::get(a, interp.gc_heap(), 0).display_string(interp.gc_heap()),
            ""
        );

        // "".split("") === []
        let v2 = call_v_with_interp("split", "", &[A::S("")], &mut interp);
        {
            let Some(a) = v2.as_array() else {
                panic!("expected array");
            };
            assert_eq!(crate::array::len(a, interp.gc_heap()), 0);
        }
    }

    #[test]
    fn split_undefined_separator_returns_singleton() {
        // "abc".split() === ["abc"]
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        let recv = Value::string(JsString::from_str("abc", interp.gc_heap_mut()).unwrap());
        let r = invoke_raw("split", &recv, ValueWindow::from(&[]), &mut interp).unwrap();
        let Some(a) = r.as_array() else {
            panic!("expected array");
        };
        assert_eq!(crate::array::len(a, interp.gc_heap()), 1);
        assert_eq!(
            crate::array::get(a, interp.gc_heap(), 0).display_string(interp.gc_heap()),
            "abc"
        );
    }
}
