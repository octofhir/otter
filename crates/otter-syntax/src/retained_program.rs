//! An unchanged OXC parse over one retained source owner.
//!
//! # Contents
//! - `ProgramStorage` keeps AST storage and exact source alive together.
//!
//! # Invariants
//! The AST can borrow only its own source and arena. Clients see a borrow of
//! that AST and never pass it to the VM. A parse requiring compatibility
//! recovery belongs to the normal parser entry and is not retained here.
//!
//! # See also
//! - `super::with_program_goal` for the ordinary borrowed syntax pipeline.

use otter_resource::SharedSource;
use oxc_ast::ast::Program;

use crate::{SourceGoal, SourceKind, parser_arena::ParserArena};

/// A retained source and an exclusive parser arena. The compiler chooses
/// which nodes it needs for subsequent lowering within this lifetime.
pub struct ProgramStorage {
    source: SharedSource,
    arena: ParserArena,
}

impl ProgramStorage {
    /// Reserve an arena for one unchanged source.
    #[must_use]
    pub fn new(source: SharedSource) -> Self {
        Self {
            source,
            arena: ParserArena::acquire(),
        }
    }

    /// Parse without source rewriting. The ordinary syntax entry owns
    /// diagnostics and recovery if the unmodified input cannot be parsed.
    #[must_use]
    pub fn parse(&self, kind: SourceKind, goal: SourceGoal) -> Option<Program<'_>> {
        let parsed = crate::parse_once(&self.arena, &self.source, kind.to_oxc_with_goal(goal));
        parsed.diagnostics.is_empty().then_some(parsed.program)
    }

    /// Bytes reserved by the retained AST arena.
    #[must_use]
    pub fn arena_capacity(&self) -> usize {
        self.arena.capacity()
    }

    /// True only for this exact source allocation and range.
    #[must_use]
    pub fn owns(&self, text: &str) -> bool {
        std::ptr::eq(self.source.as_ref(), text)
    }
}
