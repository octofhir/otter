//! Constructor invocation for new expressions and explicit super calls.
//!
//! # Contents
//! - [compile_new] evaluates an ordinary constructor and arguments.
//! - [compile_super_call] owns every derived constructor call and binding.
//!
//! # Invariants
//! - GetSuperConstructor precedes argument evaluation. Only a successful
//!   super construct binds the derived receiver, including its context slot.
//! - Instance elements run once, immediately after binding, before any
//!   enclosing expression resumes. A failed bind skips initialization.
//!
//! # See also
//! - [crate::class] supplies the live parent and [crate::value_list] the arguments.

use crate::value_list::{ValueList, compile_arguments};
use crate::*;
use oxc_ast::ast::Argument;

pub(crate) fn compile_new(
    cx: &mut Compiler,
    callee: &Expression<'_>,
    arguments: &[Argument<'_>],
    span: (u32, u32),
) -> Result<u16, CompileError> {
    let mark = cx.scratch;
    let ctor = super::compile_operand(cx, callee, Some(span.1), span)?;
    let args = compile_arguments(cx, arguments, span)?;
    cx.reset_scratch(mark);
    Ok(emit_construct(cx, ctor, args, false, span))
}

/// §13.3.7.1. A missing argument list denotes the default derived
/// constructor. It forwards actuals without observing @@iterator.
pub(crate) fn compile_super_call(
    cx: &mut Compiler,
    arguments: Option<&[Argument<'_>]>,
    span: (u32, u32),
) -> Result<u16, CompileError> {
    let mark = cx.scratch;
    let ctor = cx.alloc_scratch();
    let class = class::emit_super_constructor(cx, ctor, span)?;
    let args = match arguments {
        Some(arguments) => compile_arguments(cx, arguments, span)?,
        None => {
            let reg = cx.alloc_scratch();
            cx.emit(Op::CollectRest, [Operand::Register(reg)], span);
            ValueList::Array(reg)
        }
    };
    cx.reset_scratch(mark);
    let result = emit_construct(cx, ctor, args, true, span);
    cx.emit_bind_this(result, span);
    class::initialize_instance(cx, &class, Some(result), span);
    Ok(result)
}

fn emit_construct(
    cx: &mut Compiler,
    ctor: u16,
    args: ValueList,
    is_super: bool,
    span: (u32, u32),
) -> u16 {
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
    dst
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
