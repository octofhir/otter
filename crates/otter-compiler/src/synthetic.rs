//! Literal interning and key-formatting helpers shared by expression lowering.
//!
//! # Contents
//! - UTF-16 string interning
//! - Public property keys and function names for objects and classes
//! - numeric literal property-key formatting
//!
//! # Invariants
//! - Computed keys convert to string or symbol before value evaluation.
//! - OXC strings retain their exact UTF-16 code units.
//!
//! # See also
//! - `module_state` and `expr`

use crate::{CompileError, Compiler, Op, Operand, compile_expr};
use oxc_ast::ast::PropertyKey;

/// Intern an OXC JavaScript string without replacing unpaired surrogates.
pub(crate) fn intern_js_string(cx: &mut crate::Compiler, value: oxc_str::JSStr<'_>) -> u32 {
    cx.intern_string_literal(value)
}

/// The public name of a literal key when its spelling is settled at compile
/// time. Preserve non-integral number formatting and lone UTF-16 surrogates
/// by lowering those literals through the VM.
pub(crate) fn literal_property_name(key: &PropertyKey<'_>) -> Option<String> {
    match key {
        PropertyKey::StaticIdentifier(id) => Some(id.name.as_str().to_owned()),
        PropertyKey::StringLiteral(lit) => lit.value.as_str().map(str::to_owned),
        PropertyKey::NumericLiteral(lit) => numeric_literal_to_property_key(lit.value),
        PropertyKey::BigIntLiteral(lit) => crate::expr::literal::bigint_literal_property_name(lit),
        _ => None,
    }
}

/// §13.2.5.4. Keep just the canonical key live for naming and definition.
pub(crate) fn emit_property_key(
    cx: &mut Compiler,
    key: &PropertyKey<'_>,
    name: Option<&str>,
    span: (u32, u32),
) -> Result<u16, CompileError> {
    let dst = cx.alloc_scratch();
    if let Some(name) = name {
        let idx = cx.intern_string_constant(name);
        cx.emit(
            Op::LoadString,
            [Operand::Register(dst), Operand::ConstIndex(idx)],
            span,
        );
    } else {
        let keep = cx.scratch;
        let expr = key
            .as_expression()
            .ok_or_else(|| CompileError::Unsupported {
                node: "Expected a public property key".to_string(),
                span,
            })?;
        let raw = compile_expr(cx, expr, span)?;
        cx.emit(
            Op::ToPropertyKey,
            [Operand::Register(dst), Operand::Register(raw)],
            span,
        );
        cx.reset_scratch(keep);
    }
    Ok(dst)
}

/// §10.2.10. Computed names and accessor prefixes use the canonical key.
pub(crate) fn emit_function_name(
    cx: &mut Compiler,
    value: u16,
    key: u16,
    prefix: &str,
    span: (u32, u32),
) {
    let prefix = cx.intern_string_constant(prefix);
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
pub(crate) fn numeric_literal_to_property_key(n: f64) -> Option<String> {
    const EXACT_INTEGER_LIMIT: f64 = 9_007_199_254_740_992.0;
    if n.is_finite() && n.fract() == 0.0 && n.abs() <= EXACT_INTEGER_LIMIT {
        // `-0` stringifies as "0" (§6.1.6.1.13 step 2).
        return Some(format!("{}", n as i64));
    }
    None
}
