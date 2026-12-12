//! Identity and leaf-entry declarations for guarded static-native JIT calls.
//!
//! Ordinary-call feedback records one runtime-stub id after resolving an exact
//! bootstrap native. This module is the single neutral registry joining that
//! JavaScript-callable identity to its leaf ABI entry and exact supported
//! argument count; generated code does not maintain a second builtin taxonomy.
//!
//! # Contents
//! - [`JitLeafBuiltin`] — one guarded bootstrap-native declaration.
//! - [`JitBuiltinReduction`] — the graph operation a guarded call of a row
//!   lowers to ahead of its leaf, and [`JitNumberTest`] for `Number.is*`.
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
    /// `Array.isArray`: an Array body answers `true`, a Proxy leaves.
    IsArray,
    /// A Latin-1 character from one numeric UTF-16 code unit.
    StringFromCharCode,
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

/// One declaration whose entry reads only its arguments.
const fn argument_leaf(
    identity: NativeFastFn,
    leaf_stub_id: crate::native_abi::RuntimeStubId,
    argument_count: u8,
) -> JitLeafBuiltin {
    JitLeafBuiltin {
        identity,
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
        leaf_stub_id,
        argument_count: 2,
        this_operand: true,
        reduction: JitBuiltinReduction::Leaf,
    }
}

/// Bootstrap natives supported by guarded leaf-call codegen.
///
/// One row per builtin. Adding a builtin extends this table and the shared
/// runtime-stub inventory; neither feedback nor generated-call code names it.
const JIT_LEAF_BUILTINS: &[JitLeafBuiltin] = {
    use crate::native_abi as abi;
    use crate::string::prototype as string;
    &[
        receiver_leaf(
            crate::array_prototype::native_push,
            abi::STUB_ARRAY_PUSH_ALLOC.id,
        )
        .reducing(JitBuiltinReduction::AllocatingEntry {
            optional_arguments: false,
        }),
        argument_leaf(crate::math::native_abs, abi::STUB_MATH_ABS_LEAF.id, 1)
            .reducing(JitBuiltinReduction::Math(MathMethod::Abs)),
        argument_leaf(crate::math::native_floor, abi::STUB_MATH_FLOOR_LEAF.id, 1)
            .reducing(JitBuiltinReduction::Math(MathMethod::Floor)),
        argument_leaf(crate::math::native_sqrt, abi::STUB_MATH_SQRT_LEAF.id, 1)
            .reducing(JitBuiltinReduction::Math(MathMethod::Sqrt)),
        argument_leaf(crate::math::native_max, abi::STUB_MATH_MAX_LEAF.id, 2)
            .reducing(JitBuiltinReduction::Math(MathMethod::Max)),
        argument_leaf(crate::math::native_min, abi::STUB_MATH_MIN_LEAF.id, 2)
            .reducing(JitBuiltinReduction::Math(MathMethod::Min)),
        argument_leaf(crate::math::native_sin, abi::STUB_MATH_SIN_LEAF.id, 1)
            .reducing(JitBuiltinReduction::Math(MathMethod::Sin)),
        argument_leaf(crate::math::native_cos, abi::STUB_MATH_COS_LEAF.id, 1)
            .reducing(JitBuiltinReduction::Math(MathMethod::Cos)),
        argument_leaf(crate::math::native_tan, abi::STUB_MATH_TAN_LEAF.id, 1)
            .reducing(JitBuiltinReduction::Math(MathMethod::Tan)),
        argument_leaf(crate::math::native_atan, abi::STUB_MATH_ATAN_LEAF.id, 1)
            .reducing(JitBuiltinReduction::Math(MathMethod::Atan)),
        argument_leaf(crate::math::native_exp, abi::STUB_MATH_EXP_LEAF.id, 1)
            .reducing(JitBuiltinReduction::Math(MathMethod::Exp)),
        argument_leaf(crate::math::native_log, abi::STUB_MATH_LOG_LEAF.id, 1)
            .reducing(JitBuiltinReduction::Math(MathMethod::Log)),
        argument_leaf(crate::math::native_ceil, abi::STUB_MATH_CEIL_LEAF.id, 1)
            .reducing(JitBuiltinReduction::Math(MathMethod::Ceil)),
        argument_leaf(crate::math::native_round, abi::STUB_MATH_ROUND_LEAF.id, 1)
            .reducing(JitBuiltinReduction::Math(MathMethod::Round)),
        argument_leaf(crate::math::native_trunc, abi::STUB_MATH_TRUNC_LEAF.id, 1)
            .reducing(JitBuiltinReduction::Math(MathMethod::Trunc)),
        argument_leaf(crate::math::native_atan2, abi::STUB_MATH_ATAN2_LEAF.id, 2)
            .reducing(JitBuiltinReduction::Math(MathMethod::Atan2)),
        argument_leaf(crate::math::native_imul, abi::STUB_MATH_IMUL_LEAF.id, 2)
            .reducing(JitBuiltinReduction::Math(MathMethod::Imul)),
        argument_leaf(crate::math::native_pow, abi::STUB_MATH_POW_LEAF.id, 2)
            .reducing(JitBuiltinReduction::Math(MathMethod::Pow)),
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
            crate::string::statics::string_from_char_code,
            abi::STUB_STRING_FROM_CHAR_CODE_LEAF.id,
            1,
        )
        .reducing(JitBuiltinReduction::StringFromCharCode),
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
        receiver_leaf(
            crate::bootstrap_collections::map_proto_get,
            abi::STUB_COLLECTION_MAP_GET_LEAF.id,
        ),
        // Overwrite or append while the current table has room.
        receiver_leaf2(
            crate::bootstrap_collections::map_proto_set,
            abi::STUB_COLLECTION_MAP_SET_MUTATING.id,
        ),
        receiver_leaf(
            crate::bootstrap_collections::map_proto_has,
            abi::STUB_COLLECTION_MAP_HAS_LEAF.id,
        ),
        receiver_leaf(
            crate::bootstrap_collections::set_proto_has,
            abi::STUB_COLLECTION_SET_HAS_LEAF.id,
        ),
    ]
};

/// Classify a callee against the guarded leaf-callable builtin table.
///
/// Reads the callable's static entry once and compares function addresses;
/// this runs on every unsaturated generic call's feedback path.
pub(crate) fn jit_static_call_target(
    native: crate::NativeFunction,
    heap: &impl crate::heap_read::HeapRead,
) -> Option<&'static JitLeafBuiltin> {
    let entry = native.static_fn(heap)?;
    let row = JIT_LEAF_BUILTINS
        .iter()
        .find(|row| std::ptr::fn_addr_eq(row.identity, entry))?;
    debug_assert_eq!(
        native.native_ref(heap),
        jit_static_call_ref_in(row.leaf_stub_id, heap),
        "static-native classifier and JIT identity field must agree"
    );
    Some(row)
}

/// Declaration behind a leaf entry id, or `None` when the id is not a guarded
/// callable builtin.
#[must_use]
pub fn jit_leaf_builtin(
    stub_id: crate::native_abi::RuntimeStubId,
) -> Option<&'static JitLeafBuiltin> {
    JIT_LEAF_BUILTINS
        .iter()
        .find(|row| row.leaf_stub_id == stub_id)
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
