//! Collapse identical branches of a dispatch on one integer local.
//!
//! # Contents
//! - Prove that adjacent equality cases cover a contiguous interval.
//!
//! # Invariants
//! - The admitted test reads only one local through its integer coercion.
//! - Every covered branch has identical validated source statements.
//! - The first unmatched alternate retains its original evaluation order.
//!
//! # See also
//! - [`super::FunctionTranslator::statement`] emits the shared branch.

use oxc_ast::ast::IfStatement;
use oxc_span::ContentEq;

use super::*;

impl<'m, 'a> FunctionTranslator<'m, 'a> {
    /// Contiguous equality cases with the same body are one unsigned range.
    /// Test reads are all from the same int local and have no side effects.
    pub(super) fn common_integer_arms(
        &self,
        first: &'a IfStatement<'a>,
    ) -> Option<(u32, i32, i32, Option<&'a Statement<'a>>)> {
        let (local, first_value) = self.local_case(&first.test)?;
        let mut values = [first_value; 8];
        let mut count = 1;
        let mut alternate = first.alternate.as_ref();
        while count < values.len()
            && let Some(Statement::IfStatement(next)) = alternate
            && let Some((tested, value)) = self.local_case(&next.test)
            && tested == local
            && first.consequent.content_eq(&next.consequent)
        {
            values[count] = value;
            count += 1;
            alternate = next.alternate.as_ref();
        }
        let values = &mut values[..count];
        values.sort_unstable();
        (count >= 2 && values.windows(2).all(|pair| pair[1] - pair[0] == 1)).then_some((
            local,
            values[0],
            count as i32 - 1,
            alternate,
        ))
    }

    fn local_case(&self, test: &Expression<'a>) -> Option<(u32, i32)> {
        let Expression::BinaryExpression(test) = unparenthesized(test) else {
            return None;
        };
        if test.operator != BinaryOperator::Equality {
            return None;
        }
        let value = i32::try_from(unsigned_literal(unparenthesized(&test.right))?).ok()?;
        let Expression::BinaryExpression(coerce) = unparenthesized(&test.left) else {
            return None;
        };
        if coerce.operator != BinaryOperator::BitwiseOR || !is_zero(&coerce.right) {
            return None;
        }
        let Expression::Identifier(name) = unparenthesized(&coerce.left) else {
            return None;
        };
        let local = self.locals.get(name.name.as_str())?;
        local
            .ty
            .is_a(AsmType::INTISH)
            .then_some((local.index, value))
    }
}
