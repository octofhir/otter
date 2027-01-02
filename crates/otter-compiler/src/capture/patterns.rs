//! Collect declaration and capture facts during a single binding-pattern walk.
//!
//! # Contents
//! - [Builder::binding_pattern] visits bound names, computed keys and defaults.
//! - [Builder::parameters] builds the incoming register map for a callable.
//! - [Builder::variable_patterns] records declaration sites and writes.
//!
//! # Invariants
//! - A computed key or a default sets ContainsExpression. It never suppresses
//!   visits to later elements or the rest binding.
//! - Expression visits can open another frame. Only leaves of this pattern
//!   reach its binding callback.
//! - Parameter reads propagate at frame exit, after even later parameters
//!   have been bound. Body declarations cannot hide a parameter read.
//!
//! # See also
//! - [crate::params] declares and initializes the resulting formal layout.
//! - [super::declarations] checks scope conflicts.

use super::{BOUND, Builder, NameId, VAR, immediate_function};
use oxc_ast::ast::{
    BindingIdentifier, BindingPattern, Expression, FormalParameters, VariableDeclaration,
    VariableDeclarationKind,
};
use oxc_ast_visit::Visit;
use oxc_span::Span;

impl<'a> Builder<'_, 'a> {
    /// BoundNames and ContainsExpression, in the same order as OXC's visitor.
    pub(super) fn binding_pattern(
        &mut self,
        pattern: &BindingPattern<'a>,
        bind: &mut impl FnMut(&mut Self, NameId, &BindingIdentifier<'a>),
    ) -> bool {
        let mut expressions = false;
        match pattern {
            BindingPattern::BindingIdentifier(leaf) => {
                self.visit_binding_identifier(leaf);
                let id = self.facts.intern_ident(leaf.name);
                bind(self, id, leaf);
            }
            BindingPattern::AssignmentPattern(default) => {
                self.binding_pattern(&default.left, bind);
                self.visit_expression(&default.right);
                expressions = true;
            }
            BindingPattern::ArrayPattern(array) => {
                for item in array.elements.iter().flatten() {
                    expressions |= self.binding_pattern(item, bind);
                }
                if let Some(rest) = &array.rest {
                    expressions |= self.binding_pattern(&rest.argument, bind);
                }
            }
            BindingPattern::ObjectPattern(object) => {
                for prop in &object.properties {
                    self.visit_property_key(&prop.key);
                    expressions |= prop.computed;
                    expressions |= self.binding_pattern(&prop.value, bind);
                }
                if let Some(rest) = &object.rest {
                    expressions |= self.binding_pattern(&rest.argument, bind);
                }
            }
        }
        expressions
    }

    pub(super) fn parameters(
        &mut self,
        params: &FormalParameters<'a>,
        body_strict: bool,
        unique: bool,
        span: Span,
    ) {
        let mut formals = crate::Formals::default();
        let mut duplicate = None;
        let mut bind = |builder: &mut Self, id, leaf: &BindingIdentifier<'a>, register| {
            if formals.bind(id, register) {
                let frame = builder.top();
                frame.facts.own.push(id);
                frame.mark(id, BOUND);
            } else {
                duplicate.get_or_insert((id, leaf.span));
            }
        };
        let mut simple = params.rest.is_none();
        let mut length = params.items.len() as u16;
        let mut expressions = false;
        for (index, param) in params.items.iter().enumerate() {
            self.visit_decorators(&param.decorators);
            let index = index as u16;
            let plain = param.initializer.is_none()
                && matches!(param.pattern, BindingPattern::BindingIdentifier(_));
            simple &= plain;
            if param.initializer.is_some()
                || matches!(param.pattern, BindingPattern::AssignmentPattern(_))
            {
                expressions = true;
                length = length.min(index);
            }
            expressions |= self.binding_pattern(&param.pattern, &mut |builder, id, leaf| {
                bind(builder, id, leaf, plain.then_some(index))
            });
            if let Some(annotation) = &param.type_annotation {
                self.visit_ts_type_annotation(annotation);
            }
            if let Some(initializer) = &param.initializer {
                self.visit_expression(initializer);
            }
        }
        if let Some(rest) = &params.rest {
            self.visit_decorators(&rest.decorators);
            expressions |= self.binding_pattern(&rest.rest.argument, &mut |builder, id, leaf| {
                bind(builder, id, leaf, None)
            });
            if let Some(annotation) = &rest.type_annotation {
                self.visit_ts_type_annotation(annotation);
            }
        }
        // A later default or destructuring pattern disallows an earlier duplicate.
        if let Some(early) = &mut self.early {
            if body_strict && !simple {
                early.strict.flag_non_simple_use_strict(span);
            }
            if (early.is_strict() || unique || !simple)
                && let Some((id, at)) = duplicate
            {
                early.declaration_error(
                    "DUPLICATE_FORMAL",
                    self.facts.name(id),
                    "is a duplicate parameter",
                    Some(at),
                );
            }
        }
        formals.body_strict = body_strict;
        formals.simple = simple;
        formals.length = length;
        formals.has_expressions = expressions;
        self.top().facts.formals = formals;
    }

    pub(super) fn variable_patterns(&mut self, declaration: &VariableDeclaration<'a>) {
        let lexical = matches!(
            declaration.kind,
            VariableDeclarationKind::Let | VariableDeclarationKind::Const
        );
        let clause = self.lexical_clause.take();
        let iteration = std::mem::take(&mut self.iteration_write);
        let constant = declaration.kind != VariableDeclarationKind::Let;
        let var = declaration.kind.is_var();
        for it in &declaration.declarations {
            let mut binding = None;
            self.binding_pattern(&it.id, &mut |builder, id, leaf| {
                let name = leaf.name.as_str();
                let span = leaf.span;
                if lexical
                    && name == "let"
                    && let Some(early) = &mut builder.early
                {
                    early.declaration_error(
                        "LEXICAL_BINDING_NAMED_LET",
                        name,
                        "is reserved in a lexical declaration",
                        Some(span),
                    );
                }
                let frame = builder.top();
                if frame.class_depth == 0 {
                    frame.facts.own.push(id);
                }
                if matches!(clause, Some((_, true)))
                    && let Some(module) = &mut builder.module
                {
                    module.export_local(name);
                }
                if var {
                    builder.top().mark(id, VAR);
                    builder.record_var(id, span, false);
                } else if let Some((clause, _)) = clause {
                    builder.lexical(id, span, constant, clause);
                }
                if iteration || it.init.is_some() {
                    builder.record_write(id, it.span.start);
                }
                binding = Some(id);
            });
            if let Some(annotation) = &it.type_annotation {
                self.visit_ts_type_annotation(annotation);
            }
            if let Some(init) = &it.init {
                self.visit_expression(init);
            }
            // A grouped function only belongs to a lone identifier binding.
            if matches!(it.id, BindingPattern::BindingIdentifier(_))
                && let Some(name) = binding
                && let Some(Expression::ParenthesizedExpression(group)) = &it.init
                && let Some(start) = immediate_function(&group.expression)
                && let Some(&node) = self.facts.function_by_start.get(&start)
            {
                self.top().grouped_initializers.insert(name, node);
            }
        }
    }
}
