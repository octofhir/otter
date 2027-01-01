//! Iterator records and exits shared by loops and binding patterns.
//!
//! # Contents
//! - [FunctionContext::open_iterator] reserves the async handle or sync record.
//! - [FunctionContext::finish_iterator_scope] emits close and completion paths.
//!
//! # Invariants
//! - Returning and throwing use one mutually exclusive completion register.
//! - The protected body excludes the close itself. On an incoming throw,
//!   a failing return method cannot replace the original exception.
//!
//! # See also
//! - [crate::control] routes commands through pending iterator scopes.

use crate::control::{Command, ControlScope, IteratorExit, IteratorScope};
use crate::*;
use otter_bytecode::IteratorCloseMode;

impl FunctionContext {
    pub(crate) fn open_iterator(&mut self, source: u16, is_async: bool, span: (u32, u32)) -> u16 {
        let (op, record) = if is_async {
            (Op::GetAsyncIterator, self.alloc_scratch())
        } else {
            (Op::GetIterator, self.alloc_scratch_pair())
        };
        self.emit(
            op,
            [Operand::Register(record), Operand::Register(source)],
            span,
        );
        record
    }

    /// Await when required, then validate before accessing done. The caller
    /// selects whether to forward the whole record or read its value.
    pub(crate) fn branch_on_iterator_done(
        &mut self,
        result: u16,
        done: u16,
        awaited: bool,
        span: (u32, u32),
    ) -> u32 {
        if awaited {
            self.emit(
                Op::Await,
                [Operand::Register(result), Operand::Register(result)],
                span,
            );
        }
        self.emit(Op::CheckIteratorResult, [Operand::Register(result)], span);
        self.emit_load_property(done, result, "done", span);
        self.emit_branch_placeholder(Op::JumpIfTrue, Some(done), span)
    }

    pub(crate) fn emit_iterator_next(
        &mut self,
        iterator: u16,
        value: u16,
        done: u16,
        span: (u32, u32),
    ) {
        self.emit(
            Op::IteratorNext,
            [
                Operand::Register(value),
                Operand::Register(done),
                Operand::Register(iterator),
            ],
            span,
        );
    }

    pub(crate) fn emit_iterator_close(
        &mut self,
        iterator: u16,
        mode: otter_bytecode::IteratorCloseMode,
        span: (u32, u32),
    ) {
        self.emit(
            Op::IteratorClose,
            [Operand::Register(iterator), Operand::Imm32(mode as i32)],
            span,
        );
    }

    /// Open an iterator scope for `iterator`; abrupt completions crossing it
    /// close the iterator first.
    pub(crate) fn enter_iterator_scope(&mut self, iterator: u16, is_async: bool) {
        let value = self.alloc_scratch();
        self.control.push(ControlScope::Iterator(IteratorScope {
            iterator,
            is_async,
            value,
            exits: Vec::new(),
        }));
    }

    pub(crate) fn finish_iterator_scope(
        &mut self,
        start: u32,
        exit: IteratorExit,
        span: (u32, u32),
    ) {
        let Some(ControlScope::Iterator(scope)) = self.control.pop() else {
            unreachable!("missing iterator scope")
        };
        let landing = self.protect(start, scope.value);
        let after = match exit {
            IteratorExit::Loop => None,
            IteratorExit::Pattern { done } => {
                if let Some(done) = done {
                    let skip = self.emit_branch_placeholder(Op::JumpIfTrue, Some(done), span);
                    self.emit_iterator_close(scope.iterator, IteratorCloseMode::Normal, span);
                    self.patch_branch_to_here(skip);
                }
                Some(self.emit_branch_placeholder(Op::Jump, None, span))
            }
        };
        if let Some(landing) = landing {
            self.patch_handler_to_here(landing);
            if scope.is_async {
                let ignored = self.alloc_scratch();
                let start = self.next_pc();
                emit_async_iterator_close(self, scope.iterator, false, span);
                // Both the successful and rejected return resume the original throw.
                self.protect(start, ignored);
            } else {
                self.emit_iterator_close(scope.iterator, IteratorCloseMode::Throw, span);
            }
            self.emit(Op::Throw, [Operand::Register(scope.value)], span);
        }
        for (command, jumps) in scope.exits {
            for jump in jumps {
                self.patch_branch_to_here(jump);
            }
            if scope.is_async {
                emit_async_iterator_close(self, scope.iterator, true, span);
            } else {
                self.emit_iterator_close(scope.iterator, IteratorCloseMode::Normal, span);
            }
            self.emit_abrupt(
                command,
                (command == Command::Return).then_some(scope.value),
                span,
            );
        }
        if let Some(after) = after {
            self.patch_branch_to_here(after);
        }
    }
}

/// §7.4.11 AsyncIteratorClose — call the iterator's `return` and await its
/// result. `check_result` requires that result to be an Object, which the spec
/// asks for only when there is no throw completion already in flight.
pub(crate) fn emit_async_iterator_close(
    cx: &mut FunctionContext,
    iter_reg: u16,
    check_result: bool,
    span: (u32, u32),
) {
    let mark = cx.scratch;
    let result_reg = cx.alloc_scratch();
    let called_reg = cx.alloc_scratch();

    cx.emit(
        Op::AsyncIteratorReturn,
        [
            Operand::Register(result_reg),
            Operand::Register(called_reg),
            Operand::Register(iter_reg),
        ],
        span,
    );
    let skip = cx.emit_branch_placeholder(Op::JumpIfFalse, Some(called_reg), span);
    cx.emit(
        Op::Await,
        [Operand::Register(result_reg), Operand::Register(result_reg)],
        span,
    );
    if check_result {
        cx.emit(
            Op::CheckIteratorResult,
            [Operand::Register(result_reg)],
            span,
        );
    }
    cx.patch_branch_to_here(skip);
    cx.reset_scratch(mark);
}
