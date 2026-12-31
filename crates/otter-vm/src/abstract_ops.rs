//! ECMA-262 §7.2 type-check abstract operations as canonical helpers.
//!
//! Shared equality and runtime type predicates used by collection keys,
//! callable dispatch, object protocols and canonical native entry points.
//!
//! # Contents
//! - [`same_value`] — §7.2.11 `SameValue`. Backs `Object.is`.
//! - [`same_value_zero`] — §7.2.12 `SameValueZero`. Backs `Map` /
//!   `Set` keying, `Array.prototype.includes`, `String.prototype.includes`.
//! - [`same_value_non_numeric`] — §7.2.13. Shared tail of the two
//!   operations above.
//! - [`StrictMatcher`] — §7.2.15 `IsStrictlyEqual` against one fixed value,
//!   decided once for a scan over many (`Array.prototype.indexOf`).
//! - [`crate::Interpreter::is_array`] — §7.2.2 `IsArray` resolves one Proxy
//!   target chain and recognises lifetime-branded canonical array prototypes.
//! - [`is_callable`] — §7.2.3 `IsCallable`. Recognises every
//!   call-site shape the dispatcher accepts.
//! - [`is_constructor`] — §7.2.4 `IsConstructor`. Subset of
//!   `is_callable`: arrow closures and most native callables answer
//!   `false`.
//!
//! # Invariants
//! - Constructor checks and realm lookup walk bound and proxy targets
//!   without inspecting captured argument lists.
//! - IsArray performs no allocation or JavaScript entry while walking its
//!   target chain; canonical prototype identity belongs to the object itself.
//! - Number equality follows IEEE-754 semantics with the spec's
//!   `+0` / `-0` / `NaN` overrides explicitly applied. `NumberValue`
//!   never normalises `-0.0` into `Smi(0)`, so the helpers can
//!   inspect the sign bit unambiguously.
//! - Strict equality rejects cross-kind operands. Loose equality and
//!   relational comparison share the BigInt constructor's string grammar.
//!
//! # See also
//! - <https://tc39.es/ecma262/#sec-samevalue>
//! - <https://tc39.es/ecma262/#sec-samevaluezero>
//! - <https://tc39.es/ecma262/#sec-samevaluenonnumeric>
//! - <https://tc39.es/ecma262/#sec-isarray>
//! - <https://tc39.es/ecma262/#sec-iscallable>
//! - <https://tc39.es/ecma262/#sec-isconstructor>

use crate::Value;
use crate::bigint::ops as bigint_ops;
use crate::execution_context::ExecutionContext;
use crate::number::{self, NumberValue};

pub use otter_bytecode::ToPrimitiveHint;

/// Return `true` when `value` is already a primitive (`Undefined`,
/// `Null`, `Boolean`, `Number`, `BigInt`, `String`, `Symbol`).
///
/// Mirrors the spec's `Type(value) is not Object` short-circuit
/// in §7.1.1 step 1. The runtime uses this guard at the top of the
/// `Op::ToPrimitive` ladder so already-primitive operands skip the
/// `[Symbol.toPrimitive]` lookup entirely.
///
/// # See also
/// - <https://tc39.es/ecma262/#sec-toprimitive>
#[must_use]
#[inline]
pub fn is_primitive(value: &Value) -> bool {
    value.is_primitive()
}

/// Return `true` when `x` and `y` are identical under ECMA-262
/// `SameValue` semantics (`Object.is`).
///
/// # Algorithm
/// 1. If `Type(x)` differs from `Type(y)`, return `false`.
/// 2. If both are `Number`:
///    - Both `NaN` → `true`.
///    - `+0` vs `-0` → `false` (sign-bit sensitive).
///    - Otherwise IEEE-754 equality.
/// 3. Otherwise dispatch through [`same_value_non_numeric`].
///
/// # See also
/// - <https://tc39.es/ecma262/#sec-samevalue>
#[must_use]
pub fn same_value(x: &Value, y: &Value, heap: &otter_gc::GcHeap) -> bool {
    if let (Some(a), Some(b)) = (x.as_number(), y.as_number()) {
        return same_value_numeric(a, b);
    }
    same_value_non_numeric(x, y, heap)
}

/// Return `true` when `x` and `y` are identical under ECMA-262
/// `SameValueZero` semantics.
///
/// Differs from [`same_value`] only on numeric operands: `+0` and
/// `-0` are treated as equal.
///
/// # See also
/// - <https://tc39.es/ecma262/#sec-samevaluezero>
#[must_use]
pub fn same_value_zero(x: &Value, y: &Value, heap: &otter_gc::GcHeap) -> bool {
    if let (Some(a), Some(b)) = (x.as_number(), y.as_number()) {
        return same_value_zero_numeric(a, b);
    }
    same_value_non_numeric(x, y, heap)
}

/// Tail of `SameValue` and `SameValueZero` once the numeric
/// short-circuits have been handled.
///
/// Strings compare by code-unit content; symbols, objects, arrays,
/// callables, and other heap-shared values compare by identity; the
/// BigInt arm reads both bodies through `heap` and folds through
/// [`crate::bigint::BigIntValue::numeric_eq`] (spec
/// `SameValueNonNumber` for BigInt-BigInt is numeric equality).
///
/// # See also
/// - <https://tc39.es/ecma262/#sec-samevaluenonnumeric>
#[must_use]
pub fn same_value_non_numeric(x: &Value, y: &Value, heap: &otter_gc::GcHeap) -> bool {
    if x.is_number() || y.is_number() {
        return false;
    }
    // §7.2.13 step 2.b: BigInt-BigInt equality is numeric.
    // `Value::PartialEq`'s BigInt arm uses handle-offset
    // equality and is not spec-correct on its own; route here
    // to `numeric_eq` which reads the bodies through `heap`.
    if let (Some(a), Some(b)) = (x.as_big_int(), y.as_big_int()) {
        return a.numeric_eq(b, heap);
    }
    // §7.2.11 SameValueNonNumber for String: code-unit equality
    // through the heap. Derived `PartialEq` on `JsString` is
    // handle identity after Phase B, which is too strict here.
    if let (Some(a), Some(b)) = (x.as_string(heap), y.as_string(heap)) {
        return a.equals(b, heap);
    }
    // For every other variant `Value::PartialEq` matches the
    // spec's `SameValueNonNumber` reduction (identity for
    // heap-shared shapes).
    x == y
}

/// `IsStrictlyEqual(element, search)` for one fixed `search`, with the
/// comparison its type selects decided once: a scan over many elements then
/// compares words for a value strict equality compares by identity, numbers
/// as numbers, and string contents only after their handles and lengths
/// differ and agree.
#[derive(Clone, Copy)]
pub(crate) enum StrictMatcher {
    /// An Object, Symbol, Boolean, `null` or `undefined`: the same value word.
    Identity(u64),
    /// A Number other than NaN (NaN equals nothing).
    Number(f64),
    /// NaN.
    Never,
    /// A String: its word, length and contents.
    String(u64, crate::string::JsString),
    /// A BigInt: the general comparison.
    General(Value),
}

impl StrictMatcher {
    #[must_use]
    pub(crate) fn new(search: Value, heap: &otter_gc::GcHeap) -> Self {
        if let Some(number) = search.as_number() {
            let number = number.as_f64();
            return if number.is_nan() {
                Self::Never
            } else {
                Self::Number(number)
            };
        }
        if let Some(string) = search.as_string(heap) {
            return Self::String(search.to_bits(), string);
        }
        if search.is_big_int() {
            return Self::General(search);
        }
        Self::Identity(search.to_bits())
    }

    /// Whether `IsStrictlyEqual(element, search)` holds.
    #[inline]
    #[must_use]
    fn matches(&self, element: &Value, heap: &otter_gc::GcHeap) -> bool {
        match *self {
            Self::Identity(word) => element.to_bits() == word,
            Self::Number(number) => element.as_number().is_some_and(|e| e.as_f64() == number),
            Self::Never => false,
            Self::String(word, string) => {
                element.to_bits() == word
                    || element
                        .as_string(heap)
                        .is_some_and(|e| e.len() == string.len() && e.equals(string, heap))
            }
            Self::General(search) => is_strictly_equal(element, &search, heap),
        }
    }

    /// The first index of `values` holding a match, `Ok(None)` when none
    /// does, or `Err(index)` at a hole met before any match. One loop per
    /// comparison kind.
    pub(crate) fn scan(
        &self,
        values: impl Iterator<Item = Value>,
        heap: &otter_gc::GcHeap,
    ) -> Result<Option<usize>, usize> {
        fn first(
            values: impl Iterator<Item = Value>,
            mut matches: impl FnMut(&Value) -> bool,
        ) -> Result<Option<usize>, usize> {
            for (index, value) in values.enumerate() {
                if value.is_hole() {
                    return Err(index);
                }
                if matches(&value) {
                    return Ok(Some(index));
                }
            }
            Ok(None)
        }
        match *self {
            Self::Identity(word) => first(values, |value| value.to_bits() == word),
            Self::Number(number) => first(values, |value| {
                value.as_number().is_some_and(|e| e.as_f64() == number)
            }),
            Self::Never => first(values, |_| false),
            _ => first(values, |value| self.matches(value, heap)),
        }
    }
}

/// §7.2.15 IsStrictlyEqual ( x, y )
///
/// Returns a Boolean.
#[must_use]
pub fn is_strictly_equal(x: &Value, y: &Value, heap: &otter_gc::GcHeap) -> bool {
    if let (Some(a), Some(b)) = (x.as_number(), y.as_number()) {
        return number::strict_equals(a, b);
    }
    same_value_non_numeric(x, y, heap)
}

/// SameValue restricted to two `NumberValue` operands.
///
/// `+0` and `-0` are distinct; `NaN` matches `NaN`.
fn same_value_numeric(a: NumberValue, b: NumberValue) -> bool {
    if a.is_nan() && b.is_nan() {
        return true;
    }
    let af = a.as_f64();
    let bf = b.as_f64();
    if af == 0.0 && bf == 0.0 {
        // Sign-bit sensitive — `+0` and `-0` differ.
        return af.is_sign_negative() == bf.is_sign_negative();
    }
    af == bf
}

/// SameValueZero restricted to two `NumberValue` operands.
///
/// `+0` and `-0` collapse; `NaN` matches `NaN`.
fn same_value_zero_numeric(a: NumberValue, b: NumberValue) -> bool {
    if a.is_nan() && b.is_nan() {
        return true;
    }
    a.as_f64() == b.as_f64()
}

/// Non-proxy IsArray decision shared with noncollecting native calls.
/// A canonical array prototype keeps its own brand even in another realm.
pub(crate) fn has_array_brand(value: Value, heap: &otter_gc::GcHeap) -> bool {
    value.is_array()
        || value
            .as_object()
            .is_some_and(|object| crate::object::is_array_prototype(object, heap))
}

/// Depth cap for the §7.2.2 `IsArray` Proxy-target walk. A chain of
/// proxies-of-proxies has no spec bound; this guards against a runaway
/// (or cyclic) chain blowing the native stack.
const IS_ARRAY_MAX_PROXY_DEPTH: u32 = 1_000;

impl crate::Interpreter {
    /// §7.2.2 `IsArray(argument)`.
    ///
    /// # Algorithm
    /// 1. An Array body or lifetime-branded canonical Array prototype is an array.
    /// 2. A Proxy is an array iff its target is — recurse through
    ///    `[[ProxyTarget]]`. A revoked Proxy (`[[ProxyHandler]]` is null)
    ///    throws a `TypeError`.
    /// 3. Anything else is not an array.
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-isarray>
    pub(crate) fn is_array(&self, value: &Value) -> Result<bool, crate::VmError> {
        let mut current = *value;
        let mut depth = 0u32;
        loop {
            if has_array_brand(current, &self.gc_heap) {
                return Ok(true);
            }
            let Some(proxy) = current.as_proxy() else {
                return Ok(false);
            };
            if depth >= IS_ARRAY_MAX_PROXY_DEPTH {
                return Err(crate::VmError::StackOverflow {
                    limit: IS_ARRAY_MAX_PROXY_DEPTH,
                });
            }
            // §7.2.2 step 3.a — a revoked Proxy throws.
            if proxy.is_revoked(&self.gc_heap) {
                return Err(crate::VmError::TypeError);
            }
            current = proxy.target(&self.gc_heap);
            depth += 1;
        }
    }
}

/// Return `true` when `value` carries an internal `[[Call]]` slot.
///
/// Recognises every call-site shape the interpreter dispatches:
/// bytecode functions / closures, bound functions, native
/// callables, and class constructors. Objects with no `[[Call]]`
/// slot — plain objects, arrays, regexes, promises, collections —
/// answer `false`.
///
/// # See also
/// - <https://tc39.es/ecma262/#sec-iscallable>
#[must_use]
pub fn is_callable(value: &Value) -> bool {
    value.is_function()
        || value.is_closure()
        || value.is_bound_function()
        || value.is_native_function()
        || value.is_class_constructor()
        // §28.2.1.1 — a Proxy reports `[[Call]]` when its
        // handler defines `apply` (or via target inspection in
        // the wider machinery). Foundation: assume callable; the
        // dispatcher delegates non-callable targets to a proper
        // TypeError on actual call.
        || value.is_proxy()
}

/// §7.2.3 IsCallable with the heap in hand, so the two shapes
/// [`is_callable`] can only guess at answer exactly: an ordinary
/// object carrying a native `[[Call]]` slot is callable, and a Proxy
/// reports the `[[Call]]` it captured from its target at creation
/// (§10.5.15 step 7) instead of being assumed callable.
#[must_use]
pub fn is_callable_in_heap(value: &Value, heap: &otter_gc::GcHeap) -> bool {
    if let Some(proxy) = value.as_proxy() {
        return proxy.is_callable(heap);
    }
    if is_callable(value) {
        return true;
    }
    value
        .as_object()
        .is_some_and(|obj| crate::object::call_native(obj, heap).is_some())
}

/// Follow transparent constructor wrappers without entering JS. A revoked
/// proxy has no accessible target, which realm lookup reports as a TypeError.
pub(crate) fn constructor_target(mut value: Value, heap: &otter_gc::GcHeap) -> Option<Value> {
    loop {
        if let Some(bound) = value.as_bound_function() {
            value = bound.target(heap);
        } else if let Some(proxy) = value.as_proxy() {
            if proxy.is_revoked(heap) {
                return None;
            }
            value = proxy.target(heap);
        } else {
            return Some(value);
        }
    }
}

/// Return `true` when `value` carries an internal `[[Construct]]`
/// slot — i.e. it is admissible as the callee of `new` or
/// `Reflect.construct`.
///
/// # Algorithm
/// 1. `Value::ClassConstructor` always has `[[Construct]]`.
/// 2. `Value::Function { function_id }` and `Value::Closure { ... }`
///    have `[[Construct]]` iff the underlying bytecode `Function`
///    is **not** an arrow. The check needs the loaded
///    [`ExecutionContext`] for the function-table lookup.
/// 3. `Value::BoundFunction` inherits its target's status.
/// 4. Native functions and objects with native constructor slots use the
///    backing native function's constructability flag.
/// 5. A live proxy inherits its target's status.
/// 6. Every other shape returns `false`.
///
/// # See also
/// - <https://tc39.es/ecma262/#sec-isconstructor>
#[must_use]
pub fn is_constructor(value: &Value, context: &ExecutionContext, heap: &otter_gc::GcHeap) -> bool {
    let Some(value) = constructor_target(*value, heap) else {
        return false;
    };
    if value.is_class_constructor() {
        return true;
    }
    if let Some(native) = value.native_for_construct(heap) {
        return native.is_constructable(heap);
    }
    // §10.2.5 — only ordinary functions carry [[Construct]]:
    // arrows, generators, async functions and async generators are
    // not constructors.
    let ordinary_fn_is_ctor = |fid: u32| -> bool {
        let Ok(owner) = context.for_function(fid) else {
            return false;
        };
        if owner.function_is_arrow(fid) {
            return false;
        }
        owner
            .function(fid)
            .is_some_and(|f| !f.is_generator && !f.is_async)
    };
    if let Some(fid) = value.as_function() {
        return ordinary_fn_is_ctor(fid);
    }
    if let Some(closure) = value.as_closure(heap) {
        return ordinary_fn_is_ctor(closure.cached_function_id);
    }
    false
}

/// Outcome of ECMA-262 §7.2.14 `AbstractRelationalComparison`.
///
/// The spec returns `true` / `false` / `undefined`. The
/// `Undefined` variant signals that any of `<`, `<=`, `>`, `>=`
/// must answer `false` (NaN cascade or `BigInt`-vs-string parse
/// failure).
///
/// # See also
/// - <https://tc39.es/ecma262/#sec-abstract-relational-comparison>
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RelationalOutcome {
    /// Strict left-of-right ordering.
    LessThan,
    /// `false` arm — operands compared but not strictly less.
    NotLessThan,
    /// Either operand was NaN (Number) or a BigInt-vs-string parse
    /// failed. All four relational operators return `false` here.
    Undefined,
}

/// ECMA-262 §7.2.13 `IsLooselyEqual` (`x == y`) over operands that
/// are already primitives (the caller is expected to have run
/// `Op::ToPrimitive(default)` on each operand).
///
/// # Algorithm
/// 1. Same `Type(x) === Type(y)` → strict equality (handled by
///    [`Value::PartialEq`]).
/// 2. `null == undefined` → `true`.
/// 3. `Number x String` → ToNumber the string, then numeric
///    compare.
/// 4. `BigInt x String` → parse string as BigInt; mismatch → `false`.
/// 5. Boolean → Number coercion, then recurse.
/// 6. `BigInt x Number` → numeric compare with NaN / Infinity
///    handling.
///
/// # Invariants
/// - Caller has already coerced object operands through
///   `ToPrimitive(default)`. Reaching this function with an Object
///   operand returns `false` (no Object × primitive comparison
///   step left to take after the dispatcher's coercion).
///
/// # See also
/// - <https://tc39.es/ecma262/#sec-islooselyequal>
#[must_use]
pub fn is_loosely_equal(x: &Value, y: &Value, heap: &otter_gc::GcHeap) -> bool {
    // Step 1: same type → IsStrictlyEqual.
    let same_kind = (x.is_undefined() && y.is_undefined())
        || (x.is_null() && y.is_null())
        || (x.is_boolean() && y.is_boolean())
        || (x.is_number() && y.is_number())
        || (x.is_big_int() && y.is_big_int())
        || (x.is_string() && y.is_string())
        || (x.is_symbol() && y.is_symbol());
    if same_kind {
        return same_value_non_numeric_or_strict_numeric(x, y, heap);
    }

    // Step 2: null == undefined.
    if (x.is_null() && y.is_undefined()) || (x.is_undefined() && y.is_null()) {
        return true;
    }

    // Steps 4, 5: Number x String — ToNumber the string.
    if let (Some(n), Some(s)) = (x.as_number(), y.as_string(heap)) {
        let parsed = number::to_number_from_js_string(s, heap);
        return number::strict_equals(n, parsed);
    }
    if let (Some(s), Some(n)) = (x.as_string(heap), y.as_number()) {
        let parsed = number::to_number_from_js_string(s, heap);
        return number::strict_equals(n, parsed);
    }

    // Step 6, 8: Boolean → Number, then recurse.
    if let Some(b) = x.as_boolean() {
        let coerced = Value::number_i32(if b { 1 } else { 0 });
        return is_loosely_equal(&coerced, y, heap);
    }
    if let Some(b) = y.as_boolean() {
        let coerced = Value::number_i32(if b { 1 } else { 0 });
        return is_loosely_equal(x, &coerced, heap);
    }

    // StringToBigInt failure is unequal in both operand orders.
    if let (Some(big), Some(s)) = (x.as_big_int(), y.as_string(heap)) {
        return big
            .compare_string(s, heap)
            .is_some_and(std::cmp::Ordering::is_eq);
    }
    if let (Some(s), Some(big)) = (x.as_string(heap), y.as_big_int()) {
        return big
            .compare_string(s, heap)
            .is_some_and(std::cmp::Ordering::is_eq);
    }

    // Steps 13, 14: BigInt x Number.
    if let (Some(big), Some(num)) = (x.as_big_int(), y.as_number()) {
        return bigint_ops::equals_f64(heap, big, num.as_f64());
    }
    if let (Some(num), Some(big)) = (x.as_number(), y.as_big_int()) {
        return bigint_ops::equals_f64(heap, big, num.as_f64());
    }

    false
}

/// Spec `IsStrictlyEqual` for two operands of the same type as
/// determined by [`is_loosely_equal`] step 1.
///
/// Numbers use `number::strict_equals` so `NaN !== NaN` and
/// `+0 === -0`. BigInt-BigInt routes through `numeric_eq(heap)`
/// (handle-offset equality is not spec-correct). Every other
/// variant defers to `Value::PartialEq`.
fn same_value_non_numeric_or_strict_numeric(x: &Value, y: &Value, heap: &otter_gc::GcHeap) -> bool {
    if let (Some(a), Some(b)) = (x.as_number(), y.as_number()) {
        return number::strict_equals(a, b);
    }
    if let (Some(a), Some(b)) = (x.as_big_int(), y.as_big_int()) {
        return a.numeric_eq(b, heap);
    }
    // §7.2.13 step 1 / 2 string arm — code-unit content equality
    // through the heap; tagged-Value `PartialEq` is handle identity
    // and would return false for distinct allocations of the same
    // content.
    if let (Some(a), Some(b)) = (x.as_string(heap), y.as_string(heap)) {
        return a.equals(b, heap);
    }
    x == y
}

/// Invalid integer literals and NaN are unordered.
fn relational_order(order: Option<std::cmp::Ordering>) -> RelationalOutcome {
    match order {
        Some(std::cmp::Ordering::Less) => RelationalOutcome::LessThan,
        Some(_) => RelationalOutcome::NotLessThan,
        None => RelationalOutcome::Undefined,
    }
}

/// ECMA-262 §7.2.14 `AbstractRelationalComparison` over operands
/// that the caller has already coerced through
/// `Op::ToPrimitive(number)`.
///
/// # Algorithm
/// 1. Both operands `String` → lexicographic code-unit ordering.
/// 2. `BigInt x String` (and vice versa) → parse the string. On
///    parse failure, return `Undefined`.
/// 3. Otherwise both go through `ToNumeric`. Mixed `Number x BigInt`
///    compares numerically with NaN / `Infinity` handling.
///
/// `left_first` is the spec's evaluation-order flag — irrelevant
/// here because operands are already primitives.
///
/// # See also
/// - <https://tc39.es/ecma262/#sec-abstract-relational-comparison>
#[must_use]
pub fn abstract_relational_comparison(
    x: &Value,
    y: &Value,
    heap: &otter_gc::GcHeap,
) -> RelationalOutcome {
    // Fast path: two int32 SMIs (the dominant case in numeric loops) compare
    // directly, skipping the String / BigInt / ToNumeric ladder below. No NaN
    // or coercion is possible, so the result is never `Undefined`.
    if let (Some(a), Some(b)) = (x.as_i32(), y.as_i32()) {
        return if a < b {
            RelationalOutcome::LessThan
        } else {
            RelationalOutcome::NotLessThan
        };
    }
    // Step 1: both String → lexicographic.
    if let (Some(a), Some(b)) = (x.as_string(heap), y.as_string(heap)) {
        return match a.compare_lex(b, heap) {
            std::cmp::Ordering::Less => RelationalOutcome::LessThan,
            _ => RelationalOutcome::NotLessThan,
        };
    }
    // Step 2 / 3: BigInt x String.
    if let (Some(big), Some(s)) = (x.as_big_int(), y.as_string(heap)) {
        return relational_order(big.compare_string(s, heap));
    }
    if let (Some(s), Some(big)) = (x.as_string(heap), y.as_big_int()) {
        return relational_order(big.compare_string(s, heap).map(std::cmp::Ordering::reverse));
    }

    // Numeric coercion path.
    let lnum = to_numeric_for_compare(x, heap);
    let rnum = to_numeric_for_compare(y, heap);
    match (lnum, rnum) {
        (Some(NumericKind::Num(a)), Some(NumericKind::Num(b))) => match number::compare(a, b) {
            number::NumericOrdering::Less => RelationalOutcome::LessThan,
            number::NumericOrdering::Equal | number::NumericOrdering::Greater => {
                RelationalOutcome::NotLessThan
            }
            number::NumericOrdering::Unordered => RelationalOutcome::Undefined,
        },
        (Some(NumericKind::Big(a)), Some(NumericKind::Big(b))) => {
            relational_order(Some(a.compare(b, heap)))
        }
        (Some(NumericKind::Big(a)), Some(NumericKind::Num(b))) => {
            relational_order(bigint_ops::compare_to_f64(heap, a, b.as_f64()))
        }
        (Some(NumericKind::Num(a)), Some(NumericKind::Big(b))) => relational_order(
            bigint_ops::compare_to_f64(heap, b, a.as_f64()).map(std::cmp::Ordering::reverse),
        ),
        _ => RelationalOutcome::Undefined,
    }
}

/// Numeric union used by
/// [`abstract_relational_comparison`] and the binary-op runtime
/// in `lib.rs`. The two variants reflect §7.1.4 ToNumeric's
/// product type — Number for everything except BigInt.
pub enum NumericKind {
    /// Operand reduced to a Number (covers `Number`, `String`,
    /// `Boolean`, `null`, `undefined`).
    Num(NumberValue),
    /// Operand that is a BigInt.
    Big(crate::bigint::BigIntValue),
}

/// §7.1.4 ToNumeric over an already-primitive Value. Mirrors
/// the spec's per-type table: Number passes through, BigInt
/// passes through, String parses via `to_number_from_string`,
/// Boolean folds to 0/1, null → 0, undefined → NaN. Symbols
/// and any non-primitive variant return `None` so the caller
/// can surface a TypeError.
///
/// Spec: <https://tc39.es/ecma262/#sec-tonumeric>
pub fn to_numeric_kind(value: &Value, heap: &otter_gc::GcHeap) -> Option<NumericKind> {
    if let Some(n) = value.as_number() {
        Some(NumericKind::Num(n))
    } else if let Some(b) = value.as_big_int() {
        Some(NumericKind::Big(b))
    } else if let Some(s) = value.as_string(heap) {
        Some(NumericKind::Num(number::to_number_from_js_string(s, heap)))
    } else if let Some(b) = value.as_boolean() {
        Some(NumericKind::Num(NumberValue::from_i32(if b {
            1
        } else {
            0
        })))
    } else if value.is_null() {
        Some(NumericKind::Num(NumberValue::from_i32(0)))
    } else if value.is_undefined() {
        Some(NumericKind::Num(NumberValue::Double(f64::NAN)))
    } else {
        None
    }
}

fn to_numeric_for_compare(value: &Value, heap: &otter_gc::GcHeap) -> Option<NumericKind> {
    to_numeric_kind(value, heap)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::heap_read::RootCurrent as _;
    use crate::number::NumberValue;
    use crate::string::JsString;

    fn n(v: f64) -> Value {
        Value::number(NumberValue::Double(v))
    }

    fn fresh_heap() -> otter_gc::GcHeap {
        otter_gc::GcHeap::new().expect("gc heap")
    }

    #[test]
    fn same_value_distinguishes_signed_zeros() {
        let heap = fresh_heap();
        assert!(!same_value(&n(0.0), &n(-0.0), &heap));
        assert!(same_value_zero(&n(0.0), &n(-0.0), &heap));
    }

    #[test]
    fn nan_equal_under_both_helpers() {
        let heap = fresh_heap();
        let nan = n(f64::NAN);
        assert!(same_value(&nan, &nan, &heap));
        assert!(same_value_zero(&nan, &nan, &heap));
    }

    #[test]
    fn cross_kind_rejected() {
        let heap = fresh_heap();
        assert!(!same_value(&n(1.0), &Value::boolean(true), &heap));
        assert!(!same_value_zero(&n(1.0), &Value::boolean(true), &heap));
        assert!(!same_value(&Value::null(), &Value::undefined(), &heap));
    }

    #[test]
    fn bigint_string_comparison_uses_constructor_grammar_in_both_orders() {
        use crate::bigint::BigIntValue;
        use RelationalOutcome::{LessThan, NotLessThan, Undefined};
        let mut heap = fresh_heap();
        heap.set_gc_stress(1, false);
        let wide = "9".repeat(400);
        let lower = format!("{}8", "9".repeat(399));
        for (number, text, forward, reverse) in [
            ("0", "\u{feff} -000\u{a0}", NotLessThan, NotLessThan),
            ("0", "\u{2003}", NotLessThan, NotLessThan),
            ("15", "0xF", NotLessThan, NotLessThan),
            ("15", "+0xF", Undefined, Undefined),
            ("0", "-0b0", Undefined, Undefined),
            ("1", "++1", Undefined, Undefined),
            ("1", "1_0", Undefined, Undefined),
            ("-123", "-124", NotLessThan, LessThan),
            (
                "18446744073709551615",
                "0x10000000000000000",
                LessThan,
                NotLessThan,
            ),
            (
                "340282366920938463463374607431768211456",
                "0x100000000000000000000000000000000",
                NotLessThan,
                NotLessThan,
            ),
            (wide.as_str(), wide.as_str(), NotLessThan, NotLessThan),
            (wide.as_str(), lower.as_str(), NotLessThan, LessThan),
        ] {
            let scope = otter_gc::HandleScope::new(heap.handle_stack());
            let n = BigIntValue::from_decimal(&mut heap, number)
                .unwrap()
                .unwrap();
            let n = scope.local(n.handle(), &heap);
            let s = Value::string(JsString::from_str(text, &mut heap).unwrap());
            let n = Value::from_local(&heap, &n);
            let equal = forward == NotLessThan && reverse == NotLessThan;
            assert_eq!(is_loosely_equal(&n, &s, &heap), equal, "{number}, {text}");
            assert_eq!(is_loosely_equal(&s, &n, &heap), equal, "{text}, {number}");
            assert_eq!(abstract_relational_comparison(&n, &s, &heap), forward);
            assert_eq!(abstract_relational_comparison(&s, &n, &heap), reverse);
        }
    }

    #[test]
    fn strings_compare_by_content() {
        let mut heap = fresh_heap();
        let scope = otter_gc::HandleScope::new(heap.handle_stack());
        let hi1 = scope.local(JsString::from_str("hi", &mut heap).unwrap().handle(), &heap);
        let hi2 = scope.local(JsString::from_str("hi", &mut heap).unwrap().handle(), &heap);
        let bye = Value::string(JsString::from_str("bye", &mut heap).unwrap());
        let hi1 = Value::from_local(&heap, &hi1);
        let hi2 = Value::from_local(&heap, &hi2);
        assert!(same_value(&hi1, &hi2, &heap));
        assert!(!same_value(&hi1, &bye, &heap));
    }

    #[test]
    fn primitives_match() {
        let heap = fresh_heap();
        assert!(same_value(&Value::undefined(), &Value::undefined(), &heap));
        assert!(same_value(&Value::null(), &Value::null(), &heap));
        assert!(same_value(
            &Value::boolean(true),
            &Value::boolean(true),
            &heap
        ));
        assert!(!same_value(
            &Value::boolean(true),
            &Value::boolean(false),
            &heap
        ));
    }

    #[test]
    fn is_array_recognises_array_and_branded_array_prototypes() {
        let mut vm = crate::Interpreter::new().expect("fixture interpreter bootstrap");
        vm.gc_heap.set_gc_stress(0, false);
        let arr = Value::array(crate::array::alloc_array_old_for_fixture(&mut vm.gc_heap).unwrap());
        let obj =
            Value::object(crate::object::alloc_object_old_for_fixture(&mut vm.gc_heap).unwrap());
        assert!(vm.is_array(&arr).unwrap());
        assert!(!vm.is_array(&obj).unwrap());
        assert!(!vm.is_array(&Value::undefined()).unwrap());
        assert!(
            vm.is_array(&Value::object(vm.default_array_prototype().unwrap()))
                .unwrap()
        );
        vm.with_handle_scope(|vm, scope| {
            let prototype =
                vm.scoped_value(scope, Value::object(vm.default_array_prototype().unwrap()));
            let handler = vm.scoped_object(scope).unwrap();
            let proxy = vm.scoped_proxy(scope, prototype, handler).unwrap();
            let outer = vm.scoped_proxy(scope, proxy, handler).unwrap();
            assert!(vm.is_array(&vm.escape_scoped(outer)).unwrap());
            vm.escape_scoped(proxy)
                .as_proxy()
                .unwrap()
                .revoke(&mut vm.gc_heap);
            assert!(matches!(
                vm.is_array(&vm.escape_scoped(outer)),
                Err(crate::VmError::TypeError)
            ));
        });
    }

    #[test]
    fn is_callable_recognises_call_shapes() {
        let mut heap = otter_gc::GcHeap::new().expect("gc heap");
        assert!(is_callable(&Value::function(0)));
        assert!(!is_callable(&Value::object(
            crate::object::alloc_object_old_for_fixture(&mut heap).unwrap()
        )));
        assert!(!is_callable(&Value::undefined()));
    }
}
