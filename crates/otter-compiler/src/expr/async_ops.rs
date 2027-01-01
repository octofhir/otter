//! Async control expression lowering.
//!
//! # Contents
//! - [`compile_await`] — lowers await expressions.
//! - [`compile_yield`] — lowers yield expressions.
//! - [delegate] selects the resume method and emits one call and result check.
//!
//! # Invariants
//! - Delegation validates the iterator result before reading done or value.
//!
//! # See also
//! - [`super`] — expression dispatch and shared helpers.

use crate::*;
use Operand::{ConstIndex as K, Imm32 as I, Register as R};
use oxc_ast::ast::{AwaitExpression, YieldExpression};

pub(crate) fn compile_await(
    cx: &mut Compiler,
    a: &AwaitExpression<'_>,
    span: (u32, u32),
) -> Result<u16, CompileError> {
    let _ = span;
    let span = (a.span.start, a.span.end);
    let src = compile_expr(cx, &a.argument, span)?;
    let dst = cx.alloc_scratch();
    cx.emit(
        Op::Await,
        [Operand::Register(dst), Operand::Register(src)],
        span,
    );
    Ok(dst)
}

pub(crate) fn compile_yield(
    cx: &mut Compiler,
    y: &YieldExpression<'_>,
    span: (u32, u32),
) -> Result<u16, CompileError> {
    let _ = span;
    let span = (y.span.start, y.span.end);
    if y.delegate {
        let arg = y
            .argument
            .as_ref()
            .ok_or_else(|| CompileError::Unsupported {
                node: "yield*: missing argument".into(),
                span,
            })?;
        let source = compile_expr(cx, arg, span)?;
        return Ok(delegate(cx, source, span));
    }
    let src = match &y.argument {
        Some(arg) => compile_expr(cx, arg, span)?,
        None => {
            let r = cx.alloc_scratch();
            cx.emit(Op::LoadUndefined, [Operand::Register(r)], span);
            r
        }
    };
    // §27.5.3.7 GeneratorYield — the resume kind decides how the yield
    // completes: `next` with the sent value, `throw` by throwing it, and
    // `return` by returning it through every enclosing finally block and
    // open iterator. An async generator's runtime awaits a returned value
    // before it resumes the body (§27.6.3.5.1).
    let kind = cx.alloc_scratch();
    let dst = cx.alloc_scratch();
    cx.emit(
        Op::Yield,
        [
            Operand::Register(kind),
            Operand::Register(dst),
            Operand::Register(src),
        ],
        span,
    );
    let resumed = cx.emit_branch_placeholder(Op::JumpIfFalse, Some(kind), span);
    let is_throw = cx.alloc_scratch();
    cx.emit(
        Op::EqualImm,
        [
            Operand::Register(is_throw),
            Operand::Register(kind),
            Operand::Imm32(1),
        ],
        span,
    );
    let returned = cx.emit_branch_placeholder(Op::JumpIfFalse, Some(is_throw), span);
    cx.emit(Op::Throw, [Operand::Register(dst)], span);
    cx.patch_branch_to_here(returned);
    cx.emit_abrupt(crate::control::Command::Return, Some(dst), span);
    cx.patch_branch_to_here(resumed);
    Ok(dst)
}

/// Delegation exposes a synchronous iterator result verbatim and forwards
/// next, throw and return. A normal GetIterator record hides those methods,
/// so a sync delegate keeps the raw object and the generic close cursor.
fn delegate(cx: &mut Compiler, source: u16, span: (u32, u32)) -> u16 {
    let is_async = cx.is_async_generator;
    let iterator = if is_async {
        cx.open_iterator(source, true, span)
    } else {
        let record = cx.alloc_scratch_pair();
        let mark = cx.scratch;
        let symbol = cx.alloc_scratch();
        cx.emit(
            Op::SymbolLoad,
            [R(symbol), otter_bytecode::WellKnown::Iterator.operand()],
            span,
        );
        let method = cx.alloc_scratch();
        MemberReference::Public(source, MemberKey::Computed(symbol)).load(cx, method, span);
        cx.emit(
            Op::CallWithThis,
            [R(record), R(method), R(source), K(0)],
            span,
        );
        cx.emit(Op::CheckIteratorResult, [R(record)], span);
        cx.emit(Op::LoadUndefined, [R(record.saturating_add(1))], span);
        cx.reset_scratch(mark);
        record
    };

    let next = cx.alloc_scratch();
    cx.emit_load_property(next, iterator, "next", span);
    let kind = cx.alloc_scratch();
    let received = cx.alloc_scratch();
    cx.emit(Op::LoadInt32, [R(kind), I(0)], span);
    cx.emit(Op::LoadUndefined, [R(received)], span);
    let method = cx.alloc_scratch();
    let result = cx.alloc_scratch();
    let flag = cx.alloc_scratch();

    // The initial step and all normal resumes use the captured next.
    // Abrupt resumes resolve their own method at the point of resumption.
    let top = cx.next_pc();
    let abrupt = cx.emit_branch_placeholder(Op::JumpIfTrue, Some(kind), span);
    cx.emit_move(method, next, span);
    let normal = cx.emit_branch_placeholder(Op::Jump, None, span);
    cx.patch_branch_to_here(abrupt);
    cx.emit(Op::EqualImm, [R(flag), R(kind), I(1)], span);
    let returning = cx.emit_branch_placeholder(Op::JumpIfFalse, Some(flag), span);
    cx.emit_load_property(method, iterator, "throw", span);
    let missing_throw = cx.emit_branch_placeholder(Op::JumpIfNullish, Some(method), span);
    let throwing = cx.emit_branch_placeholder(Op::Jump, None, span);
    cx.patch_branch_to_here(missing_throw);
    if is_async {
        crate::iteration::emit_async_iterator_close(cx, iterator, true, span);
    } else {
        cx.emit_iterator_close(iterator, otter_bytecode::IteratorCloseMode::Normal, span);
    }
    cx.emit_throw_error(
        otter_bytecode::ErrorKind::TypeError,
        "The iterator does not provide a 'throw' method",
        span,
    );

    cx.patch_branch_to_here(returning);
    cx.emit_load_property(method, iterator, "return", span);
    let missing_return = cx.emit_branch_placeholder(Op::JumpIfNullish, Some(method), span);
    let with_return = cx.emit_branch_placeholder(Op::Jump, None, span);
    cx.patch_branch_to_here(missing_return);
    // An absent async return awaits the received value a second time.
    if is_async {
        cx.emit(Op::Await, [R(received), R(received)], span);
    }
    cx.emit_abrupt(crate::control::Command::Return, Some(received), span);

    for branch in [normal, throwing, with_return] {
        cx.patch_branch_to_here(branch);
    }
    cx.emit(
        Op::CallWithThis,
        [R(result), R(method), R(iterator), K(1), R(received)],
        span,
    );
    let done = cx.branch_on_iterator_done(result, flag, is_async, span);
    let suspend = if is_async {
        cx.emit_load_property(flag, result, "value", span);
        flag
    } else {
        result
    };
    cx.emit(Op::YieldDelegate, [R(kind), R(received), R(suspend)], span);
    let resume = cx.emit_branch_placeholder(Op::Jump, None, span);
    cx.patch_branch(resume, top);

    cx.patch_branch_to_here(done);
    cx.emit_load_property(received, result, "value", span);
    cx.emit(Op::EqualImm, [R(flag), R(kind), I(2)], span);
    let complete = cx.emit_branch_placeholder(Op::JumpIfFalse, Some(flag), span);
    cx.emit_abrupt(crate::control::Command::Return, Some(received), span);
    cx.patch_branch_to_here(complete);
    received
}
