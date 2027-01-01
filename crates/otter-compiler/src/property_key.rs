//! Canonical public keys for definitions and pattern extraction.
//!
//! # Contents
//! - [MemberKey::prepare] fixes the key before evaluating a value or destination.
//! - [MemberKey::into_register] materializes a name only where an operand requires it.
//! - [emit_function_name] applies the descriptor's prefix to a canonical key.
//!
//! # Invariants
//! - Member access, including super, keeps its uncoerced key until GetValue
//!   or PutValue. Only property definitions and patterns convert up front.
//! - Literal strings retain lone surrogates. Runtime numeric formatting owns
//!   all spellings outside the exact integer range.
//!
//! # See also
//! [crate::property_emit] consumes the selected keys.

use crate::{CompileError, Compiler, MemberKey, Op, Operand, compile_expr};
use oxc_ast::ast::PropertyKey;

/// The public name of a literal key when its spelling is settled at compile
/// time. Preserve non-integral number formatting and lone UTF-16 surrogates
/// by lowering those literals through the VM.
pub(crate) fn literal_property_name(cx: &Compiler, key: &PropertyKey<'_>) -> Option<String> {
    match key {
        PropertyKey::StaticIdentifier(id) => Some(id.name.as_str().to_owned()),
        PropertyKey::StringLiteral(lit) => cx.module.literal_name(lit).map(str::to_owned),
        PropertyKey::NumericLiteral(lit) => numeric_literal_to_property_key(lit.value),
        PropertyKey::BigIntLiteral(lit) => crate::expr::literal::bigint_literal_property_name(lit),
        _ => None,
    }
}

impl MemberKey {
    pub(crate) fn prepare(
        cx: &mut Compiler,
        key: &PropertyKey<'_>,
        computed: bool,
        span: (u32, u32),
    ) -> Result<Self, CompileError> {
        let name = if computed {
            None
        } else {
            literal_property_name(cx, key)
        };
        Self::from_name(cx, key, name.as_deref(), span)
    }

    fn from_name(
        cx: &mut Compiler,
        key: &PropertyKey<'_>,
        name: Option<&str>,
        span: (u32, u32),
    ) -> Result<Self, CompileError> {
        if let Some(name) = name {
            return Ok(Self::Named(cx.module.intern_name(name)));
        }
        let expr = key
            .as_expression()
            .ok_or_else(|| CompileError::Unsupported {
                node: "Expected a public property key".to_owned(),
                span,
            })?;
        let dst = cx.alloc_scratch();
        let keep = cx.scratch;
        let raw = compile_expr(cx, expr, span)?;
        cx.emit(
            Op::ToPropertyKey,
            [Operand::Register(dst), Operand::Register(raw)],
            span,
        );
        cx.reset_scratch(keep);
        Ok(Self::Computed(dst))
    }

    pub(crate) fn into_register(self, cx: &mut Compiler, span: (u32, u32)) -> u16 {
        match self {
            Self::Computed(reg) => reg,
            Self::Named(index) => {
                let dst = cx.alloc_scratch();
                cx.emit(
                    Op::LoadString,
                    [Operand::Register(dst), Operand::ConstIndex(index)],
                    span,
                );
                dst
            }
        }
    }
}

/// A definition has already classified the literal for NamedEvaluation.
pub(crate) fn emit_property_key(
    cx: &mut Compiler,
    key: &PropertyKey<'_>,
    name: Option<&str>,
    span: (u32, u32),
) -> Result<u16, CompileError> {
    let key = MemberKey::from_name(cx, key, name, span)?;
    Ok(key.into_register(cx, span))
}

/// §10.2.10. Computed names and accessor prefixes use the canonical key.
pub(crate) fn emit_function_name(
    cx: &mut Compiler,
    value: u16,
    key: u16,
    prefix: &str,
    span: (u32, u32),
) {
    let prefix = cx.module.intern_name(prefix);
    cx.emit(
        Op::SetFunctionName,
        [
            Operand::Register(value),
            Operand::Register(key),
            Operand::ConstIndex(prefix),
        ],
        span,
    );
}

/// The settled property-key spelling of a `NumericLiteral` per
/// §6.1.6.1.13 `Number::toString`: the bare integer string ("1", not
/// "1.0") for an integral value inside the exactly-representable range.
///
/// `None` for everything else — a fractional value, a magnitude past
/// the integer range, `Infinity`, `NaN`. Those keys are lowered through
/// the computed-key path instead, where the runtime's §7.1.19
/// ToPropertyKey formats the number, so the engine keeps exactly one
/// Number-to-String implementation.
fn numeric_literal_to_property_key(n: f64) -> Option<String> {
    const EXACT_INTEGER_LIMIT: f64 = 9_007_199_254_740_992.0;
    if n.is_finite() && n.fract() == 0.0 && n.abs() <= EXACT_INTEGER_LIMIT {
        // `-0` stringifies as "0" (§6.1.6.1.13 step 2).
        return Some(format!("{}", n as i64));
    }
    None
}
