//! `Array.prototype.*` interpreter-aware drivers.
//!
//! Every `Array.prototype` method is a [`NativeCtx`] native that
//! re-enters the matching `Interpreter::array_*` driver, so direct
//! `arr.m()` calls and `Array.prototype.m.call(...)` share one
//! implementation. The drivers run the spec algorithms with live VM
//! property operations (`Get`, `Set`, `LengthOfArrayLike`, species
//! constructors, callbacks, comparators, coercions).
//!
//! # See also
//! - <https://tc39.es/ecma262/#sec-properties-of-the-array-prototype-object>
//! - `docs/method-dispatch-refactor.md`
//!
//! # Contents
//! - [`ARRAY_PROTOTYPE_METHODS`] — JS-visible native method specs.
//! - `native_array_method` — null/undefined guard then driver dispatch.
//! - [indexed] owns the live element protocol and search ranges.
//! - [`push`] — handle-scoped append and generic `Set` across slab growth.
//! - `Interpreter::array_*` drivers for live generic Array semantics.
//!
//! # Invariants
//! - Generic methods begin with `ToObject(this)` and
//!   `LengthOfArrayLike` in the driver path.
//! - Named and symbol properties use ordinary shaped expando descriptors;
//!   lookup and setters retain the actual Array receiver.
//! - Live drivers use VM property operations so accessors, inherited
//!   indices, proxies, callbacks, and comparator calls re-enter through
//!   the active [`ExecutionContext`].
//! - Push receivers and every pending argument stay in handle slots through
//!   slab growth, length coercions, and reentrant setters.
//! - Species-created arrays and their receivers stay in the interpreter handle
//!   arena across every allocating property operation.
//! - Dense splice results use scoped element handles through result allocation;
//!   the scoped allocator owns runtime roots without rebuilding stack root lists.
//! - Fill and reverse root receivers and pending operands before length/index
//!   coercion and re-read them after reentrant operations.
//! - Reverse walks the full captured range, charging native work before each
//!   pair even when both indices are absent.
//! - Join snapshots only primitive dense elements; reentrant coercions keep
//!   indexed reads live and release their scoped roots on every error.
//! - String conversion roots its receiver across `join` and tag getters;
//!   fallback builtin classification precedes the observable tag read.
//! - [callbacks] owns callback iteration for ordinary and typed arrays.
//!   Callback bodies are opaque to these drivers. Every observable invocation
//!   uses the same callable entry, including numeric comparisons and reductions.
//! - Callback and comparator paths append above the current activation floor;
//!   sort operands live in traced anchors while merge buffers store only stable
//!   anchor indices.
//! - FindViaPredicate reads every visited index with Get, without HasProperty;
//!   callback methods that skip absent indices retain HasProperty before Get.
//! - The generic callback driver walks its full snapshotted length lazily, with
//!   a work/cancellation checkpoint before each index attempt, including holes.
//! - Flattening uses a bounded explicit stack with scoped roots; source nesting
//!   cannot exhaust the Rust stack, and every attempted index charges work.
//! - Pathological array-like lengths are guarded before any dense
//!   materialisation.

#![forbid(unsafe_code)]

use crate::heap_read::RootCurrent as _;
use otter_gc::raw::LocalTransfer as _;
pub(crate) mod callbacks;
mod flatten;
pub(crate) mod indexed;
mod join;
mod mutate;
mod push;
mod splice_discard;
pub(crate) use splice_discard::ArraySpeciesState;

#[cfg(test)]
mod species_rooting_tests;

#[cfg(test)]
mod join_rooting_tests;

#[cfg(test)]
mod mutate_tests;

use crate::ValueWindow;
use crate::native_abi::CommittedValueError;
pub(crate) use push::native_push;
use smallvec::SmallVec;

use crate::Value;
use crate::js_surface::{Attr, JsSurfaceError, MethodSpec};
use crate::number::NumberValue;
use crate::object::{self, PartialPropertyDescriptor};
use crate::string::JsString;
use crate::symbol::{WellKnown, WellKnownSymbols};
use crate::{
    ActivationStack, ExecutionContext, Interpreter, NativeCall, NativeCtx, NativeError, VmError,
};

/// Bound retained by materialization and probe paths in other Array drivers.
/// Generic callback and flattening drivers do not use this bound: every index
/// in their captured ToLength ranges owns an observable HasProperty/Get attempt.
const MAX_ARRAY_LIKE_PROBE_LEN: usize = 1 << 25;
const MAX_SPARSE_PREFIX_PROBE_LEN: usize = 1024;
const MAX_SAFE_ARRAY_LENGTH: usize = 9_007_199_254_740_991;

/// Order of the decimal renderings of two int32 values — `ToString` then
/// code-unit comparison (§7.2.13 IsLessThan on strings) without allocating.
/// Decimal digits and `-` are ASCII, so byte order equals code-unit order.
fn int32_lexicographic_order(x: i32, y: i32) -> std::cmp::Ordering {
    if x == y {
        return std::cmp::Ordering::Equal;
    }
    let mut x_buffer = itoa::Buffer::new();
    let mut y_buffer = itoa::Buffer::new();
    x_buffer
        .format(x)
        .as_bytes()
        .cmp(y_buffer.format(y).as_bytes())
}

/// Static `Array.prototype` method specs.
pub static ARRAY_PROTOTYPE_METHODS: &[MethodSpec] = &[
    method("push", 1, native_push),
    method("pop", 0, native_pop),
    method("shift", 0, native_shift),
    method("unshift", 1, native_unshift),
    method("slice", 2, native_slice),
    method("concat", 1, native_concat),
    method("join", 1, native_join),
    method("includes", 1, native_includes),
    method("indexOf", 1, native_index_of),
    method("lastIndexOf", 1, native_last_index_of),
    method("at", 1, native_at),
    method("reverse", 0, native_reverse),
    method("fill", 1, native_fill),
    method("flat", 0, native_flat),
    method("splice", 2, native_splice),
    method("sort", 1, native_sort),
    method("toString", 0, native_to_string),
    method("copyWithin", 2, native_copy_within),
    method("toReversed", 0, native_to_reversed),
    method("toSpliced", 2, native_to_spliced),
    method("toSorted", 1, native_to_sorted),
    method("with", 2, native_with),
    method("toLocaleString", 0, native_to_locale_string),
    method("keys", 0, native_keys_iter),
    method("values", 0, native_values_iter),
    method("entries", 0, native_entries_iter),
    method("forEach", 1, callbacks::native_for_each),
    method("map", 1, callbacks::native_map),
    method("filter", 1, callbacks::native_filter),
    method("some", 1, callbacks::native_some),
    method("every", 1, callbacks::native_every),
    method("find", 1, callbacks::native_find),
    method("findIndex", 1, callbacks::native_find_index),
    method("findLast", 1, callbacks::native_find_last),
    method("findLastIndex", 1, callbacks::native_find_last_index),
    method("reduce", 1, callbacks::native_reduce),
    method("reduceRight", 1, callbacks::native_reduce_right),
    method("flatMap", 1, callbacks::native_flat_map),
];

/// Installs `Array.prototype.values` and `Array.prototype[Symbol.iterator]`.
pub(crate) fn install_array_well_knowns_post_bootstrap(
    heap: &mut otter_gc::GcHeap,
    global: object::JsObject,
    well_known: &WellKnownSymbols,
) -> Result<(), JsSurfaceError> {
    let Some(array_ctor) = object::get(global, heap, "Array").and_then(|v| v.as_native_function())
    else {
        return Ok(());
    };
    let Some(descriptor) = array_ctor.own_property_descriptor(&*heap, "prototype") else {
        return Ok(());
    };
    let object::DescriptorKind::Data { value } = descriptor.kind else {
        return Ok(());
    };
    let Some(prototype) = value.as_object() else {
        return Ok(());
    };
    let scope = otter_gc::HandleScope::new(heap.handle_stack());
    let prototype = scope.local(prototype, heap);
    let values_fn =
        crate::native_function::NativeFunction::new_static(heap, "values", 0, native_values_iter)?;
    let values = scope.local(values_fn.handle(), heap);
    let mut prototype = prototype.for_store(heap);
    if !object::define_own_property_partial(
        &mut prototype,
        heap,
        "values",
        PartialPropertyDescriptor {
            value: Some(Value::from_local(heap, &values)),
            writable: Some(true),
            enumerable: Some(false),
            configurable: Some(true),
            ..Default::default()
        },
    )? {
        return Err(JsSurfaceError::DefinePropertyFailed("[[BuiltinProperty]]"));
    };
    if !object::define_own_symbol_property_partial(
        &mut prototype,
        heap,
        well_known.get(WellKnown::Iterator),
        PartialPropertyDescriptor {
            value: Some(Value::from_local(heap, &values)),
            writable: Some(true),
            enumerable: Some(false),
            configurable: Some(true),
            ..Default::default()
        },
    )? {
        return Err(JsSurfaceError::DefinePropertyFailed("[[SymbolProperty]]"));
    };
    install_array_unscopables(heap, prototype, well_known)?;
    Ok(())
}

/// §23.1.3.34 `Array.prototype[@@unscopables]` — a `null`-prototype
/// object whose own enumerable data properties (all `true`) name the
/// post-ES5 methods that a `with` statement must not bind. The list is
/// fixed by the spec; `with` itself is deliberately excluded. The
/// `@@unscopables` property is non-writable / non-enumerable /
/// configurable.
fn install_array_unscopables(
    heap: &mut otter_gc::GcHeap,
    prototype: object::JsObject,
    well_known: &WellKnownSymbols,
) -> Result<(), JsSurfaceError> {
    const UNSCOPABLES: &[&str] = &[
        "at",
        "copyWithin",
        "entries",
        "fill",
        "find",
        "findIndex",
        "findLast",
        "findLastIndex",
        "flat",
        "flatMap",
        "includes",
        "keys",
        "toReversed",
        "toSorted",
        "toSpliced",
        "values",
    ];
    let scope = otter_gc::HandleScope::new(heap.handle_stack());
    let prototype = scope.local(prototype, heap);
    let mut list = crate::ObjectBuilder::new(heap)?.build();
    if !object::set_prototype(&mut list, heap, None)? {
        return Err(JsSurfaceError::DefinePropertyFailed(
            "@@unscopables.[[Prototype]]",
        ));
    }
    for name in UNSCOPABLES {
        if !object::define_own_property_partial(
            &mut list,
            heap,
            name,
            PartialPropertyDescriptor {
                value: Some(Value::boolean(true)),
                writable: Some(true),
                enumerable: Some(true),
                configurable: Some(true),
                ..Default::default()
            },
        )? {
            return Err(JsSurfaceError::DefinePropertyFailed("[[BuiltinProperty]]"));
        };
    }
    let mut prototype = prototype.for_store(heap);
    if !object::define_own_symbol_property_partial(
        &mut prototype,
        heap,
        well_known.get(WellKnown::Unscopables),
        PartialPropertyDescriptor {
            value: Some(Value::object(list)),
            writable: Some(false),
            enumerable: Some(false),
            configurable: Some(true),
            ..Default::default()
        },
    )? {
        return Err(JsSurfaceError::DefinePropertyFailed("[[SymbolProperty]]"));
    };
    Ok(())
}

const fn method(
    name: &'static str,
    length: u8,
    call: for<'rt> fn(&mut NativeCtx<'rt>, ValueWindow<'_>) -> Result<Value, NativeError>,
) -> MethodSpec {
    MethodSpec {
        name,
        length,
        attrs: Attr::builtin_function(),
        call: NativeCall::Static(call),
    }
}

fn native_array_method(
    tag: ArrayMethodTag,
    ctx: &mut NativeCtx<'_>,
    args: ValueWindow<'_>,
) -> Result<Value, NativeError> {
    let name = tag.name();
    let receiver = ctx.this_value().get();
    // §22.1.3 step 1 — every generic `Array.prototype.*` opens with
    // `ToObject(this value)`, which throws a TypeError on `null` /
    // `undefined` (RequireObjectCoercible).
    if receiver.is_null() || receiver.is_undefined() {
        return Err(NativeError::TypeError {
            name,
            reason: "Array.prototype method called on null or undefined".to_string(),
        });
    }
    let Some(exec) = ctx.execution_context() else {
        return Err(NativeError::TypeError {
            name,
            reason: "Array.prototype method requires an execution context".to_string(),
        });
    };
    ctx.with_turn_parts(|interp, stack| {
        interp
            .array_live_method_dispatch(stack, exec, tag, receiver, args)
            .map_err(|err| err.into_native(interp, name))
    })
}
macro_rules! native_array {
    ($fn_name:ident, $tag:ident) => {
        pub(crate) fn $fn_name(
            ctx: &mut NativeCtx<'_>,
            args: ValueWindow<'_>,
        ) -> Result<Value, NativeError> {
            native_array_method(ArrayMethodTag::$tag, ctx, args)
        }
    };
}

native_array!(native_pop, Pop);
native_array!(native_shift, Shift);
native_array!(native_unshift, Unshift);
native_array!(native_slice, Slice);
native_array!(native_concat, Concat);
native_array!(native_join, Join);
native_array!(native_includes, Includes);
native_array!(native_index_of, IndexOf);
native_array!(native_last_index_of, LastIndexOf);
native_array!(native_at, At);
native_array!(native_reverse, Reverse);
native_array!(native_fill, Fill);
native_array!(native_flat, Flat);
native_array!(native_splice, Splice);
native_array!(native_sort, Sort);
native_array!(native_to_string, ToString);
native_array!(native_copy_within, CopyWithin);
native_array!(native_to_reversed, ToReversed);
native_array!(native_to_spliced, ToSpliced);
native_array!(native_to_sorted, ToSorted);
native_array!(native_with, With);
native_array!(native_to_locale_string, ToLocaleString);
native_array!(native_keys_iter, Keys);
native_array!(native_values_iter, Values);
native_array!(native_entries_iter, Entries);

/// Canonical method handled by the live array dispatcher. The same tag
/// supplies the invocation name and exact bootstrap function identity.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ArrayMethodTag {
    IndexOf,
    LastIndexOf,
    Includes,
    Join,
    ToString,
    ToLocaleString,
    Concat,
    Sort,
    Push,
    Pop,
    Shift,
    Unshift,
    At,
    Reverse,
    Fill,
    Flat,
    CopyWithin,
    Slice,
    Splice,
    ToReversed,
    ToSpliced,
    ToSorted,
    With,
    Keys,
    Values,
    Entries,
}

impl ArrayMethodTag {
    pub(crate) fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "indexOf" => Self::IndexOf,
            "lastIndexOf" => Self::LastIndexOf,
            "includes" => Self::Includes,
            "join" => Self::Join,
            "toString" => Self::ToString,
            "toLocaleString" => Self::ToLocaleString,
            "concat" => Self::Concat,
            "sort" => Self::Sort,
            "push" => Self::Push,
            "pop" => Self::Pop,
            "shift" => Self::Shift,
            "unshift" => Self::Unshift,
            "at" => Self::At,
            "reverse" => Self::Reverse,
            "fill" => Self::Fill,
            "flat" => Self::Flat,
            "copyWithin" => Self::CopyWithin,
            "slice" => Self::Slice,
            "splice" => Self::Splice,
            "toReversed" => Self::ToReversed,
            "toSpliced" => Self::ToSpliced,
            "toSorted" => Self::ToSorted,
            "with" => Self::With,
            "keys" => Self::Keys,
            "values" => Self::Values,
            "entries" => Self::Entries,
            _ => return None,
        })
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::IndexOf => "indexOf",
            Self::LastIndexOf => "lastIndexOf",
            Self::Includes => "includes",
            Self::Join => "join",
            Self::ToString => "toString",
            Self::ToLocaleString => "toLocaleString",
            Self::Concat => "concat",
            Self::Sort => "sort",
            Self::Push => "push",
            Self::Pop => "pop",
            Self::Shift => "shift",
            Self::Unshift => "unshift",
            Self::At => "at",
            Self::Reverse => "reverse",
            Self::Fill => "fill",
            Self::Flat => "flat",
            Self::CopyWithin => "copyWithin",
            Self::Slice => "slice",
            Self::Splice => "splice",
            Self::ToReversed => "toReversed",
            Self::ToSpliced => "toSpliced",
            Self::ToSorted => "toSorted",
            Self::With => "with",
            Self::Keys => "keys",
            Self::Values => "values",
            Self::Entries => "entries",
        }
    }

    pub(crate) const fn native_fn(self) -> crate::native_function::NativeFastFn {
        match self {
            Self::IndexOf => native_index_of,
            Self::LastIndexOf => native_last_index_of,
            Self::Includes => native_includes,
            Self::Join => native_join,
            Self::ToString => native_to_string,
            Self::ToLocaleString => native_to_locale_string,
            Self::Concat => native_concat,
            Self::Sort => native_sort,
            Self::Push => native_push,
            Self::Pop => native_pop,
            Self::Shift => native_shift,
            Self::Unshift => native_unshift,
            Self::At => native_at,
            Self::Reverse => native_reverse,
            Self::Fill => native_fill,
            Self::Flat => native_flat,
            Self::CopyWithin => native_copy_within,
            Self::Slice => native_slice,
            Self::Splice => native_splice,
            Self::ToReversed => native_to_reversed,
            Self::ToSpliced => native_to_spliced,
            Self::ToSorted => native_to_sorted,
            Self::With => native_with,
            Self::Keys => native_keys_iter,
            Self::Values => native_values_iter,
            Self::Entries => native_entries_iter,
        }
    }
}

/// §7.3.18 `LengthOfArrayLike(O)` with live `Get(O, "length")` semantics.
pub(crate) fn length_of_array_like(
    interp: &mut Interpreter,
    stack: &mut ActivationStack,
    context: &ExecutionContext,
    o: &Value,
) -> Result<usize, CommittedValueError> {
    if let Some(obj) = o.as_object()
        && let Some(s) = crate::object::string_data(obj, interp.gc_heap())
    {
        return Ok(s.len() as usize);
    }
    if let Some(arr) = o.as_array() {
        return Ok(crate::array::len(arr, interp.gc_heap()));
    }
    let len_val = interp.get_property(stack, context, *o, "length")?;
    crate::coerce::to_length_or_throw(interp, stack, context, &len_val)
}

impl Interpreter {
    /// Routes NativeCtx Array prototype calls to their live interpreter drivers.
    pub(crate) fn array_live_method_dispatch(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        tag: ArrayMethodTag,
        receiver: Value,
        args: ValueWindow<'_>,
    ) -> Result<Value, CommittedValueError> {
        // Both native frames and direct method calls publish a writable
        // argument window. Box first; only then read its relocated arguments.
        let receiver = if receiver.is_object_type() {
            receiver
        } else {
            self.box_primitive(receiver)
                .map_err(CommittedValueError::JavaScript)?
        };
        use ArrayMethodTag as T;
        match tag {
            T::IndexOf | T::LastIndexOf | T::Includes => {
                indexed::Family::Ordinary.search(self, stack, context, receiver, tag, args)
            }
            T::Join => {
                let separator_arg = args.first();
                self.array_join(stack, context, receiver, separator_arg)
            }
            T::ToString => self.array_to_string(stack, context, receiver),
            T::ToLocaleString => self.array_to_locale_string(stack, context, receiver, args),
            T::Concat => self.array_concat(stack, context, receiver, args),
            T::Sort => {
                let comparefn = args.argument(0);
                self.array_sort(stack, context, receiver, comparefn)
            }
            T::Push => self.array_push(stack, context, receiver, args),
            T::Pop => self.array_pop(stack, context, receiver),
            T::Shift => self.array_shift(stack, context, receiver),
            T::Unshift => self.array_unshift(stack, context, receiver, args),
            T::At => {
                let index = args.argument(0);
                self.array_at(stack, context, receiver, index)
            }
            T::Reverse => self.array_reverse(stack, context, receiver),
            T::Fill => {
                let value = args.argument(0);
                self.array_fill(stack, context, receiver, value, args)
            }
            T::Flat => {
                let depth = args.argument(0);
                self.array_flat(stack, context, receiver, depth)
            }
            T::CopyWithin => self.array_copy_within(stack, context, receiver, args),
            T::Slice => self.array_slice(stack, context, receiver, args),
            T::Splice => self.array_splice(stack, context, receiver, args),
            T::ToReversed => self.array_to_reversed(stack, context, receiver),
            T::ToSpliced => self.array_to_spliced(stack, context, receiver, args),
            T::ToSorted => {
                let comparefn = args.argument(0);
                self.array_to_sorted(stack, context, receiver, comparefn)
            }
            T::With => {
                let index = args.argument(0);
                let value = args.argument(1);
                self.array_with(stack, context, receiver, index, value)
            }
            T::Keys => self
                .array_iterator_method(context, receiver, "keys")
                .map_err(CommittedValueError::JavaScript),
            T::Values => self
                .array_iterator_method(context, receiver, "values")
                .map_err(CommittedValueError::JavaScript),
            T::Entries => self
                .array_iterator_method(context, receiver, "entries")
                .map_err(CommittedValueError::JavaScript),
        }
    }

    /// §23.1.3.1 live `Array.prototype.at`.
    pub(crate) fn array_at(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        receiver: Value,
        index: Value,
    ) -> Result<Value, CommittedValueError> {
        let o = if receiver.is_object_type() {
            receiver
        } else {
            self.box_primitive(receiver)
                .map_err(CommittedValueError::JavaScript)?
        };
        // `length` and the index coercion can run user code that collects:
        // the receiver and index are anchored and read back after each.
        let o_anchor = self.push_iteration_anchor(o) - 1;
        let index_anchor = self.push_iteration_anchor(index) - 1;
        let result = (|| {
            let o = self.iteration_anchor(o_anchor);
            let len = length_of_array_like(self, stack, context, &o)?;
            let index = self.iteration_anchor(index_anchor);
            let n = self.coerce_to_number(stack, context, &index)?.as_f64();
            let relative = if n.is_nan() {
                0.0
            } else if n.is_infinite() {
                n
            } else {
                n.trunc()
            };
            let actual = if relative < 0.0 {
                len as f64 + relative
            } else {
                relative
            };
            if !actual.is_finite() || actual < 0.0 || actual >= len as f64 {
                return Ok(Value::undefined());
            }
            let o = self.iteration_anchor(o_anchor);
            self.array_method_get_property(stack, context, o, &format_index_key(actual))
        })();
        self.pop_iteration_anchors_to(o_anchor);
        result
    }

    fn array_prototype_chain_has_indexed_property(
        &mut self,
        start: usize,
        end: usize,
    ) -> Result<bool, VmError> {
        if start >= end {
            return Ok(false);
        }
        let mut proto = self.constructor_prototype_value("Array")?;
        for _ in 0..object::PROTO_CHAIN_HARD_CAP {
            if proto.is_null() {
                return Ok(false);
            }
            let Some(obj) = proto.as_object() else {
                return Ok(true);
            };
            let has_indexed = object::with_properties(obj, self.gc_heap(), |props| {
                props.keys().any(|key| {
                    object::array_index_property_name(key)
                        .and_then(|idx| usize::try_from(idx).ok())
                        .is_some_and(|idx| (start..end).contains(&idx))
                })
            });
            if has_indexed {
                return Ok(true);
            }
            proto = object::prototype_value(obj, self.gc_heap()).unwrap_or(Value::null());
        }
        Ok(true)
    }

    /// §23.1.3.11 live `Array.prototype.flat`.
    /// §23.1.3.13 `Array.prototype.flat([depth])`.
    ///
    /// `A = ArraySpeciesCreate(O, 0)` then `FlattenIntoArray(A, O,
    /// sourceLen, 0, depthNum)`. The result honours the receiver's
    /// `@@species` constructor and installs each element via the
    /// observable `CreateDataPropertyOrThrow`.
    ///
    /// # See also
    /// - <https://tc39.es/ecma262/#sec-array.prototype.flat>
    pub(crate) fn array_flat(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        receiver: Value,
        depth_arg: Value,
    ) -> Result<Value, CommittedValueError> {
        self.with_handle_scope(|interp, scope| {
            let receiver = interp.scoped_value(scope, receiver);
            let depth_arg = interp.scoped_value(scope, depth_arg);
            // ToObject, LengthOfArrayLike and depth coercion may collect or
            // call user code. All pending inputs are rooted before the first
            // operation and each value is resolved at its next point of use.
            let current_receiver = interp.escape_scoped(receiver);
            let o = if current_receiver.is_object_type() {
                current_receiver
            } else {
                interp
                    .box_primitive(current_receiver)
                    .map_err(CommittedValueError::JavaScript)?
            };
            let o = interp.scoped_value(scope, o);
            let source = interp.escape_scoped(o);
            let source_len = length_of_array_like(interp, stack, context, &source)?;
            let current_depth = interp.escape_scoped(depth_arg);
            let depth = if current_depth.is_undefined() {
                1
            } else {
                let n = interp
                    .coerce_to_number(stack, context, &current_depth)?
                    .as_f64();
                if n.is_nan() || n <= 0.0 {
                    0
                } else if n.is_infinite() {
                    i64::MAX
                } else {
                    n.trunc() as i64
                }
            };
            let source = interp.escape_scoped(o);
            let target = interp.array_species_create(stack, context, source, 0)?;
            let target = interp.scoped_value(scope, target);
            let current_target = interp.escape_scoped(target);
            let current_source = interp.escape_scoped(o);
            interp.flatten_into_array(
                stack,
                context,
                current_target,
                current_source,
                source_len,
                0,
                depth,
                None,
            )?;
            Ok(interp.escape_scoped(target))
        })
    }

    /// §23.1.3.6 / §23.1.3.20 / §23.1.3.32 live Array iterator creation.
    pub(crate) fn array_iterator_method(
        &mut self,
        _context: &ExecutionContext,
        receiver: Value,
        kind: &str,
    ) -> Result<Value, VmError> {
        let o = if receiver.is_object_type() {
            receiver
        } else {
            self.box_primitive(receiver)?
        };
        // §23.1.5.1 CreateArrayIterator(O, kind). A real array uses the
        // dense `Array*` states (its own GC handle reflects mutation); a
        // generic array-like (e.g. an `arguments` object) holds a live
        // `ArrayLike` state so a `length` / element change between
        // `next()` calls is observed rather than snapshot at creation.
        if let Some(proxy) = o.as_proxy()
            && proxy.is_revoked(&self.gc_heap)
        {
            return Err(self.err_type(
                ("Cannot perform 'get' on a proxy that has been revoked".to_string()).into(),
            ));
        }
        // A Proxy receiver keeps the generic `ArrayLike` state: every
        // `length` / element read the closure performs is an observable
        // [[Get]] on the proxy, never a peek at its target array.
        let state = if let Some(arr) = o.as_array() {
            match kind {
                "keys" => crate::IteratorState::ArrayKey {
                    array: arr,
                    index: 0,
                },
                "entries" => crate::IteratorState::ArrayEntry {
                    array: arr,
                    index: 0,
                },
                _ => crate::IteratorState::Array {
                    array: arr,
                    index: 0,
                    origin: crate::BuiltinIteratorOrigin::Array,
                },
            }
        } else {
            let iter_kind = match kind {
                "keys" => crate::iterator_state::ArrayIterKind::Key,
                "entries" => crate::iterator_state::ArrayIterKind::Entry,
                _ => crate::iterator_state::ArrayIterKind::Value,
            };
            // §23.1.5.1 over a TypedArray receiver (`Array.prototype.values
            // .call(ta)`): the generic array iterator's per-step Get on a
            // canonical index resolves to the live element, and `length`
            // tracks the (possibly resizable) backing buffer. Use the live
            // TypedArray state so grow / shrink mid-iteration is observed,
            // instead of the object-only ArrayLike path (which reads `0`
            // for a TypedArray's length and yields nothing).
            if let Some(ta) = o.as_typed_array(&self.gc_heap) {
                crate::IteratorState::TypedArray {
                    typed_array: ta,
                    index: 0,
                    kind: iter_kind,
                }
            } else {
                crate::IteratorState::ArrayLike {
                    object: o,
                    index: 0,
                    kind: iter_kind,
                }
            }
        };
        self.alloc_runtime_iterator(state)
            .map(Value::iterator)
            .map_err(|_| self.err_type(("iterator allocation failed".to_string()).into()))
    }

    /// §23.1.3.36 `Array.prototype.toString`. Reads `Get(O, "join")`
    /// and calls it when callable; otherwise falls back to the
    /// `%Object.prototype.toString%` intrinsic — which must work even
    /// when the `toString` property has been deleted, so the result is
    /// computed directly rather than through a property lookup.
    pub(crate) fn array_to_string(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        receiver: Value,
    ) -> Result<Value, CommittedValueError> {
        self.with_handle_scope(|interp, scope| {
            let receiver_root = interp.scoped_value(scope, receiver);
            let receiver = interp.escape_scoped(receiver_root);
            let o = if receiver.is_object_type() {
                receiver
            } else {
                interp
                    .box_primitive(receiver)
                    .map_err(CommittedValueError::JavaScript)?
            };
            let object_root = interp.scoped_value(scope, o);
            let func = interp.get_property(stack, context, o, "join")?;
            let o = interp.escape_scoped(object_root);
            if interp.is_callable_runtime(&func) {
                return interp
                    .run_callable_sync_rooted(stack, Some(context), &func, o, SmallVec::new())
                    .map_err(CommittedValueError::completed_call);
            }
            interp.ordinary_object_to_string(stack, context, o)
        })
    }

    /// §20.1.3.6 `%Object.prototype.toString%`: root and box the receiver,
    /// classify its builtin tag, then read its observable `@@toStringTag`.
    /// Shared by the native entry and `Array.prototype.toString` fallback.
    pub(crate) fn ordinary_object_to_string(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        o: Value,
    ) -> Result<Value, CommittedValueError> {
        if let Some(result) = self.direct_object_to_string(o) {
            return result;
        }
        self.with_handle_scope(|interp, scope| {
            let input_root = interp.scoped_value(scope, o);
            let input = interp.escape_scoped(input_root);
            let receiver = if input.is_nullish() || input.is_hole() || input.is_object_type() {
                input
            } else {
                interp
                    .box_primitive(input)
                    .map_err(CommittedValueError::JavaScript)?
            };
            let receiver_root = interp.scoped_value(scope, receiver);
            let builtin_tag = crate::object_string_tag::builtin_tag(receiver, interp)
                .map_err(CommittedValueError::JavaScript)?;

            let tag_sym = interp.well_known_symbols().get(WellKnown::ToStringTag);
            let explicit = if receiver.is_nullish() || receiver.is_hole() {
                Value::undefined()
            } else {
                interp.get_scoped(
                    stack,
                    Some(context),
                    receiver_root,
                    &crate::VmPropertyKey::Symbol(tag_sym),
                )?
            };
            let tag = explicit
                .as_string(interp.gc_heap())
                .map(|s| s.to_lossy_string(interp.gc_heap()));
            if let Some(tag) = tag {
                let display = format!("[object {tag}]");
                JsString::from_str(&display, interp.gc_heap_mut())
                    .map(Value::string)
                    .map_err(|error| CommittedValueError::JavaScript(error.into()))
            } else {
                interp
                    .builtin_tag_string(builtin_tag)
                    .map_err(CommittedValueError::JavaScript)
            }
        })
    }

    /// `Object.prototype.toString` of a value whose `@@toStringTag` lookup runs
    /// nothing: a String, Number or Boolean primitive (whose wrapper owns no
    /// symbol, so the lookup starts at its prototype) or an ordinary object,
    /// over a chain of ordinary objects whose tags are absent or data. A
    /// builtin tag answers with its canonical interned result. `None` leaves
    /// every other value, and an accessor tag, to the specification steps.
    fn direct_object_to_string(&mut self, o: Value) -> Option<Result<Value, CommittedValueError>> {
        use crate::realm_intrinsics::Intrinsic;
        let first = if o.is_string() {
            self.realm_intrinsics().get(Intrinsic::StringPrototype)?
        } else if o.is_number() {
            self.realm_intrinsics().get(Intrinsic::NumberPrototype)?
        } else if o.is_boolean() {
            self.realm_intrinsics().get(Intrinsic::BooleanPrototype)?
        } else {
            o.as_object()?
        };
        let builtin = crate::object_string_tag::builtin_tag(o, self).ok()?;
        let heap = &self.gc_heap;
        let mut explicit = None;
        let mut link = Some(first);
        for _ in 0..object::PROTO_CHAIN_HARD_CAP {
            let Some(current) = link else { break };
            if !crate::object_statics::has_ordinary_own_lookup(current, heap)
                || object::state(current, heap).is_opaque()
            {
                return None;
            }
            match object::lookup_own_well_known_symbol(current, heap, WellKnown::ToStringTag) {
                object::PropertyLookup::Absent => {}
                object::PropertyLookup::Data { value, .. } => {
                    explicit = Some(value);
                    break;
                }
                object::PropertyLookup::Accessor { .. } => return None,
            }
            match object::prototype_value(current, heap) {
                None => link = None,
                Some(prototype) => link = Some(prototype.as_object()?),
            }
        }
        if let Some(tag) = explicit.and_then(|tag| tag.as_string(heap)) {
            let display = format!("[object {}]", tag.to_lossy_string(heap));
            return Some(
                JsString::from_str(&display, self.gc_heap_mut())
                    .map(Value::string)
                    .map_err(|error| CommittedValueError::JavaScript(error.into())),
            );
        }
        Some(
            self.builtin_tag_string(builtin)
                .map_err(CommittedValueError::JavaScript),
        )
    }

    /// §23.1.3.32 `Array.prototype.toLocaleString`. Unlike `toString`
    /// (which joins via `ToString`), each present element is stringified
    /// through `ToString(? Invoke(element, "toLocaleString"))`, so the
    /// element's own `toLocaleString` runs with the element as `this`
    /// (primitive elements stay primitive under a strict callee). A
    /// `null` / `undefined` element contributes nothing but the
    /// separator is still emitted between every position.
    pub(crate) fn array_to_locale_string(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        receiver: Value,
        args: ValueWindow<'_>,
    ) -> Result<Value, CommittedValueError> {
        self.with_handle_scope(|interp, scope| {
            let receiver_root = interp.scoped_value(scope, receiver);
            let argument_roots: Vec<_> = args
                .iter()
                .map(|value| interp.scoped_value(scope, value))
                .collect();

            // step 1 — array = ? ToObject(this value).
            let o = if receiver.is_object_type() {
                receiver
            } else {
                interp
                    .box_primitive(interp.escape_scoped(receiver_root))
                    .map_err(CommittedValueError::JavaScript)?
            };
            let array_root = interp.scoped_value(scope, o);
            // step 2 — len = ? LengthOfArrayLike(array).
            let current_array = interp.escape_scoped(array_root);
            let len = length_of_array_like(interp, stack, context, &current_array)?;
            // The list separator is implementation-defined; ECMA-402 absent,
            // use "," so `["",""].toLocaleString()` reports it consistently.
            const SEPARATOR: &str = ",";
            let cap = len.min(MAX_ARRAY_LIKE_PROBE_LEN);
            let mut r = String::new();
            for k in 0..cap {
                if k > 0 {
                    r.push_str(SEPARATOR);
                }
                // step 12.b — element = ? Get(array, ToString(k)).
                let element = interp.get_property(
                    stack,
                    context,
                    interp.escape_scoped(array_root),
                    &k.to_string(),
                )?;
                if element.is_undefined() || element.is_null() {
                    continue;
                }
                let element_root = interp.scoped_value(scope, element);
                // step 12.e — Invoke(element, "toLocaleString"): GetV resolves
                // the method (boxing a primitive only for the lookup), then
                // Call passes the original element as `this`.
                let method = interp.get_scoped(
                    stack,
                    Some(context),
                    element_root,
                    &crate::VmPropertyKey::String("toLocaleString"),
                )?;
                if !crate::abstract_ops::is_callable(&method) {
                    return Err(CommittedValueError::JavaScript(interp.err_type(
                        ("element's toLocaleString is not callable".to_string()).into(),
                    )));
                }
                // ECMA-402 §18.5.1 — the locales and options arguments are
                // forwarded to each element's toLocaleString, always as two
                // arguments (absent ones read as undefined).
                let forwarded: SmallVec<[Value; 8]> = smallvec::smallvec![
                    argument_roots
                        .first()
                        .map(|root| interp.escape_scoped(*root))
                        .unwrap_or(Value::undefined()),
                    argument_roots
                        .get(1)
                        .map(|root| interp.escape_scoped(*root))
                        .unwrap_or(Value::undefined()),
                ];
                let result = interp
                    .run_callable_sync_rooted(
                        stack,
                        Some(context),
                        &method,
                        interp.escape_scoped(element_root),
                        forwarded,
                    )
                    .map_err(CommittedValueError::completed_call)?;
                let s = interp.coerce_to_string(stack, context, &result)?;
                r.push_str(&s);
            }
            Ok(Value::string(
                JsString::from_str(&r, interp.gc_heap_mut())
                    .map_err(|error| CommittedValueError::JavaScript(error.into()))?,
            ))
        })
    }

    /// `concat` of a plain array without holes whose `ArraySpeciesCreate` is
    /// `%Array%`, over arguments that are such arrays or primitives, while no
    /// prototype on the arrays' chain defines `@@isConcatSpreadable` or an
    /// index: every `IsConcatSpreadable`, `HasProperty` and `Get` of the
    /// specification loop answers from the dense storage, so the result is
    /// the values' copy. `None` leaves every other case to the specification
    /// steps.
    fn dense_concat(
        &mut self,
        stack: &ActivationStack,
        receiver: Value,
        args: ValueWindow<'_>,
    ) -> Option<Result<Value, VmError>> {
        let heap = &self.gc_heap;
        let spreadable = crate::symbol::WellKnown::IsConcatSpreadable;
        let plain = |value: &Value| {
            value.as_array().is_some_and(|array| {
                crate::array::is_ordinary_dense(array, heap)
                    && crate::array::is_fully_dense(array, heap)
            })
        };
        if self.active_realm_id != 0
            || self.array_index_accessor_protector
            || !plain(&receiver)
            || !args
                .iter()
                .all(|argument| plain(&argument) || !argument.is_object_type())
            || [
                self.realm_intrinsics().array_prototype(),
                self.realm_intrinsics().object_prototype(),
            ]
            .iter()
            .any(|prototype| {
                prototype.is_none_or(|prototype| {
                    object::has_own_well_known_symbol(prototype, heap, spreadable)
                })
            })
            || !self.array_species_is_default()
        {
            return None;
        }
        let mut values: SmallVec<[Value; 8]> = SmallVec::new();
        for part in std::iter::once(receiver).chain(args.iter()) {
            match part.as_array() {
                Some(array) => crate::array::with_plain_dense_values(array, heap, |items| {
                    values.extend(items);
                })?,
                None => values.push(part),
            }
        }
        Some(self.alloc_stack_array(stack, values).map(Value::array))
    }

    /// §22.1.3.10.1 IsConcatSpreadable(O): a non-object is never spread;
    /// otherwise `Get(O, @@isConcatSpreadable)` decides when not
    /// undefined (ToBoolean), else `IsArray(O)`.
    fn is_concat_spreadable(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        e: Value,
    ) -> Result<bool, CommittedValueError> {
        self.with_handle_scope(|interp, scope| {
            let receiver_root = interp.scoped_value(scope, e);

            if !e.is_object_type() {
                return Ok(false);
            }
            let sym = interp
                .well_known_symbols()
                .get(WellKnown::IsConcatSpreadable);
            let spread = interp.get_scoped(
                stack,
                Some(context),
                receiver_root,
                &crate::VmPropertyKey::Symbol(sym),
            )?;
            if spread.is_undefined() {
                // §22.1.3.1.1 step 3 — fall back to IsArray(O), which per
                // §7.2.2 unwraps a Proxy to its target (throwing for a
                // revoked proxy) rather than only matching a bare Array.
                interp
                    .is_array(&interp.escape_scoped(receiver_root))
                    .map_err(CommittedValueError::JavaScript)
            } else {
                Ok(spread.to_boolean(interp.gc_heap()))
            }
        })
    }

    /// §23.1.3.1 concat loop body, appending directly onto the
    /// species-created result `a` starting at index `n`: a spreadable
    /// `e` contributes `CreateDataProperty(a, n+k, Get(E, k))` for each
    /// present index (absent indices advance `n` without a property),
    /// else `e` is appended as one element. The combined length must
    /// stay within `2**53 - 1` (TypeError otherwise). Returns the next
    /// write index.
    /// `e` and `a` are iteration-anchor indices, not raw values: every step
    /// below (the `@@isConcatSpreadable` read, length coercion, property
    /// probes, element reads, and the reentrant defines on the output) can
    /// allocate and scavenge, so the live handles are re-read from their
    /// collector-rewritten anchor slots after each one.
    fn concat_append_to(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        e_anchor: usize,
        a_anchor: usize,
        mut n: u64,
    ) -> Result<u64, CommittedValueError> {
        const MAX_SAFE: f64 = 9_007_199_254_740_991.0;
        const TOO_LONG: &str = "concatenated array length exceeds the maximum safe integer";
        let e = self.iteration_anchor(e_anchor);
        if self.is_concat_spreadable(stack, context, e)? {
            let e = self.iteration_anchor(e_anchor);
            let len = length_of_array_like(self, stack, context, &e)? as u64;
            if (n as f64) + (len as f64) > MAX_SAFE {
                return Err(CommittedValueError::JavaScript(
                    self.err_type(TOO_LONG.to_string().into()),
                ));
            }
            for k in 0..len {
                let key = k.to_string();
                let e = self.iteration_anchor(e_anchor);
                if self.ordinary_has_property_value(
                    stack,
                    Some(context),
                    e,
                    &crate::VmPropertyKey::String(&key),
                    0,
                )? {
                    let e = self.iteration_anchor(e_anchor);
                    let v = self.get_property(stack, context, e, &key)?;
                    let a = self.iteration_anchor(a_anchor);
                    self.create_data_property_or_throw(stack, context, a, &n.to_string(), v)?;
                }
                n += 1;
            }
        } else {
            if n as f64 >= MAX_SAFE {
                return Err(CommittedValueError::JavaScript(
                    self.err_type(TOO_LONG.to_string().into()),
                ));
            }
            let e = self.iteration_anchor(e_anchor);
            let a = self.iteration_anchor(a_anchor);
            self.create_data_property_or_throw(stack, context, a, &n.to_string(), e)?;
            n += 1;
        }
        Ok(n)
    }

    /// §23.1.3.2 live `Array.prototype.concat` over a generic receiver.
    pub(crate) fn array_concat(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        receiver: Value,
        args: ValueWindow<'_>,
    ) -> Result<Value, CommittedValueError> {
        if let Some(result) = self.dense_concat(stack, receiver, args) {
            return result.map_err(CommittedValueError::JavaScript);
        }
        self.with_handle_scope(|interp, scope| {
            let receiver = interp.scoped_value(scope, receiver);
            let arguments: Vec<_> = args
                .iter()
                .map(|value| interp.scoped_value(scope, value))
                .collect();
            let current_receiver = interp.escape_scoped(receiver);
            let o = if current_receiver.is_object_type() {
                current_receiver
            } else {
                interp
                    .box_primitive(current_receiver)
                    .map_err(CommittedValueError::JavaScript)?
            };
            // The established concat loop consumes anchor indices. Keep its
            // entire species/append/length extent inside the cleanup outcome,
            // including an abrupt species lookup or constructor completion.
            let o_anchor = interp.push_iteration_anchor(o) - 1;
            for argument in &arguments {
                interp.push_iteration_anchor(interp.escape_scoped(*argument));
            }
            let result = (|| {
                let current_receiver = interp.iteration_anchor(o_anchor);
                let a = interp.array_species_create(stack, context, current_receiver, 0)?;
                let a_anchor = interp.push_iteration_anchor(a) - 1;
                let mut n = interp.concat_append_to(stack, context, o_anchor, a_anchor, 0)?;
                for index in 0..arguments.len() {
                    n = interp.concat_append_to(
                        stack,
                        context,
                        o_anchor + 1 + index,
                        a_anchor,
                        n,
                    )?;
                }
                let a = interp.iteration_anchor(a_anchor);
                interp.array_set_property_throwing(
                    stack,
                    context,
                    a,
                    "length",
                    Value::number(NumberValue::from_f64(n as f64)),
                )?;
                Ok(interp.iteration_anchor(a_anchor))
            })();
            interp.pop_iteration_anchors_to(o_anchor);
            result
        })
    }

    /// §23.1.3.30.1 SortCompare(x, y, comparefn). `undefined` sorts to
    /// the end; with a comparefn the result is `ToNumber(comparefn(x,y))`
    /// (NaN → equal); otherwise the ToString lexicographic order.
    fn sort_compare(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        x_anchor: usize,
        y_anchor: usize,
        comparefn_anchor: usize,
    ) -> Result<std::cmp::Ordering, CommittedValueError> {
        use std::cmp::Ordering;
        let x = self.iteration_anchor(x_anchor);
        let y = self.iteration_anchor(y_anchor);
        let x_undef = x.is_undefined();
        let y_undef = y.is_undefined();
        if x_undef && y_undef {
            return Ok(Ordering::Equal);
        }
        if x_undef {
            return Ok(Ordering::Greater);
        }
        if y_undef {
            return Ok(Ordering::Less);
        }
        let comparefn = self.iteration_anchor(comparefn_anchor);
        if !comparefn.is_undefined() {
            let args: smallvec::SmallVec<[Value; 8]> = smallvec::smallvec![x, y];
            let r = self
                .run_callable_sync_rooted(
                    stack,
                    Some(context),
                    &comparefn,
                    Value::undefined(),
                    args,
                )
                .map_err(CommittedValueError::completed_call)?;
            let f = if let Some(f) = r.as_f64() {
                f
            } else {
                // A comparator result can be a young object whose ToNumber
                // invokes user code. Keep it in the directly traced anchor
                // arena while coercion allocates/re-enters, then release the
                // temporary slot on both normal and abrupt completion.
                let result_anchor = self.push_iteration_anchor(r) - 1;
                let result = self.iteration_anchor(result_anchor);
                let coerced = self
                    .coerce_to_number(stack, context, &result)
                    .map(|number| number.as_f64());
                self.pop_iteration_anchors_to(result_anchor);
                coerced?
            };
            return Ok(if f.is_nan() {
                Ordering::Equal
            } else if f < 0.0 {
                Ordering::Less
            } else if f > 0.0 {
                Ordering::Greater
            } else {
                Ordering::Equal
            });
        }
        // §23.1.3.30.2 SortCompare steps 5-11: ToString both operands, then
        // IsLessThan over WTF-16 code units. Two int32 values and two strings
        // need no coercion; their order is decided in place.
        let x = self.iteration_anchor(x_anchor);
        let y = self.iteration_anchor(y_anchor);
        if let (Some(x), Some(y)) = (x.as_i32(), y.as_i32()) {
            return Ok(int32_lexicographic_order(x, y));
        }
        if let (Some(x), Some(y)) = (x.as_string(&self.gc_heap), y.as_string(&self.gc_heap)) {
            return Ok(x.compare_lex(y, &self.gc_heap));
        }
        // ToString(x) may run user code or allocate before ToString(y): keep
        // its result in the traced anchor arena and re-read both afterwards.
        let xs = crate::coerce::to_js_string_or_throw(self, stack, context, &x)?;
        let xs_anchor = self.push_iteration_anchor(Value::string(xs)) - 1;
        let y = self.iteration_anchor(y_anchor);
        let ys = crate::coerce::to_js_string_or_throw(self, stack, context, &y);
        let xs = self.iteration_anchor(xs_anchor);
        self.pop_iteration_anchors_to(xs_anchor);
        let ys = ys?;
        let xs = xs
            .as_string(&self.gc_heap)
            .expect("anchored ToString result stays a string");
        Ok(xs.compare_lex(ys, &self.gc_heap))
    }

    /// Stable merge sort over directly traced item-anchor indices,
    /// propagating an abrupt completion from the comparator (Rust's
    /// `sort_by` cannot carry a `Result`).
    fn sort_merge(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        items: Vec<usize>,
        comparefn_anchor: usize,
    ) -> Result<Vec<usize>, CommittedValueError> {
        use std::cmp::Ordering;
        let n = items.len();
        if n <= 1 {
            return Ok(items);
        }
        let mut src = items;
        let mut dst = vec![0; n];
        let mut width = 1usize;
        while width < n {
            let mut start = 0usize;
            while start < n {
                let mid = (start + width).min(n);
                let end = (start + width.saturating_mul(2)).min(n);
                let (mut left, mut right, mut out) = (start, mid, start);
                while left < mid && right < end {
                    let order =
                        self.sort_compare(stack, context, src[left], src[right], comparefn_anchor)?;
                    // Stable: keep the left element on a tie.
                    if order != Ordering::Greater {
                        dst[out] = src[left];
                        left += 1;
                    } else {
                        dst[out] = src[right];
                        right += 1;
                    }
                    out += 1;
                }
                while left < mid {
                    dst[out] = src[left];
                    left += 1;
                    out += 1;
                }
                while right < end {
                    dst[out] = src[right];
                    right += 1;
                    out += 1;
                }
                start = end;
            }
            std::mem::swap(&mut src, &mut dst);
            width = width.saturating_mul(2);
        }
        Ok(src)
    }

    /// §23.1.3.30 live `Array.prototype.sort` over a generic receiver.
    pub(crate) fn array_sort(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        receiver: Value,
        comparefn: Value,
    ) -> Result<Value, CommittedValueError> {
        // §23.1.3.30 step 1 — comparefn must be undefined or callable.
        if !comparefn.is_undefined() && !self.is_callable_runtime(&comparefn) {
            return Err(CommittedValueError::JavaScript(self.err_type(
                ("Array.prototype.sort comparator is not a function".to_string()).into(),
            )));
        }
        // Root the comparator before boxing a primitive receiver: wrapper
        // allocation can scavenge a young closure before `O` exists.
        let anchor_base = self.push_iteration_anchor(comparefn) - 1;
        let comparefn_anchor = anchor_base;
        let o = if receiver.is_object_type() {
            Ok(receiver)
        } else {
            self.box_primitive(receiver)
                .map_err(CommittedValueError::JavaScript)
        };
        let o = match o {
            Ok(o) => o,
            Err(err) => {
                self.pop_iteration_anchors_to(anchor_base);
                return Err(err);
            }
        };
        // The receiver, comparator, and every collected item live in the
        // interpreter's directly traced anchor arena. The sort buffers carry
        // only stable indices into that arena, so a comparator/getter/setter
        // scavenge rewrites the values in place without materialising a roots
        // snapshot at each allocation boundary.
        let o_anchor = self.push_iteration_anchor(o) - 1;
        let result = (|| {
            let o = self.iteration_anchor(o_anchor);
            let len = length_of_array_like(self, stack, context, &o)?;
            let cap = len.min(MAX_ARRAY_LIKE_PROBE_LEN);
            // SortIndexedProperties: collect the present indexed values in
            // observable index order, re-reading O after every fallible step.
            let mut items: Vec<usize> = Vec::new();
            for k in 0..cap {
                let key = k.to_string();
                let o = self.iteration_anchor(o_anchor);
                if self.ordinary_has_property_value(
                    stack,
                    Some(context),
                    o,
                    &crate::VmPropertyKey::String(&key),
                    0,
                )? {
                    let o = self.iteration_anchor(o_anchor);
                    let item = self.get_property(stack, context, o, &key)?;
                    items.push(self.push_iteration_anchor(item) - 1);
                }
            }
            let item_count = items.len();
            let sorted = self.sort_merge(stack, context, items, comparefn_anchor)?;
            // §23.1.3.30 steps 8-9 — write the sorted prefix back with
            // `Set(O, j, v, true)` (so an own / inherited accessor setter
            // fires and a failed write throws), then `DeletePropertyOrThrow`
            // the trailing holes. Re-read both operands from their anchors
            // before each reentrant property operation.
            for (j, item_anchor) in sorted.into_iter().enumerate() {
                let key = j.to_string();
                let o = self.iteration_anchor(o_anchor);
                let item = self.iteration_anchor(item_anchor);
                let ok = if let Some(arr) = o.as_array() {
                    self.array_ordinary_set_own(stack, context, arr, &key, item)?
                } else {
                    self.array_set_property_throwing(stack, context, o, &key, item)?;
                    true
                };
                if !ok {
                    return Err(CommittedValueError::JavaScript(self.err_type(
                        (format!("Cannot assign to read only property '{key}' during sort")).into(),
                    )));
                }
            }
            for k in item_count..cap {
                let key = k.to_string();
                let o = self.iteration_anchor(o_anchor);
                let deleted = self.ordinary_delete_value(
                    stack,
                    context,
                    o,
                    &crate::VmPropertyKey::String(&key),
                    0,
                )?;
                if !deleted {
                    return Err(CommittedValueError::JavaScript(self.err_type(
                        (format!("Cannot delete property '{key}' during sort")).into(),
                    )));
                }
            }
            Ok(self.iteration_anchor(o_anchor))
        })();
        self.pop_iteration_anchors_to(anchor_base);
        result
    }

    /// `Set(O, "length", v, true)` — a `false` result (non-writable /
    /// frozen length) raises the spec TypeError.
    fn array_set_length_throwing(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        o: Value,
        len: f64,
    ) -> Result<(), CommittedValueError> {
        if let Some(arr) = o.as_array() {
            if !crate::array::length_writable(arr, self.gc_heap()) {
                return Err(CommittedValueError::JavaScript(self.err_type(
                    ("Cannot assign to read only property 'length' of object".to_string()).into(),
                )));
            }
        } else {
            return self.array_set_property_throwing(
                stack,
                context,
                o,
                "length",
                Value::number(NumberValue::from_f64(len)),
            );
        }
        let ok = self.ordinary_set_data_value(
            stack,
            context,
            o,
            &crate::VmPropertyKey::String("length"),
            Value::number(NumberValue::from_f64(len)),
            o,
            0,
        )?;
        if ok {
            Ok(())
        } else {
            Err(CommittedValueError::JavaScript(self.err_type(
                ("Cannot assign to read only property 'length' of object".to_string()).into(),
            )))
        }
    }

    pub(crate) fn array_set_property_throwing(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        o: Value,
        key: &str,
        value: Value,
    ) -> Result<(), CommittedValueError> {
        let ok = self.ordinary_set_data_value(
            stack,
            context,
            o,
            &crate::VmPropertyKey::String(key),
            value,
            o,
            0,
        )?;
        if ok {
            Ok(())
        } else {
            Err(CommittedValueError::JavaScript(self.err_type(
                (format!("Cannot assign to read only property '{key}' of object")).into(),
            )))
        }
    }

    fn array_delete_property_throwing(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        o: Value,
        key: &str,
    ) -> Result<(), CommittedValueError> {
        let deleted =
            self.ordinary_delete_value(stack, context, o, &crate::VmPropertyKey::String(key), 0)?;
        if deleted {
            Ok(())
        } else {
            Err(CommittedValueError::JavaScript(self.err_type(
                (format!("Cannot delete property '{key}'")).into(),
            )))
        }
    }

    fn array_relative_index(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        arg: Option<&Value>,
        default: f64,
        len: usize,
    ) -> Result<usize, CommittedValueError> {
        let n = match arg {
            None => default,
            Some(v) if v.is_undefined() => default,
            Some(v) => {
                let n = self.coerce_to_number(stack, context, v)?.as_f64();
                if n.is_nan() {
                    0.0
                } else if n.is_infinite() {
                    n
                } else {
                    n.trunc()
                }
            }
        };
        if n == f64::NEG_INFINITY {
            return Ok(0);
        }
        if n < 0.0 {
            Ok(((len as f64) + n).max(0.0) as usize)
        } else {
            Ok(n.min(len as f64) as usize)
        }
    }

    fn array_clamped_count(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        arg: &Value,
        max: usize,
    ) -> Result<usize, CommittedValueError> {
        let n = self.coerce_to_number(stack, context, arg)?.as_f64();
        if n.is_nan() || n <= 0.0 {
            return Ok(0);
        }
        if n.is_infinite() {
            return Ok(max);
        }
        Ok((n.trunc() as usize).min(max))
    }

    /// §23.1.3.23 live `Array.prototype.push` over a generic array-like receiver.
    /// §10.4.2 OrdinarySet for an array index / named own key with the
    /// array itself as the receiver. Unlike the dense write fast path it
    /// honours an inherited accessor setter on the prototype chain, an
    /// own non-writable property, and a non-extensible array — returning
    /// `false` so a `Set(..., Throw=true)` caller (e.g. `push`) can raise
    /// the spec `TypeError`.
    fn array_ordinary_set_own(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        arr: crate::array::JsArray,
        key: &str,
        value: Value,
    ) -> Result<bool, CommittedValueError> {
        let receiver = Value::array(arr);
        self.ordinary_set_data_value(
            stack,
            context,
            receiver,
            &crate::VmPropertyKey::String(key),
            value,
            receiver,
            0,
        )
    }

    /// §23.1.3.21 live `Array.prototype.pop` over a generic array-like receiver.
    pub(crate) fn array_pop(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        receiver: Value,
    ) -> Result<Value, CommittedValueError> {
        let o = if receiver.is_object_type() {
            receiver
        } else {
            self.box_primitive(receiver)
                .map_err(CommittedValueError::JavaScript)?
        };
        // Dense fast path (symmetric with `array_push`): a plain extensible
        // array with a writable `length` and no accessor/attribute override on
        // the last index truncates the dense vector and returns the tail element
        // directly — no `ToString(index)` key, no delete protocol. `array::pop`
        // handles holes/sparse correctly (returns `undefined`).
        if let Some(arr) = o.as_array() {
            let cur = crate::array::len(arr, self.gc_heap());
            // The last index must be a *present own* element: then `Get` and
            // `DeletePropertyOrThrow` resolve to the own slot and never consult
            // the prototype chain (a hole would make `Get` read an inherited
            // value — see the polluted-prototype test). `can_fast_fill_dense_range`
            // rules out an own accessor / non-configurable override + a
            // sealed/frozen array; `length_writable` guards the length write.
            if cur > 0
                && crate::array::has_own_element(arr, self.gc_heap(), cur - 1)
                && crate::array::length_writable(arr, self.gc_heap())
                && crate::array::can_fast_fill_dense_range(arr, self.gc_heap(), cur - 1, cur)
            {
                return Ok(crate::array::pop(arr, self.gc_heap_mut()));
            }
        }
        // Every step below can run user code that collects: the receiver and
        // the removed element are anchored and read back after each.
        let o_anchor = self.push_iteration_anchor(o) - 1;
        let element_anchor = self.push_iteration_anchor(Value::undefined()) - 1;
        let result = (|| {
            let o = self.iteration_anchor(o_anchor);
            let len = length_of_array_like(self, stack, context, &o)? as f64;
            if len == 0.0 {
                let o = self.iteration_anchor(o_anchor);
                self.array_set_length_throwing(stack, context, o, 0.0)?;
                return Ok(Value::undefined());
            }
            let new_len = len - 1.0;
            let key = format_index_key(new_len);
            let o = self.iteration_anchor(o_anchor);
            let element = self.get_property(stack, context, o, &key)?;
            self.set_iteration_anchor(element_anchor, element);
            let o = self.iteration_anchor(o_anchor);
            let deleted = self.ordinary_delete_value(
                stack,
                context,
                o,
                &crate::VmPropertyKey::String(&key),
                0,
            )?;
            if !deleted {
                return Err(CommittedValueError::JavaScript(
                    self.err_type((format!("Cannot delete property '{key}'")).into()),
                ));
            }
            let o = self.iteration_anchor(o_anchor);
            self.array_set_length_throwing(stack, context, o, new_len)?;
            Ok(self.iteration_anchor(element_anchor))
        })();
        self.pop_iteration_anchors_to(o_anchor);
        result
    }

    /// §23.1.3.26 live `Array.prototype.shift`.
    pub(crate) fn array_shift(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        receiver: Value,
    ) -> Result<Value, CommittedValueError> {
        let o = if receiver.is_object_type() {
            receiver
        } else {
            self.box_primitive(receiver)
                .map_err(CommittedValueError::JavaScript)?
        };
        // Dense fast path (symmetric with `array_pop`): a fully dense array with
        // a writable `length` and no accessor/attribute override slides the
        // element buffer down directly — no `ToString(index)` key and no
        // per-element get/set/delete protocol. `is_fully_dense` rules out holes,
        // which would otherwise make the spec's `Get` read an inherited value.
        if let Some(arr) = o.as_array()
            && ((!self.array_index_accessor_protector
                && crate::array::is_dense_over_length(arr, self.gc_heap()))
                || crate::array::is_fully_dense(arr, self.gc_heap()))
        {
            let cur = crate::array::len(arr, self.gc_heap());
            if cur > 0
                && crate::array::length_writable(arr, self.gc_heap())
                && crate::array::can_fast_fill_dense_range(arr, self.gc_heap(), 0, cur)
            {
                return Ok(crate::array::dense_shift(arr, self.gc_heap_mut()));
            }
        }
        // Every step below can run user code that collects: the receiver and
        // the first element are anchored and read back after each.
        let o_anchor = self.push_iteration_anchor(o) - 1;
        let first_anchor = self.push_iteration_anchor(Value::undefined()) - 1;
        let result = (|| {
            let o = self.iteration_anchor(o_anchor);
            let len = length_of_array_like(self, stack, context, &o)?;
            if len == 0 {
                let o = self.iteration_anchor(o_anchor);
                self.array_set_length_throwing(stack, context, o, 0.0)?;
                return Ok(Value::undefined());
            }
            let o = self.iteration_anchor(o_anchor);
            let first = self.get_property(stack, context, o, "0")?;
            self.set_iteration_anchor(first_anchor, first);
            let scan_len = len.min(MAX_ARRAY_LIKE_PROBE_LEN);
            for k in 1..scan_len {
                let from = k.to_string();
                let to = (k - 1).to_string();
                let o = self.iteration_anchor(o_anchor);
                let has = self.ordinary_has_property_value(
                    stack,
                    Some(context),
                    o,
                    &crate::VmPropertyKey::String(&from),
                    0,
                )?;
                let o = self.iteration_anchor(o_anchor);
                if has {
                    let value = self.get_property(stack, context, o, &from)?;
                    let o = self.iteration_anchor(o_anchor);
                    self.array_set_property_throwing(stack, context, o, &to, value)?;
                } else {
                    self.array_delete_property_throwing(stack, context, o, &to)?;
                }
            }
            let tail = format_index_key((len - 1) as f64);
            let o = self.iteration_anchor(o_anchor);
            self.array_delete_property_throwing(stack, context, o, &tail)?;
            let o = self.iteration_anchor(o_anchor);
            self.array_set_length_throwing(stack, context, o, (len - 1) as f64)?;
            Ok(self.iteration_anchor(first_anchor))
        })();
        self.pop_iteration_anchors_to(o_anchor);
        result
    }

    /// §23.1.3.34 live `Array.prototype.unshift`.
    pub(crate) fn array_unshift(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        receiver: Value,
        args: ValueWindow<'_>,
    ) -> Result<Value, CommittedValueError> {
        let o = if receiver.is_object_type() {
            receiver
        } else {
            self.box_primitive(receiver)
                .map_err(CommittedValueError::JavaScript)?
        };
        // Dense fast path (symmetric with `array_push`): inserting at the head
        // of a fully dense array slides the element buffer up directly. Like
        // `push` it creates fresh indices, so the indexed-accessor protector
        // gates it; unlike `push` the spec moves every existing element, which
        // is exactly what makes the generic path expensive.
        if let Some(arr) = o.as_array()
            && !self.array_index_accessor_protector
            && crate::array::is_fully_dense(arr, self.gc_heap())
        {
            let cur = crate::array::len(arr, self.gc_heap());
            if crate::array::length_writable(arr, self.gc_heap())
                && crate::array::can_fast_fill_dense_range(
                    arr,
                    self.gc_heap(),
                    cur,
                    cur + args.len(),
                )
            {
                // Copy the window before a reservation can reenter the GC.
                // The dense kernel owns relocation for this entire prefix.
                let mut values = args.iter().collect::<SmallVec<[Value; 8]>>();
                let new_len = crate::array::dense_unshift(arr, self.gc_heap_mut(), &mut values)
                    .map_err(VmError::from)
                    .map_err(CommittedValueError::JavaScript)?;
                return Ok(Value::number(NumberValue::from_f64(new_len as f64)));
            }
        }
        let len = length_of_array_like(self, stack, context, &o)?;
        let arg_count = args.len();
        if arg_count == 0 {
            self.array_set_length_throwing(stack, context, o, len as f64)?;
            return Ok(Value::number(NumberValue::from_f64(len as f64)));
        }
        let new_len = len as f64 + arg_count as f64;
        if new_len > 9_007_199_254_740_991.0 {
            return Err(CommittedValueError::JavaScript(self.err_type(
                ("Unshifting too many elements onto an array-like".to_string()).into(),
            )));
        }

        if len <= MAX_ARRAY_LIKE_PROBE_LEN {
            for k in (0..len).rev() {
                self.unshift_move_index(stack, context, o, k, arg_count)?;
            }
        } else {
            let mut candidates = self
                .unshift_sparse_candidates(o, len, arg_count)
                .map_err(CommittedValueError::JavaScript)?;
            while let Some(k) = candidates.pop_last() {
                self.unshift_move_index(stack, context, o, k, arg_count)?;
            }
        }

        for (j, value) in args.iter().enumerate() {
            self.array_set_property_throwing(stack, context, o, &j.to_string(), value)?;
        }
        self.array_set_length_throwing(stack, context, o, new_len)?;
        Ok(Value::number(NumberValue::from_f64(new_len)))
    }

    fn unshift_move_index(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        o: Value,
        from_index: usize,
        arg_count: usize,
    ) -> Result<(), CommittedValueError> {
        let from = format_index_key(from_index as f64);
        let to = format_index_key((from_index + arg_count) as f64);
        let has = self.ordinary_has_property_value(
            stack,
            Some(context),
            o,
            &crate::VmPropertyKey::String(&from),
            0,
        )?;
        if has {
            let value = self.get_property(stack, context, o, &from)?;
            self.array_set_property_throwing(stack, context, o, &to, value)
        } else {
            self.array_delete_property_throwing(stack, context, o, &to)
        }
    }

    fn unshift_sparse_candidates(
        &mut self,
        o: Value,
        len: usize,
        arg_count: usize,
    ) -> Result<std::collections::BTreeSet<usize>, VmError> {
        let mut indices = std::collections::BTreeSet::new();
        let mut current = o;
        let mut hops = 0usize;
        loop {
            collect_own_indices_below(self, &current, len.saturating_add(arg_count), &mut indices);
            if hops >= object::PROTO_CHAIN_HARD_CAP {
                break;
            }
            let proto = self.get_prototype_for_op(&current)?;
            if proto.is_null() || !proto.is_object_type() {
                break;
            }
            current = proto;
            hops += 1;
        }
        let mut candidates = std::collections::BTreeSet::new();
        for index in indices {
            if index < len {
                candidates.insert(index);
            }
            if index >= arg_count {
                let from = index - arg_count;
                if from < len {
                    candidates.insert(from);
                }
            }
        }
        Ok(candidates)
    }

    /// §23.1.3.4 live `Array.prototype.copyWithin`.
    pub(crate) fn array_copy_within(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        receiver: Value,
        args: ValueWindow<'_>,
    ) -> Result<Value, CommittedValueError> {
        let o = if receiver.is_object_type() {
            receiver
        } else {
            self.box_primitive(receiver)
                .map_err(CommittedValueError::JavaScript)?
        };
        let len = length_of_array_like(self, stack, context, &o)?;
        let to = self.array_relative_index(stack, context, args.first().as_ref(), 0.0, len)?;
        let from = self.array_relative_index(stack, context, args.get(1).as_ref(), 0.0, len)?;
        let final_index =
            self.array_relative_index(stack, context, args.get(2).as_ref(), len as f64, len)?;
        let count = final_index.saturating_sub(from).min(len.saturating_sub(to));
        if count == 0 {
            return Ok(o);
        }

        let backwards = from < to && to < from.saturating_add(count);
        // Each move's `[[Set]]` can allocate, so the receiver stays in a handle.
        self.with_handle_scope(|interp, scope| {
            let o_root = interp.scoped_value(scope, o);
            if count <= MAX_ARRAY_LIKE_PROBE_LEN {
                if backwards {
                    for offset in (0..count).rev() {
                        interp.copy_within_move_index(
                            stack,
                            context,
                            o_root,
                            from + offset,
                            to + offset,
                        )?;
                    }
                } else {
                    for offset in 0..count {
                        interp.copy_within_move_index(
                            stack,
                            context,
                            o_root,
                            from + offset,
                            to + offset,
                        )?;
                    }
                }
            } else {
                let o = interp.escape_scoped(o_root);
                let mut offsets = interp
                    .copy_within_sparse_offsets(o, len, from, to, count)
                    .map_err(CommittedValueError::JavaScript)?;
                if backwards {
                    while let Some(offset) = offsets.pop_last() {
                        interp.copy_within_move_index(
                            stack,
                            context,
                            o_root,
                            from + offset,
                            to + offset,
                        )?;
                    }
                } else {
                    for offset in offsets {
                        interp.copy_within_move_index(
                            stack,
                            context,
                            o_root,
                            from + offset,
                            to + offset,
                        )?;
                    }
                }
            }
            Ok(interp.escape_scoped(o_root))
        })
    }

    fn copy_within_move_index(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        o_root: crate::handles::Local<'_>,
        from_index: usize,
        to_index: usize,
    ) -> Result<(), CommittedValueError> {
        let from = format_index_key(from_index as f64);
        let to = format_index_key(to_index as f64);
        let o = self.escape_scoped(o_root);
        let has = self.array_method_has_property(stack, context, o, &from)?;
        let o = self.escape_scoped(o_root);
        if has {
            self.with_handle_scope(|interp, step| {
                let value = interp.array_method_get_property(stack, context, o, &from)?;
                let value = interp.scoped_value(step, value);
                let (o, value) = (interp.escape_scoped(o_root), interp.escape_scoped(value));
                interp.array_set_property_throwing(stack, context, o, &to, value)
            })
        } else {
            self.array_delete_property_throwing(stack, context, o, &to)
        }
    }

    fn array_method_has_property(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        o: Value,
        key: &str,
    ) -> Result<bool, CommittedValueError> {
        self.ordinary_has_property_value(
            stack,
            Some(context),
            o,
            &crate::VmPropertyKey::String(key),
            0,
        )
    }

    fn array_method_get_property(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        o: Value,
        key: &str,
    ) -> Result<Value, CommittedValueError> {
        self.get_property(stack, context, o, key)
    }

    fn copy_within_sparse_offsets(
        &mut self,
        o: Value,
        len: usize,
        from: usize,
        to: usize,
        count: usize,
    ) -> Result<std::collections::BTreeSet<usize>, VmError> {
        let mut indices = std::collections::BTreeSet::new();
        let mut current = o;
        let mut hops = 0usize;
        loop {
            collect_own_indices_below(self, &current, len, &mut indices);
            if hops >= object::PROTO_CHAIN_HARD_CAP {
                break;
            }
            let proto = self.get_prototype_for_op(&current)?;
            if proto.is_null() || !proto.is_object_type() {
                break;
            }
            current = proto;
            hops += 1;
        }

        let mut offsets = std::collections::BTreeSet::new();
        for index in indices {
            if index >= from && index < from.saturating_add(count) {
                offsets.insert(index - from);
            }
            if index >= to && index < to.saturating_add(count) {
                offsets.insert(index - to);
            }
        }
        Ok(offsets)
    }

    /// §23.1.3.28 live `Array.prototype.slice`.
    pub(crate) fn array_slice(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        receiver: Value,
        args: ValueWindow<'_>,
    ) -> Result<Value, CommittedValueError> {
        if let Some(result) = self.dense_slice(stack, receiver, args) {
            return result.map_err(CommittedValueError::JavaScript);
        }
        let o = if receiver.is_object_type() {
            receiver
        } else {
            self.box_primitive(receiver)
                .map_err(CommittedValueError::JavaScript)?
        };
        // Length/index coercion, species construction, and every copy
        // iteration can allocate and move the receiver and the result
        // array; park both in the handle arena and re-read from the
        // rooted slots before each use.
        self.with_handle_scope(|interp, scope| {
            let o_handle = interp.scoped_value(scope, o);
            let o_now = interp.escape_scoped(o_handle);
            let len = length_of_array_like(interp, stack, context, &o_now)?;
            let start =
                interp.array_relative_index(stack, context, args.first().as_ref(), 0.0, len)?;
            let final_index = interp.array_relative_index(
                stack,
                context,
                args.get(1).as_ref(),
                len as f64,
                len,
            )?;
            let count = final_index.saturating_sub(start);
            let o_now = interp.escape_scoped(o_handle);
            let a = interp.array_species_create(stack, context, o_now, count)?;
            let a_handle = interp.scoped_value(scope, a);
            if count <= MAX_ARRAY_LIKE_PROBE_LEN {
                for n in 0..count {
                    let o_now = interp.escape_scoped(o_handle);
                    let a_now = interp.escape_scoped(a_handle);
                    interp.slice_copy_index(stack, context, o_now, a_now, start + n, n)?;
                }
            } else {
                let o_now = interp.escape_scoped(o_handle);
                for n in interp
                    .slice_sparse_offsets(o_now, len, start, count)
                    .map_err(CommittedValueError::JavaScript)?
                {
                    let o_now = interp.escape_scoped(o_handle);
                    let a_now = interp.escape_scoped(a_handle);
                    interp.slice_copy_index(stack, context, o_now, a_now, start + n, n)?;
                }
            }
            let a_now = interp.escape_scoped(a_handle);
            interp.array_set_property_throwing(
                stack,
                context,
                a_now,
                "length",
                Value::number(NumberValue::from_f64(count as f64)),
            )?;
            Ok(interp.escape_scoped(a_handle))
        })
    }

    /// `slice` with Number or absent bounds of a receiver whose element
    /// reads are unobservable ([`Self::slice_source_range`]): nothing
    /// observable runs, so the result is a copy of the sliced values. `None`
    /// leaves every other case to the specification steps.
    fn dense_slice(
        &mut self,
        stack: &ActivationStack,
        receiver: Value,
        args: ValueWindow<'_>,
    ) -> Option<Result<Value, VmError>> {
        if self.active_realm_id != 0 {
            return None;
        }
        // `Some(None)` for an absent or undefined bound, which takes its
        // default; any non-Number leaves for ToIntegerOrInfinity.
        let bound = |value: Option<&Value>| match value {
            None => Some(None),
            Some(value) if value.is_undefined() => Some(None),
            Some(value) => value.as_f64().map(Some),
        };
        let (start, end) = (bound(args.first().as_ref())?, bound(args.get(1).as_ref())?);
        let range = move |length: usize| {
            let len = length as f64;
            let relative = |value: f64| {
                let integer = if value.is_nan() { 0.0 } else { value.trunc() };
                if integer < 0.0 {
                    (len + integer).max(0.0)
                } else {
                    integer.min(len)
                }
            };
            let start = start.map_or(0.0, relative) as usize;
            let end = end.map_or(len, relative) as usize;
            start..end.max(start)
        };
        if let Some(array) = receiver.as_array() {
            if !crate::array::is_ordinary_dense(array, &self.gc_heap)
                || !self.array_species_is_default()
            {
                return None;
            }
            return self
                .alloc_stack_rooted_array_slice(stack, array, range)
                .map(|result| result.map(Value::array));
        }
        let copied = self.slice_source_range(receiver, range)?;
        Some(self.alloc_stack_array(stack, copied).map(Value::array))
    }

    /// The elements `slice` reads from `receiver` in the index range
    /// `range` picks for its length, when none of those reads and no species
    /// lookup is observable: a plain array without holes in that range whose
    /// `ArraySpeciesCreate` is `%Array%`, or an unmodified arguments object
    /// (own data indices and `length`; not an Array, so its
    /// `ArraySpeciesCreate` is `ArrayCreate`).
    fn slice_source_range(
        &self,
        receiver: Value,
        range: impl FnOnce(usize) -> std::ops::Range<usize>,
    ) -> Option<SmallVec<[Value; 8]>> {
        let Some(array) = receiver.as_array() else {
            return self.with_arguments_range(receiver, range, |values| values.collect());
        };
        let heap = &self.gc_heap;
        if !crate::array::is_ordinary_dense(array, heap) || !self.array_species_is_default() {
            return None;
        }
        crate::array::with_plain_dense_range(array, heap, range, |values| values.collect())
    }

    /// `splice` of a plain array whose removed elements are present and whose
    /// `ArraySpeciesCreate` is `%Array%`, after argument coercion: no read or write
    /// of the specification loop is observable, so the dense storage slides
    /// once. `len` is the length the coercions saw; any change since, an
    /// unwritable `length`, an indexed accessor on a prototype or a range a
    /// direct write cannot fill leaves the specification steps (`None`).
    fn dense_splice(
        &mut self,
        scope: &crate::handles::HandleScope,
        receiver: Value,
        len: usize,
        start: usize,
        delete: usize,
        items: &[Value],
    ) -> Option<Result<Value, VmError>> {
        let plan = self.dense_splice_plan(receiver.as_array()?, items.len(), |live| {
            (live == len).then_some((start, delete))
        })?;
        let mut items: SmallVec<[Value; 8]> = SmallVec::from_slice(items);
        let mut removed = SmallVec::new();
        let spliced = plan.commit(
            &mut self.gc_heap,
            &mut items,
            Some(&mut removed),
            &mut |_| {},
        );
        Some(match spliced {
            Ok(()) => {
                let removed: SmallVec<[crate::handles::Local<'_>; 8]> = removed
                    .into_iter()
                    .map(|value| self.scoped_value(scope, value))
                    .collect();
                self.scoped_array_from(scope, &removed)
                    .map(|result| self.escape_scoped(result))
            }
            Err(error) => Err(error.into()),
        })
    }

    /// Whether `ArraySpeciesCreate` of a plain array of the active realm is
    /// `%Array%`: `%Array.prototype%.constructor` is `%Array%` and its
    /// `@@species` is the original getter, which answers `this`.
    fn array_species_is_default(&self) -> bool {
        if self.active_realm_id != 0 {
            return self.compute_array_species_default();
        }
        match self.array_species_default.get() {
            ArraySpeciesState::Default => return true,
            ArraySpeciesState::Custom => return false,
            ArraySpeciesState::Unknown => {}
        }
        let default = self.compute_array_species_default();
        self.array_species_default.set(if default {
            ArraySpeciesState::Default
        } else {
            ArraySpeciesState::Custom
        });
        default
    }

    /// [`Self::array_species_is_default`] from the intrinsics themselves.
    fn compute_array_species_default(&self) -> bool {
        let heap = &self.gc_heap;
        let (Some(prototype), Some(array)) = (
            self.realm_intrinsics().array_prototype(),
            self.realm_intrinsics()
                .callable(crate::IntrinsicCallKind::Array),
        ) else {
            return false;
        };
        let constructor = matches!(
            object::lookup_own(prototype, heap, "constructor"),
            object::PropertyLookup::Data { value, .. } if value == Value::native_function(array)
        );
        constructor
            && crate::realm_intrinsics::own_species_getter(array, heap)
                .is_some_and(|getter| getter.ptr_eq(&self.realm_intrinsics().array_species.get()))
    }

    fn slice_copy_index(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        from_object: Value,
        to_object: Value,
        from_index: usize,
        to_index: usize,
    ) -> Result<(), CommittedValueError> {
        // The has/get probes can run proxy traps and getters, and the
        // final define can grow the target — all allocating. Re-read
        // both objects (and the fetched value) from rooted slots
        // across those boundaries.
        self.with_handle_scope(|interp, scope| {
            let from_handle = interp.scoped_value(scope, from_object);
            let to_handle = interp.scoped_value(scope, to_object);
            let from = format_index_key(from_index as f64);
            let from_now = interp.escape_scoped(from_handle);
            if !interp.array_method_has_property(stack, context, from_now, &from)? {
                return Ok(());
            }
            let from_now = interp.escape_scoped(from_handle);
            let value = interp.array_method_get_property(stack, context, from_now, &from)?;
            let value_handle = interp.scoped_value(scope, value);
            let to = format_index_key(to_index as f64);
            let to_now = interp.escape_scoped(to_handle);
            let value_now = interp.escape_scoped(value_handle);
            interp.create_data_property_or_throw(stack, context, to_now, &to, value_now)
        })
    }

    fn array_species_create(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        original: Value,
        length: usize,
    ) -> Result<Value, CommittedValueError> {
        // Arrays of the default realm have no prototype override. An empty
        // sidecar and expando rule out an own constructor. The existing
        // species proof covers both inherited reads, including invalidation.
        if self.active_realm_id == 0
            && original
                .as_array()
                .is_some_and(|array| crate::array::is_ordinary_dense(array, &self.gc_heap))
            && self.array_species_is_default()
        {
            return self
                .array_create_with_length(original, length)
                .map_err(CommittedValueError::JavaScript);
        }
        self.with_handle_scope(|interp, scope| {
            let original_root = interp.scoped_value(scope, original);

            if !interp
                .is_array(&interp.escape_scoped(original_root))
                .map_err(CommittedValueError::JavaScript)?
            {
                return interp
                    .array_create_with_length(interp.escape_scoped(original_root), length)
                    .map_err(CommittedValueError::JavaScript);
            }
            let default_ctor = interp
                .realm_intrinsics()
                .callable(crate::IntrinsicCallKind::Array)
                .map(Value::native_function)
                .ok_or_else(|| interp.err_type(("%Array% intrinsic is missing".to_string()).into()))
                .map_err(CommittedValueError::JavaScript)?;
            let default_ctor_root = interp.scoped_value(scope, default_ctor);
            // §7.3.22 steps 5-6 — C = Get(original, "constructor"); when C
            // IS another realm's %Array% constructor it counts as the
            // default (the @@species read is skipped) and the result array
            // is created in the CURRENT realm. An explicit @@species value
            // is honoured verbatim even when it names a foreign %Array%.
            let c = interp.get_property(
                stack,
                context,
                interp.escape_scoped(original_root),
                "constructor",
            )?;
            if let Some(native) = c.as_native_function()
                && let Some(realm_global) = native.realm_global(&interp.gc_heap)
                && realm_global != interp.global_this()
                && crate::object::get(realm_global, &interp.gc_heap, "Array").is_some_and(|other| {
                    crate::abstract_ops::same_value(&other, &c, &interp.gc_heap)
                })
            {
                return interp
                    .array_create_with_length(interp.escape_scoped(original_root), length)
                    .map_err(CommittedValueError::JavaScript);
            }
            let constructor = if c.is_undefined() {
                interp.escape_scoped(default_ctor_root)
            } else if !c.is_object_type() {
                return Err(CommittedValueError::JavaScript(interp.err_type(
                    ("constructor property is not an object".to_string()).into(),
                )));
            } else {
                let constructor_root = interp.scoped_value(scope, c);
                let species_sym = interp
                    .well_known_symbols()
                    .get(crate::symbol::WellKnown::Species);
                let s = interp.get_scoped(
                    stack,
                    Some(context),
                    constructor_root,
                    &crate::VmPropertyKey::Symbol(species_sym),
                )?;
                if s.is_nullish() {
                    interp.escape_scoped(default_ctor_root)
                } else if crate::abstract_ops::is_constructor(&s, context, &interp.gc_heap) {
                    s
                } else {
                    return Err(CommittedValueError::JavaScript(interp.err_type(
                        ("Symbol.species value is not a constructor".to_string()).into(),
                    )));
                }
            };
            if crate::abstract_ops::same_value(
                &constructor,
                &interp.escape_scoped(default_ctor_root),
                &interp.gc_heap,
            ) {
                return interp
                    .array_create_with_length(interp.escape_scoped(original_root), length)
                    .map_err(CommittedValueError::JavaScript);
            }
            let argv: SmallVec<[Value; 8]> =
                smallvec::smallvec![Value::number(NumberValue::from_f64(length as f64))];
            interp
                .run_construct_sync_rooted(stack, context, &constructor, constructor, argv, 0)
                .map_err(CommittedValueError::completed_call)
        })
    }

    /// Default ArraySpeciesCreate storage uses the same rooted array owner as
    /// native builders. The original receiver and pending argument values enter
    /// the arena before prototype installation or length reservation can collect.
    /// The returned value is resolved after growth; no pre-growth body copy escapes.
    fn array_create_with_length(
        &mut self,
        receiver_root: Value,
        length: usize,
    ) -> Result<Value, VmError> {
        if length > u32::MAX as usize {
            return Err(self.err_range(("Invalid array length".to_string()).into()));
        }
        self.with_handle_scope(|interp, scope| {
            let _receiver = interp.scoped_value(scope, receiver_root);
            let array = interp.scoped_array(scope, length)?;
            Ok(interp.escape_scoped(array))
        })
    }

    /// `CreateDataProperty(target, idx, value)` specialised for an integer
    /// index, with a dense fast path.
    ///
    /// When `target` is an ordinary extensible array with no accessors, the
    /// new own data property is written straight into the dense backing via
    /// [`crate::array::define_index_value`] — no index stringification, no
    /// descriptor, no property-protocol walk. This is the write half of the
    /// `Array.prototype` callback fast path (`map` / `filter` building their
    /// result). Any other target (Proxy, subclass via `@@species`, frozen, or
    /// accessor-bearing array) falls back to the spec `[[DefineOwnProperty]]`.
    pub(crate) fn create_data_property_array_index(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        target: Value,
        idx: usize,
        value: Value,
    ) -> Result<(), CommittedValueError> {
        // The fast path is only sound for a genuinely fresh index: an extensible
        // ordinary array, no accessors, and nothing already at `idx`. A
        // pre-existing slot (e.g. an `@@species` result with a non-writable
        // index property) must go through `[[DefineOwnProperty]]`, which rejects
        // the redefinition exactly as `CreateDataProperty` requires.
        if let Some(arr) = target.as_array()
            && !crate::array::has_index_accessors(arr, self.gc_heap())
            && crate::array::is_extensible(arr, self.gc_heap())
            && !crate::array::has_own_element(arr, self.gc_heap(), idx)
        {
            crate::array::define_index_value(arr, self.gc_heap_mut(), idx, value)
                .map_err(VmError::from)
                .map_err(CommittedValueError::JavaScript)?;
            return Ok(());
        }
        let key = format_index_key(idx as f64);
        self.create_data_property_or_throw(stack, context, target, &key, value)
    }

    pub(crate) fn create_data_property_or_throw(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        target: Value,
        key: &str,
        value: Value,
    ) -> Result<(), CommittedValueError> {
        let descriptor = PartialPropertyDescriptor {
            value: Some(value),
            writable: Some(true),
            enumerable: Some(true),
            configurable: Some(true),
            ..Default::default()
        };
        let ok = self.define_own_property_value(
            stack,
            context,
            &target,
            &crate::VmPropertyKey::String(key),
            descriptor,
        )?;
        if ok {
            Ok(())
        } else {
            Err(CommittedValueError::JavaScript(self.err_type(
                (format!("Cannot create property '{key}'")).into(),
            )))
        }
    }

    fn slice_sparse_offsets(
        &mut self,
        o: Value,
        len: usize,
        start: usize,
        count: usize,
    ) -> Result<std::collections::BTreeSet<usize>, VmError> {
        let mut indices = std::collections::BTreeSet::new();
        let mut current = o;
        let mut hops = 0usize;
        loop {
            collect_own_indices_below(self, &current, len, &mut indices);
            if hops >= object::PROTO_CHAIN_HARD_CAP {
                break;
            }
            let proto = self.get_prototype_for_op(&current)?;
            if proto.is_null() || !proto.is_object_type() {
                break;
            }
            current = proto;
            hops += 1;
        }

        let mut offsets = std::collections::BTreeSet::new();
        for index in indices {
            if index >= start && index < start.saturating_add(count) {
                offsets.insert(index - start);
            }
        }
        Ok(offsets)
    }

    /// §23.1.3.31 live `Array.prototype.splice`.
    pub(crate) fn array_splice(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        receiver: Value,
        args: ValueWindow<'_>,
    ) -> Result<Value, CommittedValueError> {
        self.with_handle_scope(|interp, scope| {
            let original_receiver = interp.scoped_value(scope, receiver);
            let arguments: SmallVec<[crate::handles::Local<'_>; 8]> = args
                .iter()
                .map(|value| interp.scoped_value(scope, value))
                .collect();
            // Length and start/delete-count coercion precede species creation
            // and may re-enter JavaScript. Retain the receiver and every pending
            // insertion before any of those observable operations.
            let current_receiver = interp.escape_scoped(original_receiver);
            let o = if current_receiver.is_object_type() {
                current_receiver
            } else {
                interp
                    .box_primitive(current_receiver)
                    .map_err(CommittedValueError::JavaScript)?
            };
            let receiver = interp.scoped_value(scope, o);
            let current_receiver = interp.escape_scoped(receiver);
            let len = length_of_array_like(interp, stack, context, &current_receiver)?;
            let start_arg = arguments
                .first()
                .map(|argument| interp.escape_scoped(*argument));
            let actual_start = if arguments.is_empty() {
                0
            } else {
                interp.array_relative_index(stack, context, start_arg.as_ref(), 0.0, len)?
            };
            let insert_count = arguments.len().saturating_sub(2);
            let actual_delete_count = match arguments.len() {
                0 => 0,
                1 => len.saturating_sub(actual_start),
                _ => {
                    let count = interp.escape_scoped(arguments[1]);
                    interp.array_clamped_count(
                        stack,
                        context,
                        &count,
                        len.saturating_sub(actual_start),
                    )?
                }
            };
            let new_len = len
                .checked_sub(actual_delete_count)
                .and_then(|n| n.checked_add(insert_count))
                .ok_or_else(|| interp.err_type(("Invalid array length".to_string()).into()))
                .map_err(CommittedValueError::JavaScript)?;
            if new_len > 9_007_199_254_740_991usize {
                return Err(CommittedValueError::JavaScript(
                    interp.err_type(("Invalid array length".to_string()).into()),
                ));
            }
            let current_receiver = interp.escape_scoped(receiver);
            if let Some(removed) = interp.dense_splice(
                scope,
                current_receiver,
                len,
                actual_start,
                actual_delete_count,
                &arguments
                    .iter()
                    .skip(2)
                    .map(|argument| interp.escape_scoped(*argument))
                    .collect::<SmallVec<[Value; 8]>>(),
            ) {
                return removed.map_err(CommittedValueError::JavaScript);
            }
            let current_receiver = interp.escape_scoped(receiver);
            let removed = interp.array_species_create(
                stack,
                context,
                current_receiver,
                actual_delete_count,
            )?;
            let removed = interp.scoped_value(scope, removed);
            if actual_delete_count <= MAX_ARRAY_LIKE_PROBE_LEN
                || interp.escape_scoped(receiver).is_proxy()
            {
                let copy_count = actual_delete_count.min(MAX_ARRAY_LIKE_PROBE_LEN);
                for n in 0..copy_count {
                    let current_receiver = interp.escape_scoped(receiver);
                    let current_removed = interp.escape_scoped(removed);
                    interp.splice_copy_deleted_index(
                        stack,
                        context,
                        current_receiver,
                        current_removed,
                        actual_start + n,
                        n,
                    )?;
                }
            } else {
                let current_receiver = interp.escape_scoped(receiver);
                let offsets = interp
                    .splice_sparse_offsets(current_receiver, len, actual_start, actual_delete_count)
                    .map_err(CommittedValueError::JavaScript)?;
                for n in offsets {
                    let current_receiver = interp.escape_scoped(receiver);
                    let current_removed = interp.escape_scoped(removed);
                    interp.splice_copy_deleted_index(
                        stack,
                        context,
                        current_receiver,
                        current_removed,
                        actual_start + n,
                        n,
                    )?;
                }
            }
            let current_removed = interp.escape_scoped(removed);
            interp.array_set_property_throwing(
                stack,
                context,
                current_removed,
                "length",
                Value::number(NumberValue::from_f64(actual_delete_count as f64)),
            )?;

            if insert_count < actual_delete_count {
                let current_receiver = interp.escape_scoped(receiver);
                interp.splice_shift_left(
                    stack,
                    context,
                    current_receiver,
                    len,
                    actual_start,
                    actual_delete_count,
                    insert_count,
                )?;
            } else if insert_count > actual_delete_count {
                let current_receiver = interp.escape_scoped(receiver);
                interp.splice_shift_right(
                    stack,
                    context,
                    current_receiver,
                    len,
                    actual_start,
                    actual_delete_count,
                    insert_count,
                )?;
            }

            for (offset, argument) in arguments.iter().skip(2).enumerate() {
                let value = interp.escape_scoped(*argument);
                let key = format_index_key((actual_start + offset) as f64);
                let current_receiver = interp.escape_scoped(receiver);
                interp.array_set_property_throwing(
                    stack,
                    context,
                    current_receiver,
                    &key,
                    value,
                )?;
            }
            let current_receiver = interp.escape_scoped(receiver);
            interp.array_set_length_throwing(stack, context, current_receiver, new_len as f64)?;
            Ok(interp.escape_scoped(removed))
        })
    }

    fn splice_copy_deleted_index(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        from_object: Value,
        to_object: Value,
        from_index: usize,
        to_index: usize,
    ) -> Result<(), CommittedValueError> {
        // The has/get probes can run proxy traps and getters, and the
        // final define can grow the target — all allocating. Re-read
        // both objects (and the fetched value) from rooted slots
        // across those boundaries.
        self.with_handle_scope(|interp, scope| {
            let from_handle = interp.scoped_value(scope, from_object);
            let to_handle = interp.scoped_value(scope, to_object);
            let from = format_index_key(from_index as f64);
            let from_now = interp.escape_scoped(from_handle);
            if !interp.array_method_has_property(stack, context, from_now, &from)? {
                return Ok(());
            }
            let from_now = interp.escape_scoped(from_handle);
            let value = interp.array_method_get_property(stack, context, from_now, &from)?;
            let value_handle = interp.scoped_value(scope, value);
            let to = format_index_key(to_index as f64);
            let to_now = interp.escape_scoped(to_handle);
            let value_now = interp.escape_scoped(value_handle);
            interp.create_data_property_or_throw(stack, context, to_now, &to, value_now)
        })
    }

    fn splice_shift_left(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        o: Value,
        len: usize,
        actual_start: usize,
        actual_delete_count: usize,
        insert_count: usize,
    ) -> Result<(), CommittedValueError> {
        let shift = actual_delete_count - insert_count;
        let tail_count = len.saturating_sub(actual_start + actual_delete_count);
        // Every move/delete step is reentrant and allocating; park the
        // receiver in the handle arena and re-read it before each step so a
        // moving collection mid-loop cannot leave a stale carrier.
        self.with_handle_scope(|interp, scope| {
            let o_handle = interp.scoped_value(scope, o);
            if tail_count <= MAX_ARRAY_LIKE_PROBE_LEN {
                for k in actual_start..len.saturating_sub(actual_delete_count) {
                    let o_now = interp.escape_scoped(o_handle);
                    interp.splice_move_or_delete(
                        stack,
                        context,
                        o_now,
                        k + actual_delete_count,
                        k + insert_count,
                    )?;
                }
                for k in (len - shift)..len {
                    let key = format_index_key(k as f64);
                    let o_now = interp.escape_scoped(o_handle);
                    interp.array_delete_property_throwing(stack, context, o_now, &key)?;
                }
                return Ok(());
            }

            let o_now = interp.escape_scoped(o_handle);
            let candidates = interp
                .splice_shift_candidates(
                    o_now,
                    len,
                    actual_start,
                    actual_delete_count,
                    insert_count,
                )
                .map_err(CommittedValueError::JavaScript)?;
            for k in candidates {
                let o_now = interp.escape_scoped(o_handle);
                interp.splice_move_or_delete(
                    stack,
                    context,
                    o_now,
                    k + actual_delete_count,
                    k + insert_count,
                )?;
            }
            let o_now = interp.escape_scoped(o_handle);
            let own_indices = interp
                .splice_own_indices(o_now, len)
                .map_err(CommittedValueError::JavaScript)?;
            for k in own_indices.range((len - shift)..len) {
                let key = format_index_key(*k as f64);
                let o_now = interp.escape_scoped(o_handle);
                interp.array_delete_property_throwing(stack, context, o_now, &key)?;
            }
            Ok(())
        })
    }

    fn splice_shift_right(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        o: Value,
        len: usize,
        actual_start: usize,
        actual_delete_count: usize,
        insert_count: usize,
    ) -> Result<(), CommittedValueError> {
        let tail_count = len.saturating_sub(actual_start + actual_delete_count);
        // Same rooting contract as `splice_shift_left`: each step allocates,
        // so the receiver is re-read from the arena before every use.
        self.with_handle_scope(|interp, scope| {
            let o_handle = interp.scoped_value(scope, o);
            if tail_count <= MAX_ARRAY_LIKE_PROBE_LEN {
                for k in (actual_start..len.saturating_sub(actual_delete_count)).rev() {
                    let o_now = interp.escape_scoped(o_handle);
                    interp.splice_move_or_delete(
                        stack,
                        context,
                        o_now,
                        k + actual_delete_count,
                        k + insert_count,
                    )?;
                }
                return Ok(());
            }

            let o_now = interp.escape_scoped(o_handle);
            let candidates = interp
                .splice_shift_candidates(
                    o_now,
                    len,
                    actual_start,
                    actual_delete_count,
                    insert_count,
                )
                .map_err(CommittedValueError::JavaScript)?;
            for k in candidates.into_iter().rev() {
                let o_now = interp.escape_scoped(o_handle);
                interp.splice_move_or_delete(
                    stack,
                    context,
                    o_now,
                    k + actual_delete_count,
                    k + insert_count,
                )?;
            }
            Ok(())
        })
    }

    fn splice_move_or_delete(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        o: Value,
        from_index: usize,
        to_index: usize,
    ) -> Result<(), CommittedValueError> {
        let from = format_index_key(from_index as f64);
        let to = format_index_key(to_index as f64);
        // The has/get/set triple is reentrant and allocating; the receiver
        // is re-read from the arena between the observable steps.
        self.with_handle_scope(|interp, scope| {
            let o_handle = interp.scoped_value(scope, o);
            let o_now = interp.escape_scoped(o_handle);
            if interp.array_method_has_property(stack, context, o_now, &from)? {
                let o_now = interp.escape_scoped(o_handle);
                let value = interp.array_method_get_property(stack, context, o_now, &from)?;
                let o_now = interp.escape_scoped(o_handle);
                interp.array_set_property_throwing(stack, context, o_now, &to, value)
            } else {
                let o_now = interp.escape_scoped(o_handle);
                interp.array_delete_property_throwing(stack, context, o_now, &to)
            }
        })
    }

    fn splice_sparse_offsets(
        &mut self,
        o: Value,
        len: usize,
        start: usize,
        count: usize,
    ) -> Result<std::collections::BTreeSet<usize>, VmError> {
        let mut offsets = std::collections::BTreeSet::new();
        offsets.extend(0..count.min(MAX_SPARSE_PREFIX_PROBE_LEN));
        for index in self.splice_chain_indices(o, len)? {
            if index >= start && index < start.saturating_add(count) {
                offsets.insert(index - start);
            }
        }
        Ok(offsets)
    }

    fn splice_shift_candidates(
        &mut self,
        o: Value,
        len: usize,
        actual_start: usize,
        actual_delete_count: usize,
        insert_count: usize,
    ) -> Result<std::collections::BTreeSet<usize>, VmError> {
        let mut candidates = std::collections::BTreeSet::new();
        let tail_start = actual_start + actual_delete_count;
        let tail_end = len;
        let target_start = actual_start + insert_count;
        let target_end = len - actual_delete_count + insert_count;
        for index in self.splice_chain_indices(o, len.max(target_end))? {
            if index >= tail_start && index < tail_end {
                candidates.insert(index - actual_delete_count);
            }
            if index >= target_start && index < target_end {
                candidates.insert(index - insert_count);
            }
        }
        candidates.retain(|k| *k >= actual_start && *k < len.saturating_sub(actual_delete_count));
        Ok(candidates)
    }

    fn splice_chain_indices(
        &mut self,
        o: Value,
        len: usize,
    ) -> Result<std::collections::BTreeSet<usize>, VmError> {
        let mut indices = std::collections::BTreeSet::new();
        let mut current = o;
        let mut hops = 0usize;
        loop {
            collect_own_indices_below(self, &current, len, &mut indices);
            if hops >= object::PROTO_CHAIN_HARD_CAP {
                break;
            }
            let proto = self.get_prototype_for_op(&current)?;
            if proto.is_null() || !proto.is_object_type() {
                break;
            }
            current = proto;
            hops += 1;
        }
        Ok(indices)
    }

    fn splice_own_indices(
        &self,
        o: Value,
        len: usize,
    ) -> Result<std::collections::BTreeSet<usize>, VmError> {
        let mut indices = std::collections::BTreeSet::new();
        collect_own_indices_below(self, &o, len, &mut indices);
        Ok(indices)
    }

    /// §23.1.3.39 live `Array.prototype.toReversed`.
    pub(crate) fn array_to_reversed(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        receiver: Value,
    ) -> Result<Value, CommittedValueError> {
        let o = if receiver.is_object_type() {
            receiver
        } else {
            self.box_primitive(receiver)
                .map_err(CommittedValueError::JavaScript)?
        };
        // Each read can run user code that collects: the receiver and every
        // value read so far are anchored until the copy is built.
        let o_anchor = self.push_iteration_anchor(o) - 1;
        let result = (|| {
            let o = self.iteration_anchor(o_anchor);
            let len = length_of_array_like(self, stack, context, &o)?;
            self.ensure_change_by_copy_len(len)
                .map_err(CommittedValueError::JavaScript)?;
            let mut items = Vec::with_capacity(len);
            for k in 0..len {
                let from = format_index_key((len - k - 1) as f64);
                let o = self.iteration_anchor(o_anchor);
                let item = self.array_method_get_property(stack, context, o, &from)?;
                items.push(self.push_iteration_anchor(item) - 1);
            }
            let values = items
                .into_iter()
                .map(|anchor| self.iteration_anchor(anchor))
                .collect();
            self.array_create_from_dense_values(values)
                .map_err(CommittedValueError::JavaScript)
        })();
        self.pop_iteration_anchors_to(o_anchor);
        result
    }

    /// §23.1.3.40 live `Array.prototype.toSpliced`.
    pub(crate) fn array_to_spliced(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        receiver: Value,
        args: ValueWindow<'_>,
    ) -> Result<Value, CommittedValueError> {
        let o = if receiver.is_object_type() {
            receiver
        } else {
            self.box_primitive(receiver)
                .map_err(CommittedValueError::JavaScript)?
        };
        // Each coercion and read can run user code that collects: the
        // receiver and every value of the copy are anchored until it is
        // built. `args` is the call's rooted window.
        let o_anchor = self.push_iteration_anchor(o) - 1;
        let result = (|| {
            let o = self.iteration_anchor(o_anchor);
            let len = length_of_array_like(self, stack, context, &o)?;
            let actual_start =
                self.array_relative_index(stack, context, args.first().as_ref(), 0.0, len)?;
            let insert_count = args.len().saturating_sub(2);
            let skip_count = match args.len() {
                0 => 0,
                1 => len.saturating_sub(actual_start),
                _ => self.array_clamped_count(
                    stack,
                    context,
                    &args.at(1),
                    len.saturating_sub(actual_start),
                )?,
            };
            let new_len = len
                .checked_sub(skip_count)
                .and_then(|n| n.checked_add(insert_count))
                .ok_or_else(|| self.err_type(("Invalid array length".to_string()).into()))
                .map_err(CommittedValueError::JavaScript)?;
            if new_len > MAX_SAFE_ARRAY_LENGTH {
                return Err(CommittedValueError::JavaScript(
                    self.err_type(("Invalid array length".to_string()).into()),
                ));
            }
            self.ensure_change_by_copy_len(new_len)
                .map_err(CommittedValueError::JavaScript)?;

            let mut items = Vec::with_capacity(new_len);
            for k in 0..actual_start {
                let o = self.iteration_anchor(o_anchor);
                let item =
                    self.array_method_get_property(stack, context, o, &format_index_key(k as f64))?;
                items.push(self.push_iteration_anchor(item) - 1);
            }
            for inserted in args.iter().skip(2) {
                items.push(self.push_iteration_anchor(inserted) - 1);
            }
            for k in (actual_start + skip_count)..len {
                let o = self.iteration_anchor(o_anchor);
                let item =
                    self.array_method_get_property(stack, context, o, &format_index_key(k as f64))?;
                items.push(self.push_iteration_anchor(item) - 1);
            }
            let values = items
                .into_iter()
                .map(|anchor| self.iteration_anchor(anchor))
                .collect();
            self.array_create_from_dense_values(values)
                .map_err(CommittedValueError::JavaScript)
        })();
        self.pop_iteration_anchors_to(o_anchor);
        result
    }

    /// §23.1.3.41 live `Array.prototype.toSorted`.
    pub(crate) fn array_to_sorted(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        receiver: Value,
        comparefn: Value,
    ) -> Result<Value, CommittedValueError> {
        if !comparefn.is_undefined() && !self.is_callable_runtime(&comparefn) {
            return Err(CommittedValueError::JavaScript(self.err_type(
                ("Array.prototype.toSorted comparator is not a function".to_string()).into(),
            )));
        }
        let anchor_base = self.push_iteration_anchor(comparefn) - 1;
        let comparefn_anchor = anchor_base;
        let o = if receiver.is_object_type() {
            Ok(receiver)
        } else {
            self.box_primitive(receiver)
                .map_err(CommittedValueError::JavaScript)
        };
        let o = match o {
            Ok(o) => o,
            Err(err) => {
                self.pop_iteration_anchors_to(anchor_base);
                return Err(err);
            }
        };
        let o_anchor = self.push_iteration_anchor(o) - 1;
        let result = (|| {
            let o = self.iteration_anchor(o_anchor);
            let len = length_of_array_like(self, stack, context, &o)?;
            self.ensure_change_by_copy_len(len)
                .map_err(CommittedValueError::JavaScript)?;
            // `toSorted` reads every index (holes become undefined). Keep
            // each result directly traced and sort stable anchor indices.
            let mut items = Vec::with_capacity(len);
            for k in 0..len {
                let o = self.iteration_anchor(o_anchor);
                let item =
                    self.array_method_get_property(stack, context, o, &format_index_key(k as f64))?;
                items.push(self.push_iteration_anchor(item) - 1);
            }
            let sorted = self.sort_merge(stack, context, items, comparefn_anchor)?;
            // Building this host Vec cannot trigger a VM collection. The
            // array allocator traces the owned values while it allocates.
            let values = sorted
                .into_iter()
                .map(|anchor| self.iteration_anchor(anchor))
                .collect();
            self.array_create_from_dense_values(values)
                .map_err(CommittedValueError::JavaScript)
        })();
        self.pop_iteration_anchors_to(anchor_base);
        result
    }

    /// §23.1.3.42 live `Array.prototype.with`.
    pub(crate) fn array_with(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        receiver: Value,
        index: Value,
        value: Value,
    ) -> Result<Value, CommittedValueError> {
        let o = if receiver.is_object_type() {
            receiver
        } else {
            self.box_primitive(receiver)
                .map_err(CommittedValueError::JavaScript)?
        };
        // Each coercion and read can run user code that collects: the
        // receiver, the arguments and every value of the copy are anchored
        // until it is built.
        let o_anchor = self.push_iteration_anchor(o) - 1;
        let index_anchor = self.push_iteration_anchor(index) - 1;
        let value_anchor = self.push_iteration_anchor(value) - 1;
        let result = (|| {
            let o = self.iteration_anchor(o_anchor);
            let len = length_of_array_like(self, stack, context, &o)?;
            self.ensure_change_by_copy_len(len)
                .map_err(CommittedValueError::JavaScript)?;
            let index = self.iteration_anchor(index_anchor);
            let actual = self.array_relative_index_strict(stack, context, &index, len)?;
            let mut items = Vec::with_capacity(len);
            for k in 0..len {
                if k == actual {
                    items.push(value_anchor);
                } else {
                    let o = self.iteration_anchor(o_anchor);
                    let item = self.array_method_get_property(
                        stack,
                        context,
                        o,
                        &format_index_key(k as f64),
                    )?;
                    items.push(self.push_iteration_anchor(item) - 1);
                }
            }
            let values = items
                .into_iter()
                .map(|anchor| self.iteration_anchor(anchor))
                .collect();
            self.array_create_from_dense_values(values)
                .map_err(CommittedValueError::JavaScript)
        })();
        self.pop_iteration_anchors_to(o_anchor);
        result
    }

    fn ensure_change_by_copy_len(&self, len: usize) -> Result<(), VmError> {
        if len > u32::MAX as usize || len > MAX_ARRAY_LIKE_PROBE_LEN {
            return Err(self.err_range(("Invalid array length".to_string()).into()));
        }
        Ok(())
    }

    fn array_relative_index_strict(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        arg: &Value,
        len: usize,
    ) -> Result<usize, CommittedValueError> {
        let n = self.coerce_to_number(stack, context, arg)?.as_f64();
        let relative = if n.is_nan() {
            0.0
        } else if n.is_infinite() {
            n
        } else {
            n.trunc()
        };
        let actual = if relative < 0.0 {
            len as f64 + relative
        } else {
            relative
        };
        if !actual.is_finite() || actual < 0.0 || actual >= len as f64 {
            return Err(CommittedValueError::JavaScript(
                self.err_range(("index out of range".to_string()).into()),
            ));
        }
        Ok(actual as usize)
    }

    pub(crate) fn array_create_from_dense_values(
        &mut self,
        mut values: Vec<Value>,
    ) -> Result<Value, VmError> {
        if values.len() > u32::MAX as usize {
            return Err(self.err_range(("Invalid array length".to_string()).into()));
        }
        let array = self.alloc_array_from_pending(&mut values)?;
        Ok(Value::array(array))
    }
}

/// Format an array index that may exceed `u32` (`length` runs to
/// `2**53 - 1`) as its canonical decimal string for use as a property
/// key, avoiding the float exponent form `to_string` would produce.
fn format_index_key(n: f64) -> String {
    if (0.0..9_007_199_254_740_992.0).contains(&n) && n.fract() == 0.0 {
        (n as u64).to_string()
    } else {
        crate::number::NumberValue::from_f64(n).to_display_string()
    }
}

/// Add the own indexed keys (`< len`) of a single value to `indices`.
/// Covers dense arrays (non-hole element positions), string primitives
/// / wrappers (code-unit indices), and ordinary objects (numeric keys
/// in the property bag). Does not walk the prototype chain.
fn collect_own_indices_below(
    interp: &Interpreter,
    value: &Value,
    len: usize,
    indices: &mut std::collections::BTreeSet<usize>,
) {
    let heap = interp.gc_heap();
    if let Some(arr) = value.as_array() {
        let alen = crate::array::len(arr, heap).min(len);
        crate::array::with_elements(arr, heap, |els| {
            for (i, v) in els.iter().enumerate().take(alen) {
                if !v.is_hole() {
                    indices.insert(i);
                }
            }
        });
        return;
    }
    // A TypedArray's elements live in the backing buffer, not in object
    // own data slots, so the generic walk below misses them. Every
    // in-bounds canonical index `< len` is present (`Get` returns the
    // element), so add the live element range directly.
    if let Some(ta) = value.as_typed_array(heap) {
        if !ta.is_out_of_bounds(heap) {
            for i in 0..ta.length(heap).min(len) {
                indices.insert(i);
            }
        }
        return;
    }
    if let Some(obj) = value.as_object() {
        if let Some(s) = crate::object::string_data(obj, heap) {
            for i in 0..(s.len() as usize).min(len) {
                indices.insert(i);
            }
        }
        crate::object::with_properties(obj, heap, |p| {
            for k in p.keys() {
                if let Ok(i) = k.parse::<usize>()
                    && i < len
                {
                    indices.insert(i);
                }
            }
        });
        return;
    }
    if let Some(s) = value.as_string(heap) {
        for i in 0..(s.len() as usize).min(len) {
            indices.insert(i);
        }
    }
}
