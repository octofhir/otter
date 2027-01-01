//! Template literal and tagged-template lowering helpers.
//!
//! # Contents
//! - template quasi interning
//! - template literal concatenation
//! - tagged template call assembly
//! - Shared call lowering for all tags, including mutable builtins.
//!
//! # Invariants
//! - One tagged site owns the paired spellings of each segment. Equal sites stay distinct.
//! - Untagged substitutions convert with the string hint before the next expression runs.
//!
//! # See also
//! - `calls` and `expr`

use crate::value_list::ValueList;
use crate::*;
use otter_bytecode::TemplatePart;

/// Intern the cooked UTF-16 text of a template element.
pub(crate) fn intern_template_quasi(
    cx: &mut Compiler,
    quasi: &oxc_ast::ast::TemplateElement<'_>,
) -> u32 {
    cx.module.intern_cooked(
        quasi.value.cooked.unwrap_or(oxc_str::JSStr::empty()),
        quasi.value.raw.as_str(),
    )
}

/// Evaluate substitutions left to right, using the string hint before
/// evaluating the next expression. The accumulator always contains a string.
pub(crate) fn compile_template_literal(
    cx: &mut Compiler,
    t: &oxc_ast::ast::TemplateLiteral<'_>,
) -> Result<u16, CompileError> {
    let span = (t.span.start, t.span.end);
    let acc = cx.alloc_scratch();
    let first = intern_template_quasi(cx, &t.quasis[0]);
    cx.emit(
        Op::LoadString,
        [Operand::Register(acc), Operand::ConstIndex(first)],
        span,
    );
    let mark = cx.scratch;
    for (expr, quasi) in t.expressions.iter().zip(&t.quasis[1..]) {
        let value = compile_expr(cx, expr, span)?;
        let primitive = cx.alloc_scratch();
        cx.emit(
            Op::ToPrimitive,
            [
                Operand::Register(primitive),
                Operand::Register(value),
                otter_bytecode::ToPrimitiveHint::String.operand(),
            ],
            span,
        );
        cx.emit(
            Op::Add,
            [
                Operand::Register(acc),
                Operand::Register(acc),
                Operand::Register(primitive),
            ],
            span,
        );
        cx.reset_scratch(mark);
        if quasi.value.cooked.is_some_and(|text| !text.is_empty()) {
            let text = intern_template_quasi(cx, quasi);
            let piece = cx.alloc_scratch();
            cx.emit(
                Op::LoadString,
                [Operand::Register(piece), Operand::ConstIndex(text)],
                span,
            );
            cx.emit(
                Op::Add,
                [
                    Operand::Register(acc),
                    Operand::Register(acc),
                    Operand::Register(piece),
                ],
                span,
            );
            cx.reset_scratch(mark);
        }
    }
    Ok(acc)
}

/// Get the tag before evaluating the substitutions. The VM owns
/// GetTemplateObject and calls the live function with the original values.
pub(crate) fn compile_tagged_template(
    cx: &mut Compiler,
    t: &oxc_ast::ast::TaggedTemplateExpression<'_>,
    tail: bool,
) -> Result<u16, CompileError> {
    let span = (t.span.start, t.span.end);

    let mark = cx.scratch;
    let (tag_reg, this_reg) = compile_call_reference(cx, unwrap_ts_expr(&t.tag), span, None)?;

    let parts = t
        .quasi
        .quasis
        .iter()
        .map(|quasi| {
            let raw = quasi.value.raw.as_str();
            let units = cx.module.raw_units(raw);
            match quasi.value.cooked {
                None => TemplatePart::Invalid(units),
                Some(cooked) if cooked.as_str() == Some(raw) => TemplatePart::Verbatim(units),
                Some(cooked) => TemplatePart::Escaped {
                    raw: units,
                    cooked: crate::literal_text::cooked_units(cooked, raw, cx.module.escaped)
                        .collect(),
                },
            }
        })
        .collect();
    let site_idx = cx.module.push_template(parts);
    let strings_reg = cx.alloc_scratch();
    cx.emit(
        Op::GetTemplateObject,
        [
            Operand::Register(strings_reg),
            Operand::ConstIndex(site_idx),
        ],
        span,
    );

    let mut args = ValueList::new(cx, 1 + t.quasi.expressions.len(), span);
    args.push(cx, strings_reg, span);
    for expr in &t.quasi.expressions {
        args.element(cx, expr, span)?;
    }
    Ok(emit_loaded_call(
        cx, mark, tag_reg, this_reg, &args, tail, span,
    ))
}
