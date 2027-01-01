//! Source-ordered operands for calls, constructors and array literals.
//!
//! # Contents
//! - [ValueList] emits register spans or ordered lists until array transport is required.
//! - [compile_arguments] consumes call arguments in a single traversal.
//!
//! # Invariants
//! - Only a source spread runs an iterator. Wide lists use the same array
//!   transport without observing Array.prototype or iterating the array.
//! - At the first spread the evaluated prefix becomes the initial array.
//!   The array register stays live. Each later append consumes and frees
//!   its element temporaries before the next expression starts.
//!
//! # See also
//! - [crate::calls] and [crate::expr::object_array].

use crate::expr::compile_operand;
use crate::*;
use otter_bytecode::{opcode_schema::MAX_VARIADIC_REGISTERS, wordcode::RegisterListBuilder};
use oxc_ast::ast::{Argument, SpreadElement};

pub(crate) enum ValueList {
    Dense(RegisterListBuilder),
    Array(u16),
}

impl ValueList {
    pub(crate) fn new(cx: &mut Compiler, count: usize, span: (u32, u32)) -> Self {
        if count <= MAX_VARIADIC_REGISTERS {
            Self::Dense(RegisterListBuilder::default())
        } else {
            Self::Array(emit_array(cx, &RegisterListBuilder::default(), span))
        }
    }

    pub(crate) fn push(&mut self, cx: &mut Compiler, reg: u16, span: (u32, u32)) {
        match self {
            Self::Dense(regs) => regs.push(reg),
            Self::Array(array) => {
                cx.emit(
                    Op::ArrayPush,
                    [Operand::Register(*array), Operand::Register(reg)],
                    span,
                );
                cx.reset_scratch(array.saturating_add(1));
            }
        }
    }

    /// The last positional read must still see the original value if a
    /// later expression writes its binding. Array pushes consume it now.
    pub(crate) fn element(
        &mut self,
        cx: &mut Compiler,
        expr: &Expression<'_>,
        span: (u32, u32),
    ) -> Result<(), CompileError> {
        let until = matches!(self, Self::Dense(_)).then_some(span.1);
        let reg = compile_operand(cx, expr, until, span)?;
        self.push(cx, reg, span);
        Ok(())
    }

    pub(crate) fn spread(
        &mut self,
        cx: &mut Compiler,
        spread: &SpreadElement<'_>,
        span: (u32, u32),
    ) -> Result<(), CompileError> {
        let array = self.materialize(cx, span);
        *self = Self::Array(array);
        let mark = cx.scratch;
        let span = (spread.span.start, spread.span.end);
        let iterable = compile_operand(cx, &spread.argument, None, span)?;
        cx.emit(
            Op::SpreadAppend,
            [Operand::Register(array), Operand::Register(iterable)],
            span,
        );
        cx.reset_scratch(mark);
        Ok(())
    }

    pub(crate) fn materialize(&self, cx: &mut Compiler, span: (u32, u32)) -> u16 {
        match self {
            Self::Dense(regs) => emit_array(cx, regs, span),
            Self::Array(reg) => *reg,
        }
    }
}

pub(crate) fn emit_array(cx: &mut Compiler, regs: &RegisterListBuilder, span: (u32, u32)) -> u16 {
    let dst = cx.alloc_scratch();
    cx.emit_variadic(Op::NewArray, &[Operand::Register(dst)], regs, span);
    dst
}

pub(crate) fn compile_arguments(
    cx: &mut Compiler,
    args: &[Argument<'_>],
    span: (u32, u32),
) -> Result<ValueList, CompileError> {
    let mut list = ValueList::new(cx, args.len(), span);
    for arg in args {
        match arg {
            Argument::SpreadElement(s) => list.spread(cx, s, span)?,
            other => list.element(cx, other.to_expression(), span)?,
        }
    }
    Ok(list)
}
