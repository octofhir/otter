//! Resolve branch destinations and emit cleanup paths during lowering.
//!
//! # Contents
//! - [ControlFlow] tracks named targets separately from active cleanups.
//! - [FunctionContext::emit_abrupt] routes a resolved exit to its next action.
//! - [Cleanup] joins exits across a finally body or iterator close.
//!
//! # Invariants
//! - Labels name the statement they wrap. Only loops accept continue.
//! - A local continue retains the loop's iterator. A break crosses it.
//! - Catch affects tail position and register visibility, never branch routing.
//! - Cleanup code lies outside its own handler and inside enclosing handlers.
//!   Only a throw needs dynamic lookup in the frozen bytecode.
//!
//! # See also
//! - [crate::try_catch] and [crate::iteration] own the cleanup bodies.

use crate::*;
use Operand::{Imm32 as I, Register as R};
use otter_bytecode::ExceptionHandler;

#[derive(Debug, Default)]
pub(crate) struct ControlFlow {
    targets: Vec<Target>,
    cleanups: Vec<Cleanup>,
    pub(crate) catching: bool,
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(crate) enum TargetKind {
    Label,
    Switch,
    Loop,
    ForOf,
}

#[derive(Debug)]
struct Target {
    kind: TargetKind,
    labels: Vec<String>,
    depth: usize,
    breaks: Vec<u32>,
    continues: Vec<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Command {
    Break(usize),
    Continue(usize),
    Return,
}

/// All incoming edges for a given command share a continuation. The
/// value slot holds a returned value or a thrown exception, never both.
#[derive(Debug)]
pub(crate) struct Cleanup {
    pub(crate) value: u16,
    start: u32,
    entry: Entry,
    exits: Vec<(Command, Vec<u32>)>,
}

/// Finally also accepts normal and throw entries. Iterator throws use
/// a separate close mode. One outgoing command needs no dispatch token.
#[derive(Debug, Clone, Copy)]
enum Entry {
    Finally(u16),
    Iterator(Option<u16>),
}

impl FunctionContext {
    pub(crate) fn in_protected_range(&self) -> bool {
        self.control.catching || !self.control.cleanups.is_empty()
    }

    pub(crate) fn enter_target(&mut self, kind: TargetKind, labels: Vec<String>) {
        self.control.targets.push(Target {
            kind,
            labels,
            depth: self.control.cleanups.len(),
            breaks: Vec::new(),
            continues: Vec::new(),
        });
    }

    pub(crate) fn leave_target(&mut self, repeat: Option<u32>) {
        let target = self.control.targets.pop().expect("branch target");
        debug_assert_eq!(self.control.cleanups.len(), target.depth);
        for pc in target.continues {
            self.patch_branch(pc, repeat.expect("continue targets a loop"));
        }
        self.bind_here(target.breaks);
    }

    pub(crate) fn emit_loop_jump(
        &mut self,
        label: Option<&str>,
        repeat: bool,
        span: (u32, u32),
    ) -> Result<(), CompileError> {
        let index = self
            .control
            .targets
            .iter()
            .rposition(|target| {
                if repeat && !matches!(target.kind, TargetKind::Loop | TargetKind::ForOf) {
                    return false;
                }
                match label {
                    Some(name) => target.labels.iter().any(|s| s == name),
                    None => target.kind != TargetKind::Label,
                }
            })
            .ok_or_else(|| CompileError::Unsupported {
                node: format!(
                    "invalid {} target {label:?}",
                    if repeat { "continue" } else { "break" }
                ),
                span,
            })?;
        let command = if repeat {
            Command::Continue(index)
        } else {
            Command::Break(index)
        };
        self.emit_abrupt(command, None, span);
        Ok(())
    }

    pub(crate) fn bind_here(&mut self, jumps: Vec<u32>) {
        for jump in jumps {
            self.patch_branch_to_here(jump);
        }
    }

    /// All exits from a cleanup have already resolved their final target.
    /// Only the innermost crossed cleanup sees the branch at this point.
    pub(crate) fn emit_abrupt(&mut self, command: Command, value: Option<u16>, span: (u32, u32)) {
        let depth = match command {
            Command::Break(index) => self.control.targets[index].depth,
            Command::Continue(index) => {
                let target = &self.control.targets[index];
                target.depth + usize::from(target.kind == TargetKind::ForOf)
            }
            Command::Return => 0,
        };
        if self.control.cleanups.len() > depth {
            let scope = self.control.cleanups.last_mut().expect("crossed cleanup");
            let index = scope
                .exits
                .iter()
                .position(|(known, _)| *known == command)
                .unwrap_or_else(|| {
                    scope.exits.push((command, Vec::new()));
                    scope.exits.len() - 1
                });
            let dst = scope.value;
            let entry = scope.entry;
            if command == Command::Return {
                match value {
                    Some(src) => self.emit_move(dst, src, span),
                    None => self.emit(Op::LoadUndefined, [R(dst)], span),
                }
            }
            if let Entry::Finally(token) = entry {
                self.emit(Op::LoadInt32, [R(token), I(index as i32 + 2)], span);
            }
            let jump = self.emit_branch_placeholder(Op::Jump, None, span);
            self.control.cleanups.last_mut().unwrap().exits[index]
                .1
                .push(jump);
            return;
        }

        match command {
            Command::Return => match value {
                Some(reg) => self.emit(Op::Return, [R(reg)], span),
                None => self.emit(Op::ReturnUndefined, [], span),
            },
            Command::Break(index) | Command::Continue(index) => {
                let jump = self.emit_branch_placeholder(Op::Jump, None, span);
                let target = &mut self.control.targets[index];
                if matches!(command, Command::Break(_)) {
                    target.breaks.push(jump);
                } else {
                    target.continues.push(jump);
                }
            }
        }
    }

    /// Close the innermost range before any enclosing one. A landing may
    /// follow a normal exit jump, so its PC is bound separately.
    pub(crate) fn protect(&mut self, start: u32, exception: u16) -> Option<usize> {
        let end = self.next_pc();
        if start == end {
            return None;
        }
        let index = self.code.handlers.len();
        self.code.handlers.push(ExceptionHandler {
            start,
            end,
            target: end,
            exception,
        });
        Some(index)
    }

    pub(crate) fn patch_handler_to_here(&mut self, index: usize) {
        self.code.handlers[index].target = self.next_pc();
    }

    pub(crate) fn enter_finally(&mut self) {
        let token = self.alloc_scratch();
        self.enter_cleanup(Entry::Finally(token));
    }

    pub(crate) fn enter_iterator_scope(&mut self) {
        self.enter_cleanup(Entry::Iterator(None));
    }

    fn enter_cleanup(&mut self, entry: Entry) {
        let value = self.alloc_scratch();
        self.control.cleanups.push(Cleanup {
            value,
            entry,
            start: self.next_pc(),
            exits: Vec::new(),
        });
    }

    pub(crate) fn leave_cleanup(&mut self) -> (Cleanup, Option<usize>) {
        let scope = self.control.cleanups.pop().expect("protected scope");
        let handler = self.protect(scope.start, scope.value);
        (scope, handler)
    }
}

impl Cleanup {
    pub(crate) fn has_exits(&self) -> bool {
        !self.exits.is_empty()
    }

    /// All commands already carry their selector on entry to finally.
    /// Zero is fallthrough, one is rethrow. Only a multi-exit iterator
    /// still needs to assign selectors before the shared close.
    pub(crate) fn join(
        &mut self,
        cx: &mut FunctionContext,
        landing: Option<usize>,
        span: (u32, u32),
    ) {
        match self.entry {
            Entry::Finally(token) => {
                cx.emit(Op::LoadInt32, [R(token), I(0)], span);
                if let Some(handler) = landing {
                    let skip = cx.emit_branch_placeholder(Op::Jump, None, span);
                    cx.patch_handler_to_here(handler);
                    cx.emit(Op::LoadInt32, [R(token), I(1)], span);
                    cx.patch_branch_to_here(skip);
                }
                for (_, edges) in &mut self.exits {
                    cx.bind_here(std::mem::take(edges));
                }
            }
            Entry::Iterator(_) if self.exits.len() == 1 => {
                cx.bind_here(std::mem::take(&mut self.exits[0].1));
            }
            Entry::Iterator(_) => {
                let token = cx.alloc_scratch();
                self.entry = Entry::Iterator(Some(token));
                let mut entries = Vec::new();
                for (index, (_, edges)) in self.exits.iter_mut().enumerate() {
                    if index != 0 {
                        entries.push(cx.emit_branch_placeholder(Op::Jump, None, span));
                    }
                    cx.bind_here(std::mem::take(edges));
                    cx.emit(Op::LoadInt32, [R(token), I(index as i32 + 2)], span);
                }
                cx.bind_here(entries);
            }
        }
    }

    pub(crate) fn resume(self, cx: &mut FunctionContext, span: (u32, u32)) {
        let (token, normal) = match self.entry {
            Entry::Finally(reg) => (
                Some(reg),
                Some(cx.emit_branch_placeholder(Op::JumpIfFalse, Some(reg), span)),
            ),
            Entry::Iterator(reg) => (reg, None),
        };
        let count = self.exits.len();
        for (index, (command, _)) in self.exits.into_iter().enumerate() {
            let other = if normal.is_some() || index + 1 < count {
                let test = cx.alloc_scratch();
                cx.emit(
                    Op::EqualImm,
                    [
                        R(test),
                        R(token.expect("multiple continuations")),
                        I(index as i32 + 2),
                    ],
                    span,
                );
                let edge = cx.emit_branch_placeholder(Op::JumpIfFalse, Some(test), span);
                cx.reset_scratch(test);
                Some(edge)
            } else {
                None
            };
            cx.emit_abrupt(
                command,
                (command == Command::Return).then_some(self.value),
                span,
            );
            if let Some(other) = other {
                cx.patch_branch_to_here(other);
            }
        }
        if let Some(normal) = normal {
            cx.emit(Op::Throw, [R(self.value)], span);
            cx.patch_branch_to_here(normal);
        }
    }
}
