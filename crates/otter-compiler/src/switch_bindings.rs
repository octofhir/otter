//! Checked storage for lexical bindings shared by switch clauses.
//!
//! # Contents
//! - Cross-clause reference proof over the existing AST capture index.
//! - Names whose initialization can be bypassed by selector entry.
//!
//! # Invariants
//! A clause-private binding may remain a register: execution reaches its
//! initializer before every later read in that clause. A binding referenced
//! from another clause uses the canonical hole-bearing context slot. Nested or
//! shadowed references can only make this proof more conservative.
//!
//! # See also
//! - `capture` owns the sorted AST reference positions.
//! - `hoist` chooses storage at lexical-scope birth.
//! - `scope` owns checked loads and stores.

use crate::HashSet;

use oxc_ast::ast::SwitchCase;

use crate::{capture::CaptureFacts, hoist::Declarations};

/// Collect each clause once. Only its newly appended declarations need
/// checking against references in the other clauses.
pub(crate) fn declarations<'s, 'a>(
    capture: &CaptureFacts,
    cases: &'s [SwitchCase<'a>],
) -> (Declarations<'s, 'a>, HashSet<String>) {
    let mut checked = HashSet::default();
    let mut declarations = Declarations::default();
    for (declaration_case, case) in cases.iter().enumerate() {
        let start = declarations.lexicals.len();
        declarations.block(&case.consequent);
        for (name, _) in &declarations.lexicals[start..] {
            if cases.iter().enumerate().any(|(index, other)| {
                index != declaration_case
                    && capture.references_in_range(name, (other.span.start, other.span.end))
            }) {
                checked.insert(name.clone());
            }
        }
    }
    (declarations, checked)
}
