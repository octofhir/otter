//! Arithmetic and relational opcode helpers.
//!
//! Dispatch shares decoded numbers between pure folds and feedback.
//! The coercion and BigInt kernels consume values independently of register layout.
//!
//! # Contents
//! - [`NumericRuntimeOp`] — fully decoded numeric slow-path requests shared by
//!   native tiers.
//! - [fold_numeric_conversion] resolves simple primitive inputs without a frame.
//! - [binary] owns ordered binary coercion, concatenation and numeric completion.
//! - [UnaryNumeric] shares Number and BigInt semantics across execution tiers.
//! - `+` string-or-numeric dispatch.
//! - [probe_loose_equal] separates pure comparisons from observable object coercion.
//! - Shared binary-operator completion for interpreter and compiled sites.
//!
//! # Invariants
//! - Each value kernel owns its conversion order and roots both operands
//!   across calls to user code.
//! - Raw opcode integers are decoded into [`NumericRuntimeOp`] at the native
//!   ABI boundary; semantic kernels never inspect an untyped opcode.
//! - String pairs pass directly to the rope allocator, which roots its inputs.
//!   Mixed operands stay in a handle scope while converting each side.
//! - Mixed Number/BigInt arithmetic is rejected with `TypeMismatch`.
//! - A `+` instruction's allocation site places every string its
//!   concatenation creates; a numeric sum never registers the site.
//! - BigInt operators read their operand bodies in place and allocate only
//!   their result ([`bigint::ops`]).
//!
//! # See also
//! - [`crate::number`]
//! - [`crate::bigint`]

#![cfg_attr(not(test), forbid(unsafe_code))]
mod binary;
use crate::native_abi::CommittedValueError;
use otter_bytecode::Op;

use crate::{
    BinaryOperator, Interpreter, NumberValue, Value, VmError, abstract_ops,
    activation_stack::ActivationStack, bigint, number, oom_to_vm,
};

/// Only a mixed object and non-nullish primitive pair can invoke user
/// conversion. Neither operand survives a safepoint before completion.
pub(crate) struct LooseCoercion {
    pub(crate) object: Value,
    pub(crate) primitive: Value,
}

/// §7.2.13. A nullish operand never requests ToPrimitive, including when
/// the other side is an object with the Annex B HTMLDDA internal slot.
#[inline]
pub(crate) fn probe_loose_equal(
    x: Value,
    y: Value,
    heap: &otter_gc::GcHeap,
) -> Result<bool, LooseCoercion> {
    if x.is_nullish() {
        return Ok(y.is_nullish() || y.is_html_dda(heap));
    }
    if y.is_nullish() {
        return Ok(x.is_html_dda(heap));
    }
    match (x.is_primitive(), y.is_primitive()) {
        (true, true) => Ok(abstract_ops::is_loosely_equal(&x, &y, heap)),
        (false, false) => Ok(abstract_ops::same_value(&x, &y, heap)),
        (true, false) => Err(LooseCoercion {
            object: y,
            primitive: x,
        }),
        (false, true) => Err(LooseCoercion {
            object: x,
            primitive: y,
        }),
    }
}

/// Compiled arithmetic operands. The operator is the same one used by the
/// interpreter's register loop and coercion fallback. Only binary operations
/// can request a second register.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NumericRuntimeOp {
    /// Binary arithmetic, bitwise or relational operation.
    Binary {
        /// Decoded semantic operator.
        operator: BinaryOperator,
        /// Right-operand register.
        rhs: u16,
    },
    /// Unary arithmetic, including an update's signed step.
    Unary(UnaryNumeric),
}

impl NumericRuntimeOp {
    /// Decode the numeric stub's words once. Addition has a dedicated
    /// native entry and immediate forms have no register right operand.
    pub fn decode_abi(opcode: u64, rhs_or_delta: u64) -> Result<Self, VmError> {
        let op = u8::try_from(opcode)
            .ok()
            .and_then(otter_bytecode::encoding::op_from_byte)
            .ok_or(VmError::InvalidOperand)?;
        Ok(match op {
            Op::Neg => Self::Unary(UnaryNumeric::Neg),
            Op::BitwiseNot => Self::Unary(UnaryNumeric::BitwiseNot),
            Op::Increment => Self::Unary(UnaryNumeric::Increment(rhs_or_delta as u32 as i32)),
            Op::Add => return Err(VmError::InvalidOperand),
            _ if otter_bytecode::scalar_semantics::register_variant(op).is_some() => {
                return Err(VmError::InvalidOperand);
            }
            _ => Self::Binary {
                operator: BinaryOperator::from_opcode(op).ok_or(VmError::InvalidOperand)?,
                rhs: u16::try_from(rhs_or_delta).map_err(|_| VmError::InvalidOperand)?,
            },
        })
    }
}

/// Resolve non-throwing conversions without publishing a PC. ToNumeric
/// keeps existing Number encodings and BigInts. ToNumber canonicalizes
/// integral doubles. Objects and throwing inputs need the ordinary driver.
#[inline(always)]
pub(crate) fn fold_numeric_conversion(
    op: Op,
    input: Value,
    heap: &otter_gc::GcHeap,
) -> Option<Value> {
    debug_assert!(matches!(op, Op::ToNumber | Op::ToNumeric));
    if op == Op::ToNumeric {
        if input.is_number() || input.is_big_int() {
            return Some(input);
        }
    } else if let Some(number) = input.as_number() {
        return Some(Value::number(number));
    }
    number::parse::convert_non_number(input, heap).map(Value::number)
}

/// Two Numbers are already their own `ToNumeric` result. Keep the
/// result decoded until feedback and the register write are complete.
#[inline(always)]
pub(crate) fn fold_numbers(op: BinaryOperator, a: NumberValue, b: NumberValue) -> NumberValue {
    match op {
        BinaryOperator::Add => number::add(a, b),
        BinaryOperator::Sub => number::sub(a, b),
        BinaryOperator::Mul => number::mul(a, b),
        BinaryOperator::Div => number::div(a, b),
        BinaryOperator::Rem => number::rem(a, b),
        BinaryOperator::Pow => number::pow(a, b),
        BinaryOperator::BitwiseAnd => number::bitwise_and(a, b),
        BinaryOperator::BitwiseOr => number::bitwise_or(a, b),
        BinaryOperator::BitwiseXor => number::bitwise_xor(a, b),
        BinaryOperator::Shl => number::shl(a, b),
        BinaryOperator::Shr => number::shr_arith(a, b),
        BinaryOperator::Ushr => number::shr_logical(a, b),
        _ => unreachable!("expected a numeric operator"),
    }
}

/// Number × Number answer of the relational operator `op`.
/// IEEE-754 comparison already yields the spec
/// answer for every operator, including the `false` an unordered NaN operand
/// produces and the equality of `+0` and `-0`.
#[inline(always)]
pub(crate) fn compare_numbers(op: BinaryOperator, lhs: NumberValue, rhs: NumberValue) -> bool {
    #[inline(always)]
    fn compare<T: PartialOrd>(op: BinaryOperator, a: T, b: T) -> bool {
        match op {
            BinaryOperator::LessThan => a < b,
            BinaryOperator::GreaterThan => a > b,
            BinaryOperator::LessEq => a <= b,
            BinaryOperator::GreaterEq => a >= b,
            _ => unreachable!("expected a relational operator"),
        }
    }

    match (lhs, rhs) {
        (NumberValue::Smi(a), NumberValue::Smi(b)) => compare(op, a, b),
        (a, b) => compare(op, a.as_f64(), b.as_f64()),
    }
}

/// A unary numeric operation after decoding the optional update delta.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryNumeric {
    /// Unary minus.
    Neg,
    /// Bitwise complement.
    BitwiseNot,
    /// Signed numeric update.
    Increment(i32),
}

impl UnaryNumeric {
    /// Negation records its input twice. Updates also record the step.
    #[inline]
    pub(crate) fn feedback_step(self) -> Option<i32> {
        match self {
            Self::Increment(delta) => Some(delta),
            Self::Neg | Self::BitwiseNot => None,
        }
    }

    #[inline]
    pub(crate) fn feedback_rhs(self, input: Value) -> Value {
        self.feedback_step().map_or(input, Value::number_i32)
    }

    /// The same Number result for direct inputs and converted primitives.
    #[inline(always)]
    pub(crate) fn fold(self, number: NumberValue) -> NumberValue {
        match self {
            Self::Neg => number::neg(number),
            Self::BitwiseNot => number::bitwise_not(number),
            Self::Increment(delta) => number::add(number, NumberValue::Smi(delta)),
        }
    }
}

impl Interpreter {
    /// Negation, complement and update each perform ToNumeric exactly once.
    /// Conversion can invoke JavaScript. Only the resulting primitive is used
    /// when selecting the Number or BigInt implementation.
    pub(crate) fn unary_numeric_value(
        &mut self,
        stack: &mut ActivationStack,
        context: &crate::execution_context::ExecutionContext,
        value: Value,
        operation: UnaryNumeric,
    ) -> Result<Value, CommittedValueError> {
        let numeric = crate::coerce::to_numeric_or_throw(self, stack, context, &value)?;
        if let Some(number) = numeric.as_number() {
            return Ok(Value::number(operation.fold(number)));
        }
        let big = numeric
            .as_big_int()
            .ok_or(CommittedValueError::Fatal(VmError::InvalidOperand))?;
        match operation {
            UnaryNumeric::Neg => bigint::ops::neg(&mut self.gc_heap, big),
            UnaryNumeric::BitwiseNot => bigint::ops::bitwise_not(&mut self.gc_heap, big),
            UnaryNumeric::Increment(delta) => bigint::ops::step(&mut self.gc_heap, big, delta > 0),
        }
        .map(Value::big_int)
        .map_err(|err| CommittedValueError::JavaScript(bigint_to_vm_error(self, err)))
    }

    /// §7.2.13 `IsLooselyEqual(x, y)` with full access to the
    /// interpreter so the object × primitive ToPrimitive arm can
    /// invoke user-defined `@@toPrimitive` / `valueOf` / `toString`
    /// per §7.1.1. Two object operands compare via reference
    /// identity (§7.2.13 step 1 + IsStrictlyEqual for objects).
    pub(crate) fn loose_equal_with_context(
        &mut self,
        stack: &mut ActivationStack,
        context: &crate::execution_context::ExecutionContext,
        x: &Value,
        y: &Value,
    ) -> Result<bool, CommittedValueError> {
        match probe_loose_equal(*x, *y, &self.gc_heap) {
            Ok(result) => Ok(result),
            Err(pair) => self.coerce_loose_equal(stack, context, pair),
        }
    }

    pub(crate) fn coerce_loose_equal(
        &mut self,
        stack: &mut ActivationStack,
        context: &crate::execution_context::ExecutionContext,
        LooseCoercion { object, primitive }: LooseCoercion,
    ) -> Result<bool, CommittedValueError> {
        if let Some(tag) = self
            .unobservable_object_tag(object)
            .map_err(CommittedValueError::JavaScript)?
        {
            // The builtin spelling is a String, never a valid number
            // or BigInt. Other primitive types only match via those
            // conversions, or cannot equal a String.
            return Ok(primitive.as_string_gc().is_some_and(|string| {
                crate::string::eq_str(&self.gc_heap, string, tag.spelling())
            }));
        }
        self.with_handle_scope(|interp, scope| {
            let primitive = interp.scoped_value(scope, primitive);
            let coerced = interp.evaluate_observable_to_primitive(
                stack,
                context,
                &object,
                abstract_ops::ToPrimitiveHint::Default,
            )?;
            let primitive = interp.escape_scoped(primitive);
            Ok(abstract_ops::is_loosely_equal(
                &coerced,
                &primitive,
                &interp.gc_heap,
            ))
        })
    }
}

fn bigint_to_vm_error(interp: &Interpreter, err: bigint::ops::OpError) -> VmError {
    // §6.1.6.2.5 / .3 / .9 — BigInt division and remainder by zero,
    // a negative `**` exponent, and an unrepresentable shift all
    // raise RangeError, not TypeError.
    match err {
        bigint::ops::OpError::OutOfMemory(oom) => oom_to_vm(oom),
        other => interp.err_range(other.to_string().into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::JsString;
    use crate::heap_read::CurrentPayload as _;

    #[test]
    fn numeric_conversion_folds_match_primitive_coercion_without_changing_numeric_identity() {
        let mut vm = Interpreter::new().unwrap();
        let string = Value::string(JsString::from_str(" -0 ", vm.gc_heap_mut()).unwrap());
        for input in [
            Value::undefined(),
            Value::null(),
            Value::boolean(true),
            Value::boolean(false),
            Value::number_i32(i32::MIN),
            Value::double(-0.0),
            Value::double(7.0),
            Value::double(f64::NAN),
            Value::double(f64::INFINITY),
            string,
        ] {
            let canonical = Value::number(crate::coerce::primitive_to_number(&vm, &input).unwrap());
            let numeric = if input.is_number() { input } else { canonical };
            for (op, expected) in [(Op::ToNumber, canonical), (Op::ToNumeric, numeric)] {
                let folded = fold_numeric_conversion(op, input, vm.gc_heap()).unwrap();
                assert_eq!(folded.to_bits(), expected.to_bits());
            }
        }
    }

    #[test]
    fn numeric_folds_preserve_overflow_signed_zero_and_unordered_comparisons() {
        let int = NumberValue::Smi;
        let double = NumberValue::Double;
        assert_eq!(
            fold_numbers(BinaryOperator::Add, int(i32::MAX), int(1)),
            double(2_147_483_648.0)
        );
        let product = fold_numbers(BinaryOperator::Mul, int(0), int(-1));
        assert_eq!(product.as_f64().to_bits(), (-0.0f64).to_bits());
        for op in [
            BinaryOperator::LessThan,
            BinaryOperator::LessEq,
            BinaryOperator::GreaterThan,
            BinaryOperator::GreaterEq,
        ] {
            assert!(!compare_numbers(op, int(0), double(f64::NAN)));
            assert_eq!(
                compare_numbers(op, NumberValue::Smi(0), product),
                compare_numbers(op, NumberValue::Smi(0), NumberValue::Smi(0))
            );
        }
    }

    #[test]
    fn numeric_dispatch_boxes_only_the_committed_result() {
        use otter_bytecode::{
            FunctionCodeBuilder,
            Operand::{Imm32, Register},
        };
        let mut vm = Interpreter::new().unwrap();
        for (input, step, expected) in [
            (i32::MAX, 1, -2_147_483_648.0),
            (i32::MIN, -1, 2_147_483_649.0),
            (1, -1, -0.0),
        ] {
            let mut code = FunctionCodeBuilder::new();
            code.push(Op::LoadInt32, &[Register(0), Imm32(input)]);
            code.push(Op::AddImm, &[Register(1), Register(0), Imm32(step)]);
            code.push(Op::Neg, &[Register(1), Register(1)]);
            code.push(Op::Return, &[Register(1)]);
            let mut module = crate::test_support::minimal_bytecode_module("numeric-fold.js");
            module.functions[0].code = code.finish();
            let context = vm.link_module(module, Default::default()).unwrap();
            let value = vm.run(&context).unwrap().as_number().unwrap();
            assert_eq!(value.as_f64().to_bits(), f64::to_bits(expected));
        }
    }

    #[test]
    fn binary_dispatch_coerces_before_overwriting_the_left_register() {
        use otter_bytecode::{
            FunctionCodeBuilder,
            Operand::{Imm32, Register},
            PrimitiveLiteral,
        };

        // A Boolean exercises non-numeric dispatch and distinguishes
        // loose comparison from strict comparison with a numeric operand.
        let mut vm = Interpreter::new().unwrap();
        for (op, right, rhs, expected) in [
            (Op::Add, 2, Register(1), Value::number_i32(3)),
            (Op::AddImm, 2, Imm32(-2), Value::number_i32(-1)),
            (Op::Sub, 2, Register(1), Value::number_i32(-1)),
            (Op::SubImm, 2, Imm32(-2), Value::number_i32(3)),
            (Op::BitwiseAnd, 2, Register(1), Value::number_i32(0)),
            (Op::BitwiseAndImm, 2, Imm32(-1), Value::number_i32(1)),
            (Op::LessThan, 2, Register(1), Value::boolean(true)),
            (Op::LessThanImm, 2, Imm32(-1), Value::boolean(false)),
            (Op::Shl, 2, Register(1), Value::number_i32(4)),
            (Op::Ushr, 2, Register(1), Value::number_i32(0)),
            // true and 1 compare equal only under loose equality.
            (Op::Equal, 1, Register(1), Value::boolean(false)),
            (Op::NotEqual, 1, Register(1), Value::boolean(true)),
            (Op::EqualImm, 2, Imm32(1), Value::boolean(false)),
            (Op::NotEqualImm, 2, Imm32(1), Value::boolean(true)),
            (Op::LooseEqual, 1, Register(1), Value::boolean(true)),
            (Op::LooseNotEqual, 1, Register(1), Value::boolean(false)),
        ] {
            let mut code = FunctionCodeBuilder::new();
            code.push(Op::LoadPrimitive, &PrimitiveLiteral::True.operands(0));
            code.push(Op::LoadInt32, &[Register(1), Imm32(right)]);
            // Immediate forms require a distinct destination.
            let dst = if matches!(rhs, Imm32(_)) {
                Register(1)
            } else {
                Register(0)
            };
            code.push(op, &[dst, Register(0), rhs]);
            code.push(Op::Return, &[dst]);
            let mut module = crate::test_support::minimal_bytecode_module("binary-coercion.js");
            module.functions[0].code = code.finish();
            let context = vm.link_module(module, Default::default()).unwrap();
            assert_eq!(vm.run(&context).unwrap(), expected, "{op:?}");
        }
        assert_eq!(
            fold_numbers(
                BinaryOperator::Ushr,
                NumberValue::Smi(-1),
                NumberValue::Smi(32)
            ),
            NumberValue::Double(f64::from(u32::MAX))
        );
    }

    #[test]
    fn unary_dispatch_coerces_before_replacing_input_and_preserves_signed_steps() {
        use otter_bytecode::{
            FunctionCodeBuilder,
            Operand::{Imm32, Register},
            PrimitiveLiteral,
        };
        let mut vm = Interpreter::new().unwrap();
        // Replace a Boolean in place, then apply a signed update to the result.
        for (op, expected) in [
            (Op::Neg, -1),
            (Op::BitwiseNot, -2),
            (Op::LogicalNot, 0),
            (Op::Increment, 0),
            (Op::ToNumber, 1),
            (Op::ToNumeric, 1),
        ] {
            let mut code = FunctionCodeBuilder::new();
            code.push(Op::LoadPrimitive, &PrimitiveLiteral::True.operands(0));
            if op == Op::Increment {
                code.push(op, &[Register(0), Register(0), Imm32(-1)]);
            } else {
                code.push(op, &[Register(0), Register(0)]);
            }
            code.push(Op::Increment, &[Register(0), Register(0), Imm32(-1)]);
            code.push(Op::Return, &[Register(0)]);
            let mut module = crate::test_support::minimal_bytecode_module("unary-coercion.js");
            module.functions[0].code = code.finish();
            let context = vm.link_module(module, Default::default()).unwrap();
            assert_eq!(
                vm.run(&context).unwrap(),
                Value::number_i32(expected - 1),
                "{op:?}"
            );
        }
    }

    #[test]
    fn numeric_runtime_op_decodes_binary_and_signed_update_operands() {
        assert_eq!(
            NumericRuntimeOp::decode_abi(Op::Sub as u64, 41).expect("binary opcode"),
            NumericRuntimeOp::Binary {
                operator: BinaryOperator::Sub,
                rhs: 41
            }
        );
        assert_eq!(
            NumericRuntimeOp::decode_abi(Op::Increment as u64, u32::MAX.into())
                .expect("signed update opcode"),
            NumericRuntimeOp::Unary(UnaryNumeric::Increment(-1))
        );
    }

    #[test]
    fn numeric_runtime_op_rejects_non_numeric_and_unrepresentable_operands() {
        assert!(matches!(
            NumericRuntimeOp::decode_abi(Op::Add as u64, 0),
            Err(VmError::InvalidOperand)
        ));
        assert!(matches!(
            NumericRuntimeOp::decode_abi(Op::Sub as u64, u64::from(u16::MAX) + 1),
            Err(VmError::InvalidOperand)
        ));
        assert!(matches!(
            NumericRuntimeOp::decode_abi(u64::from(u8::MAX) + 1, 0),
            Err(VmError::InvalidOperand)
        ));
    }

    #[test]
    fn numeric_stub_accepts_only_register_binaries_and_unary_arithmetic() {
        let mut accepted = 0;
        for byte in u8::MIN..=u8::MAX {
            let decoded = NumericRuntimeOp::decode_abi(u64::from(byte), 13);
            match decoded {
                Ok(NumericRuntimeOp::Binary { operator, rhs }) => {
                    let op = otter_bytecode::encoding::op_from_byte(byte).unwrap();
                    assert!(!matches!(
                        op,
                        Op::Add | Op::AddImm | Op::SubImm | Op::BitwiseAndImm | Op::LessThanImm
                    ));
                    assert_eq!(BinaryOperator::from_opcode(op), Some(operator));
                    assert_eq!(rhs, 13);
                    accepted += 1;
                }
                Ok(NumericRuntimeOp::Unary(_)) => {
                    assert!(matches!(
                        otter_bytecode::encoding::op_from_byte(byte),
                        Some(Op::Neg | Op::BitwiseNot | Op::Increment)
                    ));
                    accepted += 1;
                }
                Err(VmError::InvalidOperand) => {}
                Err(error) => panic!("unexpected numeric decoding failure {error:?}"),
            }
        }
        assert_eq!(accepted, 18);
    }

    #[test]
    fn add_places_its_concatenation_and_number_text_at_its_site() {
        use otter_gc::pretenuring::PretenureDecision;
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        interp.gc_heap.set_gc_stress(0, false);
        let mut stack = crate::ActivationStack::new();
        let context = crate::execution_context::ExecutionContext::from_module(
            crate::test_support::minimal_bytecode_module("add-site-placement-test.js"),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture");
        let prefix = Value::string(
            JsString::from_str("String for the leaf node of key ", interp.gc_heap_mut())
                .expect("prefix"),
        );
        let cell = std::sync::atomic::AtomicU16::new(0);
        let sum = interp
            .binary_operator_value(
                &mut stack,
                &context,
                BinaryOperator::Add,
                Value::number_i32(2),
                Value::number_i32(3),
                Some(&cell),
            )
            .expect("numeric sum");
        assert_eq!(sum, Value::number_i32(5));
        assert_eq!(
            cell.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "a sum registers no site"
        );

        let tracked = interp
            .binary_operator_value(
                &mut stack,
                &context,
                BinaryOperator::Add,
                prefix,
                Value::number_f64(0.25),
                Some(&cell),
            )
            .expect("tracked concatenation");
        let site = cell.load(std::sync::atomic::Ordering::Relaxed);
        assert_ne!(site, 0);
        let string = tracked.as_string(interp.gc_heap()).expect("string result");
        crate::heap_read::inspect(interp.gc_heap(), string.handle(), |pin| {
            assert!(pin.is_young());
            assert_eq!(pin.allocation_site(), site);
        });

        interp
            .gc_heap
            .allocation_sites_mut()
            .set_decision_for_test(site, PretenureDecision::Tenure);
        let tenured = interp
            .binary_operator_value(
                &mut stack,
                &context,
                BinaryOperator::Add,
                prefix,
                Value::number_f64(0.75),
                Some(&cell),
            )
            .expect("tenured concatenation");
        let string = tenured.as_string(interp.gc_heap()).expect("string result");
        let right = interp
            .gc_heap()
            .read_resident(
                string.handle(),
                |body| match crate::string::JsStringBody::repr(body) {
                    crate::string::gc_body::JsStringBodyRepr::Cons { right, .. } => Some(right),
                    _ => None,
                },
            )
            .expect("a cons result");
        assert!(!interp.gc_heap().is_young(string.handle()));
        assert!(
            !interp.gc_heap().is_young(right),
            "the number text is old too"
        );
        let text = string.to_lossy_string(interp.gc_heap());
        assert_eq!(text, "String for the leaf node of key 0.75");
    }

    #[test]
    fn add_kernel_roots_string_operands_without_frame_storage() {
        let mut interp = Interpreter::new().expect("fixture interpreter bootstrap");
        let lhs_text = "rooted-string-value-that-is-longer-than-inline-";
        let lhs = Value::string(
            JsString::from_str(lhs_text, interp.gc_heap_mut()).expect("left string allocation"),
        );
        let mut stack = crate::ActivationStack::new();
        let context = crate::execution_context::ExecutionContext::from_module(
            crate::test_support::minimal_bytecode_module("add-kernel-rooting-test.js"),
            crate::source_registry::SourceRegistry::default(),
        )
        .expect("valid bytecode fixture");
        let result = interp
            .binary_operator_value(
                &mut stack,
                &context,
                BinaryOperator::Add,
                lhs,
                Value::number_i32(7),
                None,
            )
            .expect("string addition");
        let text = result
            .as_string(interp.gc_heap())
            .expect("string result")
            .to_lossy_string(interp.gc_heap());
        assert_eq!(text, format!("{lhs_text}7"));
    }
}
