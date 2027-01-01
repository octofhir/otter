//! Literal expression lowering.
//!
//! # Contents
//! - [`compile_string_literal`] — lowers string literals.
//! - [`compile_bigint_literal`] — lowers bigint literals.
//! - [`compile_regexp_literal`] — lowers regular expression literals.
//! - [`emit_number_constant`] — lowers numeric literals and folded numbers.
//! - [`emit_array_constant`] loads a folded element in a mixed array.
//! - [`Compiler::emit_boolean`] writes a primitive to the selected register.
//!
//! # Invariants
//! - Each successful literal lowering writes exactly one result register.
//! - BigInt and RegExp payloads are validated before their load is emitted.
//!
//! # See also
//! - [`super`] — expression dispatch and shared helpers.

use crate::*;
use oxc_ast::ast::{BigIntLiteral, RegExpLiteral, StringLiteral};

pub(crate) fn compile_string_literal(
    cx: &mut Compiler,
    lit: &StringLiteral<'_>,
    _span: (u32, u32),
) -> Result<u16, CompileError> {
    let destination = cx.alloc_scratch();
    compile_string_literal_into(cx, lit, destination)
}

pub(crate) fn compile_string_literal_into(
    cx: &mut Compiler,
    lit: &StringLiteral<'_>,
    destination: u16,
) -> Result<u16, CompileError> {
    let const_idx = cx.module.intern_string_literal(lit.value);
    cx.emit(
        Op::LoadString,
        [
            Operand::Register(destination),
            Operand::ConstIndex(const_idx),
        ],
        (lit.span.start, lit.span.end),
    );
    Ok(destination)
}

/// §13.2.5.5 — a `BigInt` literal used as a property key becomes the
/// string `ToString(BigInt)` (always decimal, base-independent). oxc
/// normalizes `lit.value` to the digit text; reformatting through
/// `num_bigint` collapses any radix prefix to canonical decimal.
pub(crate) fn bigint_literal_property_name(lit: &BigIntLiteral<'_>) -> Option<String> {
    lit.value
        .as_str()
        .parse::<num_bigint::BigInt>()
        .ok()
        .map(|b| b.to_string())
}

pub(crate) fn compile_bigint_literal(
    cx: &mut Compiler,
    lit: &BigIntLiteral<'_>,
    destination: u16,
) -> Result<u16, CompileError> {
    let span = (lit.span.start, lit.span.end);
    let decimal = lit.value.as_str().to_string();
    // Compile-time syntactic validation so the runtime
    // parse path can stay strict (treats failure as
    // `InvalidOperand` rather than a surfaced parse error).
    if decimal.parse::<num_bigint::BigInt>().is_err() {
        return Err(CompileError::Unsupported {
            node: format!("BigIntLiteral with non-decimal payload `{decimal}`"),
            span,
        });
    }
    let const_idx = cx.module.intern_constant(Constant::BigInt { decimal });
    cx.emit(
        Op::LoadBigInt,
        [
            Operand::Register(destination),
            Operand::ConstIndex(const_idx),
        ],
        span,
    );
    Ok(destination)
}

pub(crate) fn compile_regexp_literal(
    cx: &mut Compiler,
    lit: &RegExpLiteral<'_>,
    destination: u16,
) -> Result<u16, CompileError> {
    let span = (lit.span.start, lit.span.end);
    let pattern_text = lit.regex.pattern.text.as_str();
    let flags_str = lit.regex.flags.to_string();
    // Compile-time validation uses the runtime parser, without building a matcher.
    // Feed the pattern + flags to it
    // so we surface a clean `Unsupported` for patterns it rejects (e.g.
    // unterminated groups). Mirrors the BigIntLiteral approach. The `g`, `y`,
    // and `d` flags live above the matcher per JS spec (§22.2.6.4
    // [`get RegExp.prototype.flags`](https://tc39.es/ecma262/#sec-get-regexp.prototype.flags)),
    // so we strip them before validation.
    let mut engine_flags = otter_regex::Flags::default();
    let mut saw_u = false;
    let mut saw_v = false;
    for c in flags_str.chars() {
        match c {
            'd' | 'g' | 'y' => {}
            'i' => engine_flags.ignore_case = true,
            'm' => engine_flags.multiline = true,
            's' => engine_flags.dot_all = true,
            'u' => {
                engine_flags.unicode = true;
                saw_u = true;
            }
            'v' => {
                engine_flags.unicode_sets = true;
                saw_v = true;
            }
            other => {
                return Err(CompileError::Unsupported {
                    node: format!(
                        "RegExpLiteral `/{pattern_text}/{flags_str}` has unsupported flag `{other}`"
                    ),
                    span,
                });
            }
        }
    }
    if saw_u && saw_v {
        return Err(CompileError::Unsupported {
            node: format!(
                "RegExpLiteral `/{pattern_text}/{flags_str}` rejected: flags `u` and `v` are mutually exclusive (§22.2.4)"
            ),
            span,
        });
    }
    let pattern_utf16: Vec<u16> = pattern_text.encode_utf16().collect();
    if let Err(e) = otter_regex::validate_utf16(&pattern_utf16, engine_flags) {
        return Err(CompileError::Unsupported {
            node: format!("RegExpLiteral `/{pattern_text}/{flags_str}` rejected: {e}"),
            span,
        });
    }
    let const_idx = cx.module.intern_constant(Constant::RegExp {
        pattern_utf16,
        flags: flags_str,
    });
    cx.emit(
        Op::LoadRegExp,
        [
            Operand::Register(destination),
            Operand::ConstIndex(const_idx),
        ],
        span,
    );
    Ok(destination)
}

pub(super) fn i32_from_f64(value: f64) -> Option<i32> {
    if value.fract() == 0.0
        && value.is_finite()
        && (i32::MIN as f64..=i32::MAX as f64).contains(&value)
        && !(value == 0.0 && value.is_sign_negative())
    {
        Some(value as i32)
    } else {
        None
    }
}

/// Emit a compile-time-known number into `destination`.
///
/// Shares the Smi fast path with source literals so a value folded by the
/// compiler (for example the operand of a unary `-`) lowers exactly as the
/// same number written directly in the source would.
pub(crate) fn emit_number_constant(
    cx: &mut Compiler,
    value: f64,
    span: (u32, u32),
    destination: u16,
) -> u16 {
    // Smi fast path: integer-valued number in i32 range. `-0` is excluded —
    // it is not representable as an `Imm32` and must keep its sign.
    if let Some(integer) = i32_from_f64(value) {
        cx.emit(
            Op::LoadInt32,
            [Operand::Register(destination), Operand::Imm32(integer)],
            span,
        );
    } else {
        let const_idx = cx.module.intern_number_constant(value);
        cx.emit(
            Op::LoadNumber,
            [
                Operand::Register(destination),
                Operand::ConstIndex(const_idx),
            ],
            span,
        );
    }
    destination
}

/// A dynamic suffix prevents sharing the array. Use the folded values
/// directly, including the already decoded UTF-16 units and signed zero.
pub(super) fn emit_array_constant(
    cx: &mut Compiler,
    value: otter_bytecode::BoilerplateElement,
    span: (u32, u32),
) -> u16 {
    use otter_bytecode::{BoilerplateElement::*, PrimitiveLiteral};
    let dst = cx.alloc_scratch();
    match value {
        Number { bits } => return emit_number_constant(cx, f64::from_bits(bits), span, dst),
        String { utf16 } => {
            let index = cx.module.intern_constant(Constant::StringLiteral {
                utf16: utf16.into(),
            });
            cx.emit(
                Op::LoadString,
                [Operand::Register(dst), Operand::ConstIndex(index)],
                span,
            );
        }
        Boolean { value } => cx.emit_boolean(dst, value, span),
        Null => cx.emit(
            Op::LoadPrimitive,
            PrimitiveLiteral::Null.operands(dst),
            span,
        ),
        Undefined => cx.emit(Op::LoadUndefined, [Operand::Register(dst)], span),
        Hole => cx.emit(Op::LoadHole, [Operand::Register(dst)], span),
    }
    dst
}

impl Compiler<'_> {
    pub(crate) fn emit_boolean(&mut self, dst: u16, value: bool, span: (u32, u32)) {
        use otter_bytecode::PrimitiveLiteral;
        let literal = if value {
            PrimitiveLiteral::True
        } else {
            PrimitiveLiteral::False
        };
        self.emit(Op::LoadPrimitive, literal.operands(dst), span);
    }
}
