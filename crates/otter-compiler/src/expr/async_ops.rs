//! Async control expression lowering.
//!
//! # Contents
//! - [`compile_await`] — lowers await expressions.
//! - [`compile_yield`] — lowers yield expressions.
//!
//! # Invariants
//! - Delegation validates the iterator result before reading done or value.
//!
//! # See also
//! - [`super`] — expression dispatch and shared helpers.

use crate::*;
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
    // §27.5.3.7 `yield*` — sync generators lower the full
    // delegation state machine (resume values thread into
    // `next(v)`, `.throw()` / `.return()` forward to the inner
    // iterator, inner results surface verbatim). Async generators
    // keep the simpler await-pump below.
    // <https://tc39.es/ecma262/#sec-generator-function-definitions-runtime-semantics-evaluation>
    if y.delegate {
        let arg = match &y.argument {
            Some(a) => a,
            None => {
                return Err(CompileError::Unsupported {
                    node: "yield*: missing argument".to_string(),
                    span,
                });
            }
        };
        let arg_reg = compile_expr(cx, arg, span)?;
        // §27.5.3.7 sync `yield*` — full delegation state machine.
        // The resume kind code (0 = next, 1 = throw, 2 = return) is
        // delivered by `Op::YieldDelegate` so abrupt resumes forward
        // to the inner iterator's `throw` / `return` method instead
        // of unwinding the generator body. The inner iterator result
        // object surfaces from the outer `.next()` verbatim.
        // §7.4.3 GetIterator — resolve the RAW iterator object via
        // GetMethod(obj, @@iterator) + Call, instead of
        // `Op::GetIterator` (whose internal IteratorState wrapper
        // hides the iterator's own `next` / `throw` / `return`
        // methods from the delegation loop).
        let is_async = cx.is_async_generator;
        // §27.6.3.9 — an async `yield*` resolves its operand through
        // GetIterator(value, async), which wraps a synchronous iterable in
        // the async-from-sync adapter. A sync `yield*` reads `@@iterator`
        // itself rather than through `Op::GetIterator`, whose internal
        // record hides the iterator's own `next` / `throw` / `return` from
        // the delegation loop. The raw iterator still takes an iterator
        // record's register pair, with `undefined` as its cursor, since the
        // missing-`throw` path closes it through `Op::IteratorClose`.
        let iter_reg = cx.alloc_scratch_pair();
        if is_async {
            cx.emit(
                Op::GetAsyncIterator,
                [Operand::Register(iter_reg), Operand::Register(arg_reg)],
                span,
            );
        } else {
            let iter_sym = cx.alloc_scratch();
            cx.emit(
                Op::SymbolLoad,
                [
                    Operand::Register(iter_sym),
                    otter_bytecode::WellKnown::Iterator.operand(),
                ],
                span,
            );
            let iter_method = cx.alloc_scratch();
            MemberReference::Public(arg_reg, MemberKey::Computed(iter_sym)).load(
                cx,
                iter_method,
                span,
            );
            let no_iter = cx.emit_branch_placeholder(Op::JumpIfNullish, Some(iter_method), span);
            let have_iter = cx.emit_branch_placeholder(Op::Jump, None, span);
            cx.patch_branch_to_here(no_iter);
            cx.emit_throw_error(
                otter_bytecode::ErrorKind::TypeError,
                "yield* argument is not iterable",
                span,
            );
            cx.patch_branch_to_here(have_iter);
            cx.emit(
                Op::CallWithThis,
                [
                    Operand::Register(iter_reg),
                    Operand::Register(iter_method),
                    Operand::Register(arg_reg),
                    Operand::ConstIndex(0),
                ],
                span,
            );
        }
        cx.emit(Op::LoadUndefined, [Operand::Register(iter_reg + 1)], span);
        // §7.4.3 GetIterator step 3 — the `next` method is read once
        // and cached in the iterator record.
        let next_m = cx.alloc_scratch();
        cx.emit_load_property(next_m, iter_reg, "next", span);
        let kind_reg = cx.alloc_scratch();
        cx.emit(
            Op::LoadInt32,
            [Operand::Register(kind_reg), Operand::Imm32(0)],
            span,
        );
        let recv_reg = cx.alloc_scratch();
        cx.emit(Op::LoadUndefined, [Operand::Register(recv_reg)], span);
        let inner_reg = cx.alloc_scratch();

        let loop_top = cx.next_pc();
        // Dispatch on the resume kind.
        let one_reg = cx.alloc_scratch();
        cx.emit(
            Op::LoadInt32,
            [Operand::Register(one_reg), Operand::Imm32(1)],
            span,
        );
        let is_throw = cx.alloc_scratch();
        cx.emit(
            Op::Equal,
            [
                Operand::Register(is_throw),
                Operand::Register(kind_reg),
                Operand::Register(one_reg),
            ],
            span,
        );
        let to_throw = cx.emit_branch_placeholder(Op::JumpIfTrue, Some(is_throw), span);
        let two_reg = cx.alloc_scratch();
        cx.emit(
            Op::LoadInt32,
            [Operand::Register(two_reg), Operand::Imm32(2)],
            span,
        );
        let is_return = cx.alloc_scratch();
        cx.emit(
            Op::Equal,
            [
                Operand::Register(is_return),
                Operand::Register(kind_reg),
                Operand::Register(two_reg),
            ],
            span,
        );
        let to_return = cx.emit_branch_placeholder(Op::JumpIfTrue, Some(is_return), span);
        // kind == next: innerResult = Call(nextMethod, iterator, «received»).
        cx.emit(
            Op::CallWithThis,
            [
                Operand::Register(inner_reg),
                Operand::Register(next_m),
                Operand::Register(iter_reg),
                Operand::ConstIndex(1),
                Operand::Register(recv_reg),
            ],
            span,
        );
        if is_async {
            // §27.6.3.9 — `innerResult` is awaited before its shape is
            // checked, so a sync iterator's promise-valued step and an async
            // iterator's promised record are both settled by here.
            cx.emit(
                Op::Await,
                [Operand::Register(inner_reg), Operand::Register(inner_reg)],
                span,
            );
        }
        let next_to_check = cx.emit_branch_placeholder(Op::Jump, None, span);

        // kind == throw (§27.5.3.7 step 7.b).
        cx.patch_branch_to_here(to_throw);
        let throw_m = cx.alloc_scratch();
        cx.emit_load_property(throw_m, iter_reg, "throw", span);
        let throw_absent = cx.emit_branch_placeholder(Op::JumpIfNullish, Some(throw_m), span);
        cx.emit(
            Op::CallWithThis,
            [
                Operand::Register(inner_reg),
                Operand::Register(throw_m),
                Operand::Register(iter_reg),
                Operand::ConstIndex(1),
                Operand::Register(recv_reg),
            ],
            span,
        );
        if is_async {
            // §27.6.3.9 — `innerResult` is awaited before its shape is
            // checked, so a sync iterator's promise-valued step and an async
            // iterator's promised record are both settled by here.
            cx.emit(
                Op::Await,
                [Operand::Register(inner_reg), Operand::Register(inner_reg)],
                span,
            );
        }
        let throw_to_check = cx.emit_branch_placeholder(Op::Jump, None, span);
        // No `throw` method: close the inner iterator, then raise
        // TypeError (protocol violation).
        cx.patch_branch_to_here(throw_absent);
        cx.emit_iterator_close(iter_reg, otter_bytecode::IteratorCloseMode::Normal, span);
        cx.emit_throw_error(
            otter_bytecode::ErrorKind::TypeError,
            "The iterator does not provide a 'throw' method",
            span,
        );

        // kind == return (§27.5.3.7 step 7.c).
        cx.patch_branch_to_here(to_return);
        let return_m = cx.alloc_scratch();
        cx.emit_load_property(return_m, iter_reg, "return", span);
        let return_absent = cx.emit_branch_placeholder(Op::JumpIfNullish, Some(return_m), span);
        cx.emit(
            Op::CallWithThis,
            [
                Operand::Register(inner_reg),
                Operand::Register(return_m),
                Operand::Register(iter_reg),
                Operand::ConstIndex(1),
                Operand::Register(recv_reg),
            ],
            span,
        );
        if is_async {
            // §27.6.3.9 — `innerResult` is awaited before its shape is
            // checked, so a sync iterator's promise-valued step and an async
            // iterator's promised record are both settled by here.
            cx.emit(
                Op::Await,
                [Operand::Register(inner_reg), Operand::Register(inner_reg)],
                span,
            );
        }
        let return_to_check = cx.emit_branch_placeholder(Op::Jump, None, span);
        // No `return` method: GeneratorReturn(received.value). §27.6.3.8
        // step 7.c.iii.1 — the async form awaits the received value AGAIN
        // before the return completion propagates (its `then` getter is
        // observably read a second time).
        cx.patch_branch_to_here(return_absent);
        if is_async {
            cx.emit(
                Op::Await,
                [Operand::Register(recv_reg), Operand::Register(recv_reg)],
                span,
            );
        }
        cx.emit_abrupt(crate::control::Command::Return, Some(recv_reg), span);

        // Common: innerResult must be an Object.
        cx.patch_branch_to_here(next_to_check);
        cx.patch_branch_to_here(throw_to_check);
        cx.patch_branch_to_here(return_to_check);
        let invalid = super::branch_if_non_object(cx, inner_reg, false, span);
        let valid = cx.emit_branch_placeholder(Op::Jump, None, span);
        for exit in invalid {
            cx.patch_branch_to_here(exit);
        }
        cx.emit_throw_error(
            otter_bytecode::ErrorKind::TypeError,
            "Iterator result is not an object",
            span,
        );
        cx.patch_branch_to_here(valid);

        let done_reg = cx.alloc_scratch();
        cx.emit_load_property(done_reg, inner_reg, "done", span);
        let exit_jmp = cx.emit_branch_placeholder(Op::JumpIfTrue, Some(done_reg), span);
        // A sync delegation surfaces the inner result record verbatim; an
        // async one hands out the value, which is what its consumer's
        // `{value, done}` is built from.
        let suspend_reg = if is_async {
            let value_reg = cx.alloc_scratch();
            cx.emit_load_property(value_reg, inner_reg, "value", span);
            value_reg
        } else {
            inner_reg
        };
        cx.emit(
            Op::YieldDelegate,
            [
                Operand::Register(kind_reg),
                Operand::Register(recv_reg),
                Operand::Register(suspend_reg),
            ],
            span,
        );
        let back_jmp = cx.emit_branch_placeholder(Op::Jump, None, span);
        cx.patch_branch(back_jmp, loop_top);

        // Done: value = innerResult.value. A `return` resume
        // completes the generator with that value; `next` / `throw`
        // complete the yield* expression normally.
        cx.patch_branch_to_here(exit_jmp);
        let dst = cx.alloc_scratch();
        cx.emit_load_property(dst, inner_reg, "value", span);
        let final_two = cx.alloc_scratch();
        cx.emit(
            Op::LoadInt32,
            [Operand::Register(final_two), Operand::Imm32(2)],
            span,
        );
        let final_is_return = cx.alloc_scratch();
        cx.emit(
            Op::Equal,
            [
                Operand::Register(final_is_return),
                Operand::Register(kind_reg),
                Operand::Register(final_two),
            ],
            span,
        );
        let not_return = cx.emit_branch_placeholder(Op::JumpIfFalse, Some(final_is_return), span);
        cx.emit_abrupt(crate::control::Command::Return, Some(dst), span);
        cx.patch_branch_to_here(not_return);
        return Ok(dst);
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
