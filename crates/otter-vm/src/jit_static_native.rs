//! Identity and leaf-entry declarations for guarded static-native JIT calls.
//!
//! Ordinary-call feedback records one runtime-stub id after resolving an exact
//! bootstrap native. This module is the single neutral registry joining that
//! JavaScript-callable identity to its leaf ABI entry and exact supported
//! argument count; generated code does not maintain a second builtin taxonomy.
//!
//! # Contents
//! - [`JitLeafBuiltin`] binds a callable to its generated entry and optional register operation.
//! - [`JitBuiltinReduction`] — the graph operation a guarded call of a row
//!   lowers to ahead of its leaf, and [`JitNumberTest`] for `Number.is*`.
//! - [`math_leaf_stub`] resolves each numeric declaration to its boxed entry.
//! - [`jit_static_call_target`] — exact callable classification for feedback.
//! - [`jit_leaf_builtin`] and [`jit_static_call_ref`] — compile-time lookup.
//!
//! # Invariants
//! - Classification compares the original static native function identity,
//!   never a property name or mutable global slot.
//! - A declaration's argument count is exact for its leaf. A reduction may
//!   admit other counts ([`JitBuiltinReduction::admits`]); every other call
//!   shape retains the canonical ordinary-call path.
//! - This table is the only builtin list the optimizing tier reduces by: a
//!   reduction is named here, beside the identity it is proved by, never by
//!   a stub id or property name in the compiler.
//! - A declaration with [`JitLeafBuiltin::this_operand`] reads the call's
//!   `this` as its first operand word. Baseline code lowers it only at an
//!   explicit-receiver call (`CallWithThis`); plain calls and shaped method
//!   sites pass no receiver word there. The optimizing tier also lowers a
//!   method site, on the receiver it read the method from. Its entry proves
//!   the receiver's own type and misses on anything else.
//! - Every declared leaf id resolves through the shared runtime-stub inventory
//!   ([`crate::runtime_stubs::leaf_entry_shape`]): pure reads, or in-place
//!   writes that carry their own barrier and miss instead of allocating.
//!
//! # See also
//! - [`crate::runtime_stubs`] for machine-callable leaf implementations.
//! - [`crate::feedback`] for ordinary-call target feedback.

use crate::method_ops::Builtin;
use crate::native_function::NativeFastFn;
use otter_bytecode::method_id::MathMethod;

/// The graph operation a guarded call of one builtin reduces to once its
/// identity check passed. [`Self::Leaf`] rows run their declared leaf.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JitBuiltinReduction {
    /// No graph form: the site calls the declared leaf.
    Leaf,
    /// A leaf whose final argument can be omitted and is then `undefined`.
    OptionalArgumentLeaf,
    /// Numeric Math reduction. `imul` multiplies truncated int32 operands; `min` / `max` of any
    /// non-zero count fold pairwise.
    Math(MathMethod),
    /// §7.2.11 SameValue of the two arguments (`Object.is`).
    SameValue,
    /// A `Number.is*` predicate: no coercion, a non-Number answers `false`.
    NumberTest(JitNumberTest),
    /// `Array.isArray`: array bodies and branded prototypes qualify. A Proxy leaves.
    IsArray,
    /// A Latin-1 character from one numeric UTF-16 code unit.
    StringFromCharCode,
    /// A single exact Latin-1 code point without modulo conversion.
    StringFromCodePoint,
    /// `String.prototype.charCodeAt` of a flat string at an index inside it.
    StringCharCodeAt,
    /// `String.prototype.codePointAt` at a unit that is no lead surrogate.
    StringCodePointAt,
    /// The optimizing tier calls the row's allocating entry (an
    /// `AllocValue3` probe) on `this` and the arguments, absent ones
    /// `undefined`, at a safepoint; a miss resumes the call. No tier calls it
    /// frame-free as a leaf.
    AllocatingEntry {
        /// Whether absent trailing JavaScript arguments are `undefined`
        /// operands of this entry; false requires the declared exact count.
        optional_arguments: bool,
    },
}

impl JitBuiltinReduction {
    /// Whether a call passing `argument_count` arguments reduces, for a row
    /// whose leaf takes `declared`.
    #[must_use]
    pub const fn admits(self, declared: u8, argument_count: usize) -> bool {
        match self {
            Self::Math(MathMethod::Min | MathMethod::Max) => argument_count >= 1,
            Self::OptionalArgumentLeaf => {
                argument_count >= 1 && argument_count <= declared as usize
            }
            Self::StringFromCharCode => argument_count >= 1 && argument_count <= 4,
            Self::AllocatingEntry { optional_arguments } => {
                argument_count == declared as usize
                    || optional_arguments && argument_count < declared as usize
            }
            _ => argument_count == declared as usize,
        }
    }
}

/// The `Number` predicate a [`JitBuiltinReduction::NumberTest`] computes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum JitNumberTest {
    /// `Number.isNaN`.
    NaN,
    /// `Number.isFinite`.
    Finite,
    /// `Number.isInteger`.
    Integer,
    /// `Number.isSafeInteger`.
    SafeInteger,
}

/// One bootstrap native a generated call site may reach through a declared
/// leaf entry instead of a materialized frame.
///
/// The declared entry id is this row's identity everywhere downstream:
/// feedback, relocations, and diagnostics all carry it. The guarded callable
/// identity remains private to this registry.
pub struct JitLeafBuiltin {
    /// Original bootstrap function a callable must still run.
    identity: NativeFastFn,
    /// Resolved receiver operation, including in-place cases of a declaration
    /// whose generated entry may allocate. Never call that entry in a window.
    pub(crate) register_method: Option<Builtin>,
    /// Generated only for numeric methods. The descriptor remains the ABI owner.
    math_entry: Option<crate::runtime_stubs::LeafNoAllocStub2Fn>,
    /// Declared entry the guarded site calls once its guards pass.
    pub leaf_stub_id: crate::native_abi::RuntimeStubId,
    /// Exact JavaScript argument count the entry implements.
    pub argument_count: u8,
    /// Whether the entry reads the call's `this` as its first operand word,
    /// ahead of the arguments. The entry itself proves that receiver.
    pub this_operand: bool,
    /// The graph operation the optimizing tier lowers a guarded call to.
    pub reduction: JitBuiltinReduction,
}

impl JitLeafBuiltin {
    /// Operand words the entry reads at a site that passes `this` when
    /// [`Self::this_operand`] asks for it.
    #[must_use]
    pub fn operand_words(&self) -> usize {
        usize::from(self.this_operand) + usize::from(self.argument_count)
    }

    /// Whether the leaf accepts this actual count, with absent trailing words
    /// supplied as `undefined` only when the declaration authorizes them.
    #[must_use]
    pub const fn leaf_admits(&self, count: usize) -> bool {
        count == self.argument_count as usize
            || matches!(self.reduction, JitBuiltinReduction::OptionalArgumentLeaf)
                && self.reduction.admits(self.argument_count, count)
    }

    /// This row with `reduction` as its graph operation.
    const fn reducing(self, reduction: JitBuiltinReduction) -> Self {
        Self { reduction, ..self }
    }
}

/// Derive the callable identity from the same operation the interpreter
/// invokes. The descriptor remains the only machine-entry contract.
const fn register_method(
    target: Builtin,
    leaf_stub_id: crate::native_abi::RuntimeStubId,
) -> JitLeafBuiltin {
    let argument_count = match target {
        Builtin::Collection(op) => op.argument_count(),
        Builtin::Array(crate::array_prototype::ArrayMethodTag::Push) => 1,
        _ => panic!("undeclared register method arity"),
    };
    JitLeafBuiltin {
        identity: target.native_fn(),
        register_method: Some(target),
        argument_count,
        leaf_stub_id,
        this_operand: true,
        reduction: JitBuiltinReduction::Leaf,
        math_entry: None,
    }
}

/// One declaration whose entry reads only its arguments.
const fn argument_leaf(
    identity: NativeFastFn,
    leaf_stub_id: crate::native_abi::RuntimeStubId,
    argument_count: u8,
) -> JitLeafBuiltin {
    JitLeafBuiltin {
        identity,
        register_method: None,
        math_entry: None,
        leaf_stub_id,
        argument_count,
        this_operand: false,
        reduction: JitBuiltinReduction::Leaf,
    }
}

/// One declaration whose entry reads `this` and one argument.
const fn receiver_leaf(
    identity: NativeFastFn,
    leaf_stub_id: crate::native_abi::RuntimeStubId,
) -> JitLeafBuiltin {
    JitLeafBuiltin {
        identity,
        register_method: None,
        math_entry: None,
        leaf_stub_id,
        argument_count: 1,
        this_operand: true,
        reduction: JitBuiltinReduction::Leaf,
    }
}

/// One declaration whose in-place entry reads `this` and two arguments.
const fn receiver_leaf2(
    identity: NativeFastFn,
    leaf_stub_id: crate::native_abi::RuntimeStubId,
) -> JitLeafBuiltin {
    JitLeafBuiltin {
        identity,
        register_method: None,
        math_entry: None,
        leaf_stub_id,
        argument_count: 2,
        this_operand: true,
        reduction: JitBuiltinReduction::Leaf,
    }
}

// Bind the boxed entry and Graph reduction to one method. The fixed leaf
// ABI carries only two value words, so its entry closes over the method
// at compile time and never needs to decode a callable or perform lookup.
macro_rules! math_leaf {
    ($method:ident, $native:ident, $descriptor:ident) => {{
        const METHOD: MathMethod = MathMethod::$method;
        const _: () = assert!(METHOD.scalar_arity() > 0 && METHOD.scalar_arity() <= 2);
        extern "C" fn entry(
            heap: *const otter_gc::GcHeap,
            left: u64,
            right: u64,
        ) -> crate::native_abi::NativeResultPair {
            crate::runtime_stubs::boxed_math(heap, METHOD, left, right)
        }
        JitLeafBuiltin {
            identity: crate::math::$native,
            leaf_stub_id: crate::native_abi::$descriptor.id,
            register_method: None,
            math_entry: Some(entry),
            argument_count: METHOD.scalar_arity() as u8,
            this_operand: false,
            reduction: JitBuiltinReduction::Math(METHOD),
        }
    }};
}

/// Bootstrap natives supported by guarded leaf-call codegen.
///
/// One row per builtin. Adding a builtin extends this table and the shared
/// runtime-stub inventory; neither feedback nor generated-call code names it.
const JIT_LEAF_BUILTINS: &[JitLeafBuiltin] = {
    use crate::native_abi as abi;
    use crate::string::prototype as string;
    &[
        register_method(
            Builtin::Array(crate::array_prototype::ArrayMethodTag::Push),
            abi::STUB_ARRAY_PUSH_ALLOC.id,
        )
        .reducing(JitBuiltinReduction::AllocatingEntry {
            optional_arguments: false,
        }),
        math_leaf!(Abs, native_abs, STUB_MATH_ABS_LEAF),
        math_leaf!(Floor, native_floor, STUB_MATH_FLOOR_LEAF),
        math_leaf!(Sqrt, native_sqrt, STUB_MATH_SQRT_LEAF),
        math_leaf!(Max, native_max, STUB_MATH_MAX_LEAF),
        math_leaf!(Min, native_min, STUB_MATH_MIN_LEAF),
        math_leaf!(Sin, native_sin, STUB_MATH_SIN_LEAF),
        math_leaf!(Cos, native_cos, STUB_MATH_COS_LEAF),
        math_leaf!(Tan, native_tan, STUB_MATH_TAN_LEAF),
        math_leaf!(Atan, native_atan, STUB_MATH_ATAN_LEAF),
        math_leaf!(Exp, native_exp, STUB_MATH_EXP_LEAF),
        math_leaf!(Log, native_log, STUB_MATH_LOG_LEAF),
        math_leaf!(Ceil, native_ceil, STUB_MATH_CEIL_LEAF),
        math_leaf!(Round, native_round, STUB_MATH_ROUND_LEAF),
        math_leaf!(Trunc, native_trunc, STUB_MATH_TRUNC_LEAF),
        math_leaf!(Atan2, native_atan2, STUB_MATH_ATAN2_LEAF),
        math_leaf!(Imul, native_imul, STUB_MATH_IMUL_LEAF),
        math_leaf!(Pow, native_pow, STUB_MATH_POW_LEAF),
        math_leaf!(Cbrt, native_cbrt, STUB_MATH_CBRT_LEAF),
        math_leaf!(Acos, native_acos, STUB_MATH_ACOS_LEAF),
        math_leaf!(Acosh, native_acosh, STUB_MATH_ACOSH_LEAF),
        math_leaf!(Asin, native_asin, STUB_MATH_ASIN_LEAF),
        math_leaf!(Asinh, native_asinh, STUB_MATH_ASINH_LEAF),
        math_leaf!(Atanh, native_atanh, STUB_MATH_ATANH_LEAF),
        math_leaf!(Clz32, native_clz32, STUB_MATH_CLZ32_LEAF),
        math_leaf!(Cosh, native_cosh, STUB_MATH_COSH_LEAF),
        math_leaf!(Expm1, native_expm1, STUB_MATH_EXPM1_LEAF),
        math_leaf!(F16round, native_f16round, STUB_MATH_F16ROUND_LEAF),
        math_leaf!(Fround, native_fround, STUB_MATH_FROUND_LEAF),
        math_leaf!(Hypot, native_hypot, STUB_MATH_HYPOT_LEAF),
        math_leaf!(Log10, native_log10, STUB_MATH_LOG10_LEAF),
        math_leaf!(Log1p, native_log1p, STUB_MATH_LOG1P_LEAF),
        math_leaf!(Log2, native_log2, STUB_MATH_LOG2_LEAF),
        math_leaf!(Sign, native_sign, STUB_MATH_SIGN_LEAF),
        math_leaf!(Sinh, native_sinh, STUB_MATH_SINH_LEAF),
        math_leaf!(Tanh, native_tanh, STUB_MATH_TANH_LEAF),
        argument_leaf(
            crate::intrinsics::number::number_parse_int_native,
            abi::STUB_PARSE_INT_LEAF.id,
            2,
        )
        .reducing(JitBuiltinReduction::OptionalArgumentLeaf),
        argument_leaf(
            crate::intrinsics::number::number_is_nan_native,
            abi::STUB_NUMBER_IS_NAN_LEAF.id,
            1,
        )
        .reducing(JitBuiltinReduction::NumberTest(JitNumberTest::NaN)),
        argument_leaf(
            crate::intrinsics::number::number_is_finite_native,
            abi::STUB_NUMBER_IS_FINITE_LEAF.id,
            1,
        )
        .reducing(JitBuiltinReduction::NumberTest(JitNumberTest::Finite)),
        argument_leaf(
            crate::intrinsics::number::number_is_integer_native,
            abi::STUB_NUMBER_IS_INTEGER_LEAF.id,
            1,
        )
        .reducing(JitBuiltinReduction::NumberTest(JitNumberTest::Integer)),
        argument_leaf(
            crate::intrinsics::number::number_is_safe_integer_native,
            abi::STUB_NUMBER_IS_SAFE_INTEGER_LEAF.id,
            1,
        )
        .reducing(JitBuiltinReduction::NumberTest(JitNumberTest::SafeInteger)),
        argument_leaf(
            crate::intrinsics::number::number_ctor_call,
            abi::STUB_NUMBER_CALL_LEAF.id,
            1,
        ),
        argument_leaf(
            crate::array_statics::native_is_array,
            abi::STUB_ARRAY_IS_ARRAY_LEAF.id,
            1,
        )
        .reducing(JitBuiltinReduction::IsArray),
        argument_leaf(
            crate::object_statics::native_is,
            abi::STUB_OBJECT_IS_LEAF.id,
            2,
        )
        .reducing(JitBuiltinReduction::SameValue),
        argument_leaf(
            crate::object_statics::native_get_prototype_of,
            abi::STUB_OBJECT_GET_PROTOTYPE_OF_LEAF.id,
            1,
        ),
        receiver_leaf(
            string::bridge_char_code_at,
            abi::STUB_STRING_CHAR_CODE_AT_LEAF.id,
        )
        .reducing(JitBuiltinReduction::StringCharCodeAt),
        receiver_leaf(string::bridge_char_at, abi::STUB_STRING_CHAR_AT_LEAF.id),
        argument_leaf(
            crate::string::from_codes::string_from_char_code,
            abi::STUB_STRING_FROM_CHAR_CODE_LEAF.id,
            1,
        )
        .reducing(JitBuiltinReduction::StringFromCharCode),
        argument_leaf(
            crate::string::from_codes::string_from_code_point,
            abi::STUB_STRING_FROM_CODE_POINT_LEAF.id,
            1,
        )
        .reducing(JitBuiltinReduction::StringFromCodePoint),
        receiver_leaf(
            string::bridge_code_point_at,
            abi::STUB_STRING_CODE_POINT_AT_LEAF.id,
        )
        .reducing(JitBuiltinReduction::StringCodePointAt),
        receiver_leaf2(string::bridge_slice, abi::STUB_STRING_SLICE_ALLOC.id).reducing(
            JitBuiltinReduction::AllocatingEntry {
                optional_arguments: true,
            },
        ),
        receiver_leaf2(
            string::bridge_substring,
            abi::STUB_STRING_SUBSTRING_ALLOC.id,
        )
        .reducing(JitBuiltinReduction::AllocatingEntry {
            optional_arguments: true,
        }),
        receiver_leaf(string::bridge_index_of, abi::STUB_STRING_INDEX_OF_LEAF.id),
        receiver_leaf(string::bridge_includes, abi::STUB_STRING_INCLUDES_LEAF.id),
        receiver_leaf(
            string::bridge_starts_with,
            abi::STUB_STRING_STARTS_WITH_LEAF.id,
        ),
        receiver_leaf(string::bridge_ends_with, abi::STUB_STRING_ENDS_WITH_LEAF.id),
        receiver_leaf(
            crate::array_prototype::native_index_of,
            abi::STUB_ARRAY_INDEX_OF_LEAF.id,
        ),
        receiver_leaf(
            crate::array_prototype::native_includes,
            abi::STUB_ARRAY_INCLUDES_LEAF.id,
        ),
        receiver_leaf(
            crate::object_statics::native_prototype_has_own_property,
            abi::STUB_OBJECT_HAS_OWN_PROPERTY_LEAF.id,
        ),
        register_method(
            Builtin::Collection(crate::method_ops::CollectionFastOp::MapGet),
            abi::STUB_COLLECTION_MAP_GET_LEAF.id,
        ),
        // Overwrite or append while the current table has room.
        register_method(
            Builtin::Collection(crate::method_ops::CollectionFastOp::MapSet),
            abi::STUB_COLLECTION_MAP_SET_MUTATING.id,
        ),
        register_method(
            Builtin::Collection(crate::method_ops::CollectionFastOp::MapHas),
            abi::STUB_COLLECTION_MAP_HAS_LEAF.id,
        ),
        register_method(
            Builtin::Collection(crate::method_ops::CollectionFastOp::SetHas),
            abi::STUB_COLLECTION_SET_HAS_LEAF.id,
        ),
    ]
};

/// Classify once while the immutable static header is being built.
pub(crate) fn classify_static(entry: NativeFastFn) -> u8 {
    // Construction below proves every declared id fits the header byte.
    JIT_LEAF_BUILTINS
        .iter()
        .find(|row| std::ptr::fn_addr_eq(row.identity, entry))
        .map_or(0, |row| row.leaf_stub_id as u8)
}

/// Read the declaration directly from the callee, independent of the
/// receiver's current properties or the size of the registry.
pub(crate) fn jit_static_call_target(
    native: crate::NativeFunction,
    heap: &impl crate::heap_read::HeapRead,
) -> Option<&'static JitLeafBuiltin> {
    let row = jit_leaf_builtin(u32::from(native.leaf_id(heap)))?;
    debug_assert!(native.is_static_fn(heap, row.identity));
    debug_assert_eq!(
        native.native_ref(heap),
        jit_static_call_ref_in(row.leaf_stub_id, heap),
        "static-native classifier and JIT identity field must agree"
    );
    Some(row)
}

// Index the one declaration table by descriptor id once at compile time.
// Unknown ids remain holes. Two rows must never claim the same guard.
const SLOT_COUNT: usize = crate::native_abi::RUNTIME_STUB_DESCRIPTORS.len() + 1;
static BY_STUB: [Option<&JitLeafBuiltin>; SLOT_COUNT] = {
    let mut slots = [None; SLOT_COUNT];
    let mut i = 0;
    while i < JIT_LEAF_BUILTINS.len() {
        let row = &JIT_LEAF_BUILTINS[i];
        let id = row.leaf_stub_id as usize;
        assert!(id > 0 && id <= u8::MAX as usize && slots[id].is_none());
        slots[id] = Some(row);
        i += 1;
    }
    slots
};

/// Declaration behind a leaf entry id, or `None` for an unregistered id.
#[must_use]
pub const fn jit_leaf_builtin(
    stub_id: crate::native_abi::RuntimeStubId,
) -> Option<&'static JitLeafBuiltin> {
    if (stub_id as usize) < SLOT_COUNT {
        BY_STUB[stub_id as usize]
    } else {
        None
    }
}

pub(crate) const fn math_leaf_stub(
    id: crate::native_abi::RuntimeStubId,
) -> Option<crate::runtime_stubs::LeafNoAllocStub2> {
    let Some(row) = jit_leaf_builtin(id) else {
        return None;
    };
    let Some(entry) = row.math_entry else {
        return None;
    };
    Some(crate::runtime_stubs::LeafNoAllocStub2 {
        descriptor: crate::native_abi::RUNTIME_STUB_DESCRIPTORS[id as usize - 1],
        entry,
    })
}

/// External-reference index of the exact bootstrap function guarded before a
/// declared leaf runs.
///
/// Returns `None` when the id has no declaration or this isolate never
/// installed the builtin. In either case the site stays generic.
#[must_use]
pub fn jit_static_call_ref(
    stub_id: crate::native_abi::RuntimeStubId,
    heap: &otter_gc::GcHeap,
) -> Option<u32> {
    jit_static_call_ref_in(stub_id, heap)
}

/// [`jit_static_call_ref`] over any heap reader.
pub(crate) fn jit_static_call_ref_in(
    stub_id: crate::native_abi::RuntimeStubId,
    heap: &impl crate::heap_read::HeapRead,
) -> Option<u32> {
    let row = jit_leaf_builtin(stub_id)?;
    heap.external_ref(row.identity as *const () as usize)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_scalar_method_has_one_numeric_probe_with_the_same_typed_operation() {
        use crate::{Value, native_abi::NativeResultPair, runtime_stubs::MATH_F64_LEAF};
        let mut seen = std::collections::HashSet::new();
        for row in JIT_LEAF_BUILTINS {
            let JitBuiltinReduction::Math(method) = row.reduction else {
                continue;
            };
            assert!(seen.insert(method));
            assert_ne!(method, MathMethod::Random);
            assert_eq!(classify_static(row.identity) as u32, row.leaf_stub_id);
            let leaf = math_leaf_stub(row.leaf_stub_id).unwrap();
            let probe = |x: Value, y: Value| {
                leaf.invoke_raw(std::ptr::null(), x.to_abi_bits(), y.to_abi_bits())
            };
            let number = Value::number_i32(2);
            assert_eq!(probe(Value::undefined(), number), NativeResultPair::miss());
            if method.scalar_arity() == 2 {
                assert_eq!(probe(number, Value::null()), NativeResultPair::miss());
            }
            for x in [-0.0, -0.5, 0.25, 2.0, f64::NAN, f64::INFINITY] {
                let actual = probe(Value::number_f64(x), number);
                let expected = Value::number_f64(MATH_F64_LEAF.invoke(method, x, 2.0));
                assert_eq!(
                    actual,
                    NativeResultPair::success(expected),
                    "{method:?}({x:?})"
                );
            }
        }
        for method in (0..).map_while(MathMethod::from_u32) {
            assert_eq!(
                seen.contains(&method),
                method != MathMethod::Random,
                "{method:?}"
            );
        }
    }

    #[test]
    fn invalid_stub_id_has_no_static_call_ref() {
        let heap = otter_gc::GcHeap::new().expect("gc heap");
        assert_eq!(jit_static_call_ref(u32::MAX, &heap), None);
    }

    #[test]
    fn every_declaration_resolves_a_leaf_that_fits_its_operand_words() {
        let interpreter = crate::Interpreter::new().expect("fixture interpreter bootstrap");
        for row in JIT_LEAF_BUILTINS {
            if matches!(row.reduction, JitBuiltinReduction::AllocatingEntry { .. }) {
                // The graph's allocating probe calls it on three words.
                let stub = crate::runtime_stubs::alloc_value_stub_by_id(row.leaf_stub_id);
                assert!(
                    stub.is_some_and(|stub| stub.entry_addr().is_some()
                        && stub.descriptor.signature
                            == crate::native_abi::RuntimeStubSignature::AllocValue3)
                        && row.this_operand
                        && row.operand_words() <= 3,
                    "{} must name an allocating probe taking its operands",
                    crate::native_abi::runtime_stub_name(row.leaf_stub_id)
                );
                assert!(jit_static_call_ref(row.leaf_stub_id, &interpreter.gc_heap).is_some());
                continue;
            }
            let shape = crate::runtime_stubs::leaf_entry_shape(row.leaf_stub_id);
            assert!(
                shape.is_some_and(|shape| row.operand_words() <= usize::from(shape.words)),
                "{} must name a valid non-allocating leaf wide enough for its operands",
                crate::native_abi::runtime_stub_name(row.leaf_stub_id)
            );
            // Only explicit-receiver sites may use an entry that writes.
            assert!(!shape.is_some_and(|shape| shape.mutates) || row.this_operand);
            assert!(
                jit_static_call_ref(row.leaf_stub_id, &interpreter.gc_heap).is_some(),
                "{} must be installed in a fresh isolate",
                crate::native_abi::runtime_stub_name(row.leaf_stub_id)
            );
        }
        assert!(JIT_LEAF_BUILTINS.iter().any(|row| row.this_operand));
    }
}
