//! Bind a function's exceptional edges to shared normal-flow coordinates.
//!
//! # Contents
//! - [ExceptionTable] retains ordered handlers and extends normal starts only when needed.
//! - [CodeBlockControlFlowView] exposes both sets of edges to execution consumers.
//!
//! # Invariants
//! Identical instruction bodies may have different handlers. The first
//! covering entry wins. Handler targets start blocks but never add loops.
//! A function without handlers needs no additional allocation.
//!
//! # See also
//! [super::FunctionCode] owns the normal block and loop tables.

#![forbid(unsafe_code)]
use super::{FunctionCode, storage::reserve_words};
use crate::ExceptionHandler;
use otter_resource::{ResourceError, ResourceLease};

/// Function-specific completion of the shared normal-flow tables.
#[derive(Debug)]
pub struct ExceptionTable {
    handlers: Box<[ExceptionHandler]>,
    starts: Box<[u32]>,
}

impl ExceptionTable {
    /// Upper bound admitted by the executable owner before binding.
    #[must_use]
    pub fn storage_bytes(code: &FunctionCode, handlers: &[ExceptionHandler]) -> u64 {
        if handlers.is_empty() {
            return 0;
        }
        (size_of_val(handlers) as u64)
            .saturating_add((code.block_starts().len() as u64 + handlers.len() as u64) * 4)
    }

    /// Bind the verified handlers without reading instructions.
    ///
    /// # Errors
    /// Returns the executable owner's allocation or lease refusal.
    pub fn new(
        code: &FunctionCode,
        handlers: &[ExceptionHandler],
        lease: &mut ResourceLease,
    ) -> Result<Self, ResourceError> {
        let mut entries = reserve_words(handlers.len(), Some(lease))?;
        entries.extend_from_slice(handlers);
        let normal = code.block_starts();
        let mut starts = Vec::new();
        for handler in handlers {
            if normal.binary_search(&handler.target).is_err() {
                if starts.is_empty() {
                    starts = reserve_words(normal.len() + handlers.len(), Some(lease))?;
                    starts.extend_from_slice(normal);
                }
                starts.push(handler.target);
            }
        }
        starts.sort_unstable();
        starts.dedup();
        Ok(Self {
            handlers: entries.into_boxed_slice(),
            starts: starts.into_boxed_slice(),
        })
    }

    /// Final heap charge after eliminating redundant starts.
    #[must_use]
    pub fn retained_bytes(&self) -> u64 {
        (size_of_val(&*self.handlers) + size_of_val(&*self.starts)) as u64
    }

    /// View for the body whose handler table was bound on entry.
    #[must_use]
    pub fn view<'a>(&'a self, code: &'a FunctionCode) -> CodeBlockControlFlowView<'a> {
        CodeBlockControlFlowView { code, table: self }
    }
}

/// Borrowed access to one CodeBlock's immutable logical control-flow tables.
#[derive(Debug, Clone, Copy)]
pub struct CodeBlockControlFlowView<'a> {
    code: &'a FunctionCode,
    table: &'a ExceptionTable,
}

impl<'a> CodeBlockControlFlowView<'a> {
    /// Sorted logical PCs beginning basic blocks in this function.
    #[must_use]
    pub fn block_starts(self) -> &'a [u32] {
        if self.table.starts.is_empty() {
            self.code.block_starts()
        } else {
            &self.table.starts
        }
    }

    /// Sorted logical PCs targeted by backwards normal-flow edges.
    #[must_use]
    pub fn loop_headers(self) -> &'a [u32] {
        self.code.loop_headers()
    }

    /// Last logical backedge PC for `header_pc`.
    #[must_use]
    pub fn loop_latch(self, header_pc: u32) -> Option<u32> {
        self.code.loop_latch(header_pc)
    }

    /// The function's exception handlers, innermost first.
    pub fn handlers(self) -> impl ExactSizeIterator<Item = ExceptionHandler> + 'a {
        self.table.handlers.iter().copied()
    }

    /// Whether any instruction can have a local exception target.
    #[must_use]
    pub fn has_handlers(self) -> bool {
        !self.table.handlers.is_empty()
    }

    /// The handler a throw by the instruction at `pc` lands in.
    #[must_use]
    pub fn handler_at(self, pc: u32) -> Option<ExceptionHandler> {
        self.handlers().find(|handler| handler.covers(pc))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FunctionCodeBuilder, Op, Operand};
    fn cfg(code: &FunctionCode, handlers: &[ExceptionHandler]) -> ExceptionTable {
        let mut lease = otter_resource::ResourceAccount::default()
            .reserve_exact(
                otter_resource::ResourceClass::SourceModuleBytes,
                ExceptionTable::storage_bytes(code, handlers),
            )
            .unwrap();
        ExceptionTable::new(code, handlers, &mut lease).unwrap()
    }
    #[test]
    fn protected_loop_keeps_backedges_and_handler_register_disjoint() {
        let mut builder = FunctionCodeBuilder::new();
        builder.push(Op::LoadUndefined, &[Operand::Register(0)]);
        builder.push(Op::JumpIfFalse, &[Operand::Imm32(-2), Operand::Register(0)]);
        builder.push(Op::ReturnUndefined, &[]);
        let handler = ExceptionHandler {
            start: 0,
            end: 2,
            target: 2,
            exception: u16::MAX,
        };
        let body = builder.finish();
        let flow = cfg(&body, &[handler]);
        let view = flow.view(&body);
        assert!(view.has_handlers());
        assert!(view.handlers().eq([handler]));
        assert_eq!(view.block_starts(), &[0, 2]);
        assert_eq!(view.loop_headers(), &[0]);
        assert_eq!(view.loop_latch(0), Some(1));
        assert_eq!(view.handler_at(1), Some(handler));
        assert_eq!(view.handler_at(2), None);
    }

    #[test]
    fn innermost_covering_handler_wins_and_targets_start_blocks() {
        let mut builder = FunctionCodeBuilder::new();
        builder.push(Op::LoadUndefined, &[Operand::Register(0)]);
        builder.push(Op::LoadUndefined, &[Operand::Register(0)]);
        builder.push(Op::ReturnUndefined, &[]);
        builder.push(Op::ReturnUndefined, &[]);
        builder.push(Op::ReturnUndefined, &[]);
        let inner = ExceptionHandler {
            start: 1,
            end: 2,
            target: 3,
            exception: 0,
        };
        let outer = ExceptionHandler {
            start: 0,
            end: 3,
            target: 4,
            exception: 1,
        };
        let body = builder.finish();
        let table = cfg(&body, &[inner, outer]);
        let cfg = table.view(&body);
        assert!(cfg.handlers().eq([inner, outer]));
        assert_eq!(cfg.handler_at(0), Some(outer));
        assert_eq!(cfg.handler_at(1), Some(inner));
        assert_eq!(cfg.handler_at(2), Some(outer));
        assert_eq!(cfg.handler_at(3), None);
        assert_eq!(cfg.block_starts(), &[0, 3, 4]);
    }
}
