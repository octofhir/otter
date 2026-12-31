//! Completion of binary operations over evaluated operands.
//!
//! # Contents
//! - Number operands use the same kernels before and after coercion.
//! - Addition and comparisons convert both primitives before choosing a domain.
//! - Other operators complete ToNumeric on the left before touching the right.
//!
//! # Invariants
//! A register miss resumes at conversion. No operator reloads a caller operand.
//! The right input and converted left survive observable conversions in handles.
//! Only concatenation consumes the allocation site. No numeric pair crosses GC.
//!
//! # See also
//! [crate::number] and [crate::bigint::ops] implement the numeric operations.

#![forbid(unsafe_code)]

use super::{bigint_to_vm_error, compare_numbers, fold_numbers};
use crate::{
    BinaryOperator as B, ExecutionContext, Interpreter, JsString, Value, VmError,
    abstract_ops::{self, NumericKind, RelationalOutcome, ToPrimitiveHint},
    activation_stack::ActivationStack,
    bigint,
    native_abi::CommittedValueError::{self, JavaScript},
    oom_to_vm,
};
use std::sync::atomic::AtomicU16;

impl B {
    pub(crate) fn is_comparison(self) -> bool {
        matches!(
            self,
            Self::LessThan | Self::GreaterThan | Self::LessEq | Self::GreaterEq
        )
    }
}

impl Interpreter {
    /// Entry for callers that have not inspected their boxed operands.
    pub(crate) fn binary_operator_value(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        op: B,
        lhs: Value,
        rhs: Value,
        site: Option<&AtomicU16>,
    ) -> Result<Value, CommittedValueError> {
        if let (Some(a), Some(b)) = (lhs.as_number(), rhs.as_number()) {
            return Ok(if op.is_comparison() {
                Value::boolean(compare_numbers(op, a, b))
            } else {
                Value::number(fold_numbers(op, a, b))
            });
        }
        self.binary_after_number_miss(stack, context, op, lhs, rhs, site)
    }

    /// The interpreter has already ruled out two Numbers. Preserve that
    /// decision across PC publication, including immediate forms.
    pub(crate) fn binary_after_number_miss(
        &mut self,
        stack: &mut ActivationStack,
        context: &ExecutionContext,
        op: B,
        lhs: Value,
        rhs: Value,
        site: Option<&AtomicU16>,
    ) -> Result<Value, CommittedValueError> {
        let (lhs, rhs) = if op == B::Add || op.is_comparison() {
            let hint = if op == B::Add {
                ToPrimitiveHint::Default
            } else {
                ToPrimitiveHint::Number
            };
            let (left, right) = if lhs.is_primitive() && rhs.is_primitive() {
                (lhs, rhs)
            } else {
                self.convert_pair(lhs, rhs, |vm, x| {
                    vm.evaluate_to_primitive(stack, context, &x, hint)
                })?
            };
            if op.is_comparison() {
                return self.compare_primitives(op, left, right);
            }
            if left.is_string() || right.is_string() {
                return self.concatenate_primitives(left, right, site);
            }
            (left, right)
        } else if (lhs.is_number() || lhs.is_big_int()) && (rhs.is_number() || rhs.is_big_int()) {
            (lhs, rhs)
        } else {
            // A left Symbol throws before a right valueOf can run.
            self.convert_pair(lhs, rhs, |vm, x| {
                crate::coerce::to_numeric_or_throw(vm, stack, context, &x)
            })?
        };
        let left = abstract_ops::to_numeric_kind(&lhs, &self.gc_heap);
        let right = abstract_ops::to_numeric_kind(&rhs, &self.gc_heap);
        match (left, right) {
            (Some(NumericKind::Num(a)), Some(NumericKind::Num(b))) => {
                Ok(Value::number(fold_numbers(op, a, b)))
            }
            (Some(NumericKind::Big(a)), Some(NumericKind::Big(b))) => {
                use bigint::ops;
                let operation: ops::Binary = match op {
                    B::Add => ops::add,
                    B::Sub => ops::sub,
                    B::Mul => ops::mul,
                    B::Div => ops::div,
                    B::Rem => ops::rem,
                    B::Pow => ops::pow,
                    B::BitwiseAnd => ops::bitwise_and,
                    B::BitwiseOr => ops::bitwise_or,
                    B::BitwiseXor => ops::bitwise_xor,
                    B::Shl => ops::shl,
                    B::Shr => ops::shr,
                    B::Ushr => return Err(JavaScript(VmError::TypeMismatch)),
                    _ => unreachable!("comparison completed before numeric arithmetic"),
                };
                operation(&mut self.gc_heap, a, b, &mut bigint::gc_body::no_roots)
                    .map(Value::big_int)
                    .map_err(|err| JavaScript(bigint_to_vm_error(self, err)))
            }
            _ => Err(JavaScript(VmError::TypeMismatch)),
        }
    }

    fn convert_pair(
        &mut self,
        lhs: Value,
        rhs: Value,
        mut convert: impl FnMut(&mut Self, Value) -> Result<Value, CommittedValueError>,
    ) -> Result<(Value, Value), CommittedValueError> {
        self.with_handle_scope(|vm, scope| {
            let left = vm.scoped_value(scope, lhs);
            let right = vm.scoped_value(scope, rhs);
            let value = convert(vm, vm.escape_scoped(left))?;
            vm.set_scoped(left, value);
            let right = convert(vm, vm.escape_scoped(right))?;
            Ok((vm.escape_scoped(left), right))
        })
    }

    fn compare_primitives(
        &self,
        op: B,
        lhs: Value,
        rhs: Value,
    ) -> Result<Value, CommittedValueError> {
        if lhs.is_symbol() || rhs.is_symbol() {
            return Err(JavaScript(VmError::TypeMismatch));
        }
        // Swap only the converted primitives. An unordered result fails
        // both strict and inclusive comparisons.
        let (a, b) = if matches!(op, B::GreaterThan | B::LessEq) {
            (rhs, lhs)
        } else {
            (lhs, rhs)
        };
        let outcome = abstract_ops::abstract_relational_comparison(&a, &b, &self.gc_heap);
        Ok(Value::boolean(match outcome {
            RelationalOutcome::LessThan => matches!(op, B::LessThan | B::GreaterThan),
            RelationalOutcome::NotLessThan => matches!(op, B::GreaterEq | B::LessEq),
            RelationalOutcome::Undefined => false,
        }))
    }

    fn concatenate_primitives(
        &mut self,
        lhs: Value,
        rhs: Value,
        site: Option<&AtomicU16>,
    ) -> Result<Value, CommittedValueError> {
        let placement = self.literal_site_placement(site);
        if let (Some(a), Some(b)) = (lhs.as_string_gc(), rhs.as_string_gc()) {
            return crate::string::gc_body::concat_string_bodies(
                &mut self.gc_heap,
                a,
                b,
                placement,
            )
            .map(Value::string_gc)
            .map_err(|err| JavaScript(crate::string::concat_error_to_vm(self, err)));
        }
        if let Some(result) = self.try_concat_string_int32(lhs, rhs, placement) {
            return result.map_err(oom_to_vm).map_err(JavaScript);
        }
        self.with_handle_scope(|vm, scope| {
            let right = vm.scoped_value(scope, rhs);
            let a = vm
                .js_string_for_concat(lhs, placement)
                .map_err(JavaScript)?;
            let left = vm.scoped_value(scope, Value::string(a));
            let b = vm
                .js_string_for_concat(vm.escape_scoped(right), placement)
                .map_err(JavaScript)?;
            let a = vm
                .escape_scoped(left)
                .as_string(&vm.gc_heap)
                .ok_or(JavaScript(VmError::TypeMismatch))?;
            JsString::concat_at(a, b, vm.gc_heap_mut(), placement)
                .map(Value::string)
                .map_err(|err| JavaScript(crate::string::concat_error_to_vm(vm, err)))
        })
    }
}
