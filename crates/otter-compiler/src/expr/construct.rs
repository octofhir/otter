//! Constructor invocation for new expressions and explicit super calls.
//!
//! # Contents
//! - [compile_construct] evaluates the constructor and arguments once.
//!
//! # Invariants
//! - GetSuperConstructor precedes argument evaluation. Only a successful
//!   super construct binds the derived receiver, including its context slot.
//! - Both forms use the same dense and array argument encodings.
//!
//! # See also
//! - [crate::class] supplies the live parent and [crate::value_list] the arguments.

use crate::value_list::{ValueList, compile_arguments};
use crate::*;
use oxc_ast::ast::Argument;

pub(crate) fn compile_construct(
    cx: &mut Compiler,
    callee: &Expression<'_>,
    arguments: &[Argument<'_>],
    span: (u32, u32),
) -> Result<u16, CompileError> {
    let mark = cx.scratch;
    let is_super = matches!(callee, Expression::Super(_));
    let ctor = if is_super {
        crate::class::load_super_constructor(cx, span)?
    } else {
        super::compile_operand(cx, callee, Some(span.1), span)?
    };
    let args = compile_arguments(cx, arguments, span)?;
    cx.reset_scratch(mark);
    let dst = cx.alloc_scratch();
    match args {
        ValueList::Array(array) => {
            let op = if is_super {
                Op::SuperConstructSpread
            } else {
                Op::NewSpread
            };
            cx.emit(
                op,
                [
                    Operand::Register(dst),
                    Operand::Register(ctor),
                    Operand::Register(array),
                ],
                span,
            );
        }
        ValueList::Dense(regs) => {
            let op = if is_super {
                Op::SuperConstruct
            } else {
                Op::New
            };
            cx.emit_variadic(
                op,
                &[Operand::Register(dst), Operand::Register(ctor)],
                &regs,
                span,
            );
        }
    }
    if is_super {
        cx.emit_bind_this(dst, span);
    }
    Ok(dst)
}

#[cfg(test)]
mod tests {
    use crate::{Op, SyntaxSourceKind, compile_script_source};
    use otter_bytecode::opcode_schema::MAX_VARIADIC_REGISTERS;

    #[test]
    fn wide_construction_uses_array_transport() {
        for (count, op) in [
            (MAX_VARIADIC_REGISTERS, Op::New),
            (MAX_VARIADIC_REGISTERS + 1, Op::NewSpread),
        ] {
            let arguments = vec!["0"; count].join(",");
            let source = format!("new C({arguments});");
            let module =
                compile_script_source(&source, SyntaxSourceKind::JavaScript, "wide-new.js")
                    .unwrap();
            crate::context_tests::assert_verified(&module);
            assert!(module.main().code.iter().any(|i| i.op == op));
        }
    }
}
